//! The macOS session's takeover path end to end, with fakes only: a fake
//! tap (a channel of `ObservedInput`) feeds the session while the core's
//! fake input backend is blocked in the middle of a drive-mode batch. No
//! real tap is installed and nothing is posted to this machine.

use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

use freefall_client_core::fakes::{self, Block};
use freefall_client_core::protocol::Mode;
use freefall_client_core::transport::{Incoming, MemTransport, Transport, mem_pair};
use freefall_macos::keys::ESCAPE_KEY_CODE;
use freefall_macos::session::{self, SessionEvent, SessionHandle, SessionOptions};
use freefall_macos::takeover::{InputKind, ObservedInput};
use serde_json::{Value, json};

const WAIT: Duration = Duration::from_secs(5);

struct Brain(MemTransport);

impl Brain {
    fn say(&mut self, kind: &str, data: Value) {
        let env = json!({"type": kind, "id": "evt_b", "session": "s_1", "ts": 1.0, "data": data});
        self.0.send_text(env.to_string()).unwrap();
    }
    /// The next text event of `kind`, skipping frames and everything else.
    fn wait_for(&mut self, kind: &str) -> Value {
        let deadline = Instant::now() + WAIT;
        while Instant::now() < deadline {
            if let Some(Incoming::Text(t)) = self.0.recv(Duration::from_millis(50)).unwrap() {
                let v: Value = serde_json::from_str(&t).unwrap();
                if v["type"] == kind {
                    return v["data"].clone();
                }
            }
        }
        panic!("no {kind} from the client");
    }
}

/// A drive session on fakes whose input blocks after `after` events; returns
/// the brain end, the fake tap's sender, the "blocked" signal and the handle.
fn drive_session(after: usize) -> (Brain, Sender<ObservedInput>, Receiver<()>, SessionHandle) {
    let (client_end, brain_end) = mem_pair();
    let (inside_tx, inside) = channel();
    let (tap, taps) = channel();
    let opts = SessionOptions {
        mode: Mode::Drive,
        drive_consent: true,
        frame_interval: Duration::from_millis(100),
        ..Default::default()
    };
    let h = session::start_with_input(
        "freefall-test/0.1",
        opts,
        move |_| Ok(client_end),
        move || {
            let (b, h) = fakes::backends(None);
            *h.block.borrow_mut() = Some(Block {
                after,
                inside: inside_tx,
            });
            Ok(b)
        },
        taps,
    );
    let mut brain = Brain(brain_end);
    brain.wait_for("session.create");
    brain.say(
        "session.created",
        json!({"session": "s_1", "brain": "freefall/0.2"}),
    );
    brain.wait_for("media.frame.meta");
    (brain, tap, inside, h)
}

fn batch(brain: &mut Brain) {
    brain.say(
        "computer.commands",
        json!({"cmds": [
            {"cmd_id": "c1", "line": "drag 10 10 200 200", "frame_seq": 1, "mode": "drive"},
            {"cmd_id": "c2", "line": "click 5 5", "frame_seq": 1, "mode": "drive"},
        ]}),
    );
}

fn event(h: &SessionHandle, want: impl Fn(&SessionEvent) -> bool) -> SessionEvent {
    let deadline = Instant::now() + WAIT;
    while Instant::now() < deadline {
        if let Ok(e) = h.events.recv_timeout(Duration::from_millis(50))
            && want(&e)
        {
            return e;
        }
    }
    panic!("no such session event");
}

fn observed(kind: InputKind, t: f64, key_code: Option<u16>) -> ObservedInput {
    ObservedInput {
        key_code,
        x: Some(400.0),
        y: Some(300.0),
        ..ObservedInput::new(kind, t)
    }
}

#[test]
fn the_users_click_from_the_tap_pauses_a_blocked_batch() {
    let (mut brain, tap, inside, h) = drive_session(2);
    batch(&mut brain);
    inside
        .recv_timeout(WAIT)
        .expect("the drag blocked with the button down");
    tap.send(observed(InputKind::MouseDown, 1.0, None)).unwrap();
    assert_eq!(
        brain.wait_for("computer.input.nack"),
        json!({"scope": "user-input", "cmd_ids": ["c1", "c2"], "released": ["mouse_left"]})
    );
    event(&h, |e| *e == SessionEvent::Paused);
    h.close();
}

#[test]
fn escape_twice_from_the_tap_stops_a_blocked_batch_for_good() {
    let (mut brain, tap, inside, h) = drive_session(2);
    batch(&mut brain);
    inside.recv_timeout(WAIT).expect("blocked");
    tap.send(observed(InputKind::KeyDown, 1.0, Some(ESCAPE_KEY_CODE)))
        .unwrap();
    tap.send(observed(InputKind::KeyDown, 1.3, Some(ESCAPE_KEY_CODE)))
        .unwrap();
    // The first Esc may pause before the second stops: one or two NACKs,
    // ending with escape, naming both commands and the released button.
    let (mut ids, mut released) = (Vec::new(), Vec::new());
    loop {
        let nack = brain.wait_for("computer.input.nack");
        ids.extend(nack["cmd_ids"].as_array().unwrap().iter().cloned());
        released.extend(nack["released"].as_array().unwrap().iter().cloned());
        if nack["scope"] == "escape" {
            break;
        }
    }
    assert_eq!(
        (ids, released),
        (vec![json!("c1"), json!("c2")], vec![json!("mouse_left")])
    );
    event(&h, |e| matches!(e, SessionEvent::Stopped { .. }));
    brain.say(
        "computer.commands",
        json!({"cmds": [{"cmd_id": "c3", "line": "click 5 5", "frame_seq": 1, "mode": "drive"}]}),
    );
    let r = brain.wait_for("computer.command.results");
    assert_eq!(
        r["results"][0]["error"],
        json!("bad_command: stopped by the user")
    );
    h.close();
}
