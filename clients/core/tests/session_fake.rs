//! A whole client session against a scripted brain in memory, with the fake
//! OS backends. Nothing on this machine is captured or touched.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::mpsc::channel;
use std::time::{Duration, Instant};

use rustfall_client_core::backend::{AxAction, Change, Frontmost, OpenHow};
use rustfall_client_core::fakes::{self, Block, FakeHandles};
use rustfall_client_core::lines::Button;
use rustfall_client_core::media::{self, MediaKind};
use rustfall_client_core::plan::PlannedEvent;
use rustfall_client_core::privacy::{AxNode, CaptureScope, TargetBinding};
use rustfall_client_core::protocol::*;
use rustfall_client_core::safety::GUIDE_REFUSAL;
use rustfall_client_core::safety::{Decision, UserEvent, UserEventKind};
use rustfall_client_core::transport::{Incoming, MemTransport, Transport, mem_pair};
use rustfall_client_core::ui::{GuideKind, Ui, UiEvent};
use rustfall_client_core::{Client, ClientConfig};
use serde_json::{Value, json};

const APP: TargetBinding = TargetBinding { pid: 4242, start_time: 1 };
const T: Duration = Duration::from_millis(200);

struct Brain(MemTransport);

impl Brain {
    fn say(&mut self, kind: &str, data: Value) {
        let env = json!({"type": kind, "id": "evt_b", "session": "s_1", "ts": 1.0, "data": data});
        self.0.send_text(env.to_string()).unwrap();
    }
    /// The next text event from the client (binary frames are returned as `media`).
    fn next(&mut self) -> (String, Value) {
        match self.0.recv(T).unwrap().expect("client sent nothing") {
            Incoming::Text(t) => {
                let v: Value = serde_json::from_str(&t).unwrap();
                (v["type"].as_str().unwrap().to_string(), v["data"].clone())
            }
            Incoming::Binary(b) => {
                let (kind, _, seq, _) = media::decode(&b).unwrap();
                ("media".into(), json!({"kind": kind as u8, "seq": seq}))
            }
            Incoming::Closed => panic!("closed"),
        }
    }
    fn expect(&mut self, kind: &str) -> Value {
        let (k, d) = self.next();
        assert_eq!(k, kind, "{d}");
        d
    }
    fn idle(&mut self) -> bool {
        self.0.recv(Duration::from_millis(20)).unwrap().is_none()
    }
}

fn session(mode: Mode, private: bool) -> (Client<MemTransport>, Brain, FakeHandles) {
    let (c, brain, h, _) = session_with(mode, private, |_| {}, None);
    (c, brain, h)
}

/// A session with a recording UI (None: no UI); `edit` adjusts the config
/// first. Returns the `session.create` payload too.
fn session_with(
    mode: Mode,
    private: bool,
    edit: impl FnOnce(&mut ClientConfig),
    ui: Option<RecUi>,
) -> (Client<MemTransport>, Brain, FakeHandles, Value) {
    let (client_end, brain_end) = mem_pair();
    let (backends, handles) = fakes::backends(private.then_some(APP));
    let mut cfg = ClientConfig::new("rustfall-test/0.1");
    cfg.mode = mode;
    if private {
        cfg.scope = CaptureScope::Private { display: 1, binding: APP, name: "FixtureApp".into() };
    }
    edit(&mut cfg);
    let mut brain = Brain(brain_end);
    brain.say("session.created", json!({"session": "s_1", "brain": "rustfall/0.2"}));
    let mut c = Client::new(cfg, client_end, backends);
    if let Some(ui) = ui {
        c = c.with_ui(Box::new(ui));
    }
    c.start(Duration::from_secs(1)).unwrap();
    let create = brain.expect("session.create");
    assert_eq!(create["mode"], json!(mode.as_str()));
    (c, brain, handles, create)
}

/// Records what the session shows; answers confirmations with `answer`
/// (None: later, through `reply_confirm`).
#[derive(Default, Clone)]
struct RecUi {
    events: Rc<RefCell<Vec<UiEvent>>>,
    answer: Option<bool>,
    voice: bool,
}

impl Ui for RecUi {
    fn confirm(&mut self, _r: &ConfirmRequest) -> Option<bool> {
        self.answer
    }
    fn event(&mut self, e: UiEvent) {
        self.events.borrow_mut().push(e);
    }
    fn plays_voice(&self) -> bool {
        self.voice
    }
}

fn drain(brain: &mut Brain) {
    while !brain.idle() {}
}

/// Send a batch and collect its results: one `computer.command.results` per command.
fn command(brain: &mut Brain, c: &mut Client<MemTransport>, cmds: Value) -> Vec<Value> {
    let n = cmds.as_array().unwrap().len();
    brain.say("computer.commands", json!({ "cmds": cmds }));
    c.pump(T).unwrap();
    (0..n)
        .map(|_| {
            let r = brain.expect("computer.command.results")["results"].as_array().unwrap().clone();
            assert_eq!(r.len(), 1, "one result per message");
            r[0].clone()
        })
        .collect()
}

fn button(title: &str, rect: [i64; 4], enabled: bool) -> AxNode {
    AxNode { role: "button".into(), title: Some(title.into()), enabled, owner: Some(APP), rect, ..Default::default() }
}

#[test]
fn full_screen_dry_run_plans_and_posts_nothing() {
    let (mut c, mut brain, h) = session(Mode::DryRun, false);
    assert!(c.capture_once().unwrap());
    assert_eq!(brain.expect("media")["seq"], json!(1));
    let meta = brain.expect("media.frame.meta");
    assert_eq!((meta["width"].clone(), meta.get("region")), (json!(1280), None));
    assert!(brain.idle(), "no element table without a bound target");
    let r = command(
        &mut brain,
        &mut c,
        json!([
            {"cmd_id": "c1", "line": "click 640 360", "frame_seq": 1, "mode": "dry-run"},
            {"cmd_id": "c2", "line": "type \"hello\"", "frame_seq": 1, "mode": "dry-run"},
            {"cmd_id": "c3", "line": "say \"hi\"", "frame_seq": 1, "mode": "dry-run"},
            {"cmd_id": "c4", "line": "click 640 360", "frame_seq": 99, "mode": "dry-run"},
            {"cmd_id": "c5", "line": "click 640 360", "frame_seq": 1, "mode": "drive"},
            {"cmd_id": "c6", "line": "press #1", "frame_seq": 1, "mode": "dry-run", "element": {"table": "t1", "n": 1}},
        ]),
    );
    assert_eq!(r[0]["observed"]["via"], json!("dry-run"));
    assert_eq!(r[0]["observed"]["planned"], json!(["mouse_move 640.5 360.5", "mouse_down left", "mouse_up left"]));
    assert_eq!(r[1]["observed"]["planned"], json!(["unicode 5 chars"]));
    assert_eq!(r[2]["observed"]["via"], json!("noop"));
    assert_eq!(r[3]["error"], json!("no_frame_mapping"));
    assert!(r[4]["error"].as_str().unwrap().starts_with("bad_command: mode drive"));
    assert_eq!(r[5]["error"], json!("no_target_app"));
    assert!(h.posted.borrow().is_empty(), "dry-run never posts");
    assert!(h.ax_reads.borrow().is_empty(), "no app is read without a target");
}

#[test]
fn confirmations_are_denied_and_queries_never_read_other_apps() {
    let (mut c, mut brain, h) = session(Mode::DryRun, false);
    brain
        .say("confirm.request", json!({"confirm_id": "k1", "cmd_id": "c1", "summary": "press return (send)", "countdown_s": 60}));
    c.pump(T).unwrap();
    assert_eq!(brain.expect("confirm.reply"), json!({"confirm_id": "k1", "approved": false}));
    brain.say("ax.query", json!({"query_id": "q1"}));
    c.pump(T).unwrap();
    assert_eq!(brain.expect("ax.result"), json!({"query_id": "q1", "app": null, "elements": []}));
    assert!(h.ax_reads.borrow().is_empty());
}

#[test]
fn private_background_session_acts_on_the_target_without_the_pointer() {
    let (mut c, mut brain, h) = session(Mode::Background, true);
    h.tree.borrow_mut().extend([button("Search", [600, 300, 80, 30], true), button("Later", [100, 100, 80, 30], false)]);
    assert!(c.capture_once().unwrap());
    brain.expect("media");
    let meta = brain.expect("media.frame.meta");
    assert_eq!(meta["region"], json!([92.0, 92.0, 816.0, 516.0]));
    assert_eq!(meta["windows"], json!(1));
    let table = brain.expect("ax.elements");
    assert_eq!(table["table"], json!("t1"));
    assert_eq!(table["elements"][0]["title"], json!("Search"));
    assert_eq!(table["elements"][1]["enabled"], json!(false));
    assert!(c.capture_once().unwrap());
    brain.expect("media");
    brain.expect("media.frame.meta");
    assert_eq!(brain.expect("ax.elements")["unchanged"], json!(true));

    let el = |n| json!({"table": "t1", "n": n});
    let r = command(
        &mut brain,
        &mut c,
        json!([
            {"cmd_id": "c1", "line": "press #1", "frame_seq": 2, "mode": "background", "element": el(1)},
            {"cmd_id": "c2", "line": "type #1 \"Jev\"", "frame_seq": 2, "mode": "background", "element": el(1)},
            {"cmd_id": "c3", "line": "press #2", "frame_seq": 2, "mode": "background", "element": el(2)},
            {"cmd_id": "c4", "line": "press #1", "frame_seq": 2, "mode": "background", "element": {"table": "t9", "n": 1}},
            {"cmd_id": "c5", "line": "click 10 10", "frame_seq": 2, "mode": "background"},
        ]),
    );
    assert_eq!(r[0]["observed"]["via"], json!("ax-press"));
    assert_eq!(r[1]["observed"]["via"], json!("ax-insert"));
    assert_eq!(r[2]["error"], json!("element_disabled"));
    assert_eq!(r[3]["error"], json!("stale_target"));
    assert_eq!(r[4]["observed"]["via"], json!("pid-events"));
    // The press, then the field focused once and "Jev" put in a letter at a time.
    let acted = h.acted.borrow().clone();
    assert_eq!(acted.len(), 5, "{acted:?}");
    let inserted: Vec<String> =
        acted.iter().filter_map(|(_, a)| if let AxAction::Insert(t) = a { Some(t.clone()) } else { None }).collect();
    assert_eq!(inserted, ["J", "e", "v"], "never one value set");
    assert!(h.posted.borrow().iter().all(|(m, _)| *m == Mode::Background));

    // The element moved: the old table no longer holds.
    h.tree.borrow_mut()[0].rect = [10, 10, 80, 30];
    let r = command(
        &mut brain,
        &mut c,
        json!([{"cmd_id": "c6", "line": "press #1", "frame_seq": 2, "mode": "background", "element": el(1)}]),
    );
    assert_eq!(r[0]["error"], json!("stale_target"));
    // Queries answer with the target's elements only.
    brain.say("ax.query", json!({"query_id": "q1"}));
    c.pump(T).unwrap();
    let res = brain.expect("ax.result");
    assert_eq!(res["app"], json!("FixtureApp"));
    assert_eq!(res["elements"].as_array().unwrap().len(), 2);
    assert!(h.ax_reads.borrow().iter().all(|b| *b == APP));
}

#[test]
fn the_ui_hears_where_element_and_key_commands_act() {
    let ui = RecUi::default();
    let events = ui.events.clone();
    let (mut c, mut brain, h, _) = session_with(Mode::DryRun, true, |_| {}, Some(ui));
    h.tree.borrow_mut().push(button("Search", [600, 300, 80, 30], true));
    *h.focus.borrow_mut() = Some([200.0, 100.0, 300.0, 20.0]);
    assert!(c.capture_once().unwrap());
    drain(&mut brain);
    let el = json!({"table": "t1", "n": 1});
    command(
        &mut brain,
        &mut c,
        json!([
            {"cmd_id": "c1", "line": "press #1", "frame_seq": 1, "mode": "dry-run", "element": el},
            {"cmd_id": "c2", "line": "press cmd+l", "frame_seq": 1, "mode": "dry-run"},
            {"cmd_id": "c3", "line": "wait 1", "frame_seq": 1, "mode": "dry-run"},
        ]),
    );
    let at: Vec<_> =
        events.borrow().iter().filter_map(|e| if let UiEvent::Command { at, .. } = e { Some(*at) } else { None }).collect();
    assert_eq!(at.len(), 3);
    assert!(at[0].is_some(), "an element line acts on its element");
    assert_eq!(at[1], Some((350.0, 110.0)), "keys land in the focused field");
    assert_eq!(at[2], None, "a wait acts nowhere");
}

#[test]
fn private_capture_stops_for_good_when_the_pid_is_reused() {
    let (mut c, mut brain, h) = session(Mode::DryRun, true);
    assert!(c.capture_once().unwrap());
    while !brain.idle() {}
    h.alive.borrow_mut().insert(APP.pid, 999); // same pid, another process
    assert!(!c.capture_once().unwrap());
    h.alive.borrow_mut().insert(APP.pid, APP.start_time);
    assert!(!c.capture_once().unwrap(), "latched");
    assert!(brain.idle(), "nothing sent after the guard tripped");
    assert_eq!(*h.grabs.borrow(), 2);
    assert!(c.log.iter().any(|l| l.contains("pid was reused")));
}

#[test]
fn escape_twice_nacks_and_stops_every_later_command() {
    let (mut c, mut brain, h) = session(Mode::Background, true);
    c.capture_once().unwrap();
    while !brain.idle() {}
    let esc = |t| UserEvent { kind: UserEventKind::KeyDown { escape: true }, tag: 0, t };
    assert_eq!(c.on_user_event(esc(1.0)).unwrap(), Decision::Ignore);
    assert_eq!(c.on_user_event(esc(1.4)).unwrap(), Decision::KillAll);
    assert_eq!(brain.expect("computer.input.nack"), json!({"scope": "escape", "cmd_ids": [], "released": []}));
    assert!(c.stopped());
    let r = command(&mut brain, &mut c, json!([{"cmd_id": "c1", "line": "click 10 10", "frame_seq": 1, "mode": "background"}]));
    assert_eq!(r[0]["error"], json!("bad_command: stopped by the user"));
    assert!(h.posted.borrow().is_empty());
    assert!(!c.capture_once().unwrap());
}

#[test]
fn client_state_never_names_another_app() {
    let (mut c, mut brain, _) = session(Mode::DryRun, true);
    let other = TargetBinding { pid: 7, start_time: 7 };
    c.send_state(vec![], Point { x: 1.0, y: 2.0 }, Some(other)).unwrap();
    assert_eq!(brain.expect("client.state")["frontmost_app"], Value::Null);
    c.send_state(vec![], Point { x: 1.0, y: 2.0 }, Some(APP)).unwrap();
    assert_eq!(brain.expect("client.state")["frontmost_app"], json!("FixtureApp"));
}

// ------------------------------------------------------------ cutting a batch short

fn user(kind: UserEventKind, t: f64) -> UserEvent {
    UserEvent { kind, tag: 0, t }
}

/// The user's mouse pauses the agent in the middle of a batch: the running
/// command stops between two events, the held button is released, the rest
/// of the batch never runs, and one NACK names all three commands.
#[test]
fn user_input_pauses_mid_batch_and_releases_what_is_held() {
    let (mut c, mut brain, h, _) = session_with(Mode::Drive, false, |cfg| cfg.drive_consent = true, None);
    c.capture_once().unwrap();
    drain(&mut brain);
    let (inside_tx, inside) = channel();
    // Block after the drag's move and mouse-down: the left button is down.
    *h.block.borrow_mut() = Some(Block { after: 2, inside: inside_tx });
    let safety = c.safety();
    let tap = std::thread::spawn(move || {
        inside.recv_timeout(Duration::from_secs(5)).expect("the fake input blocked mid-batch");
        safety.observe(user(UserEventKind::MouseDown, 1.0))
    });
    brain.say(
        "computer.commands",
        json!({"cmds": [
            {"cmd_id": "c1", "line": "drag 10 10 200 200", "frame_seq": 1, "mode": "drive"},
            {"cmd_id": "c2", "line": "click 5 5", "frame_seq": 1, "mode": "drive"},
            {"cmd_id": "c3", "line": "type \"never\"", "frame_seq": 1, "mode": "drive"},
        ]}),
    );
    c.pump(T).unwrap();
    assert_eq!(tap.join().unwrap(), Decision::Interrupt);
    assert_eq!(
        brain.expect("computer.input.nack"),
        json!({"scope": "user-input", "cmd_ids": ["c1", "c2", "c3"], "released": ["mouse_left"]})
    );
    assert!(brain.idle(), "cut commands get no result");
    let posted: Vec<PlannedEvent> = h.posted.borrow().iter().map(|(_, e)| e.clone()).collect();
    assert_eq!(posted.len(), 3, "{posted:?}");
    assert!(matches!(posted[1], PlannedEvent::MouseDown { button: Button::Left }));
    assert_eq!(posted[2], PlannedEvent::MouseUp { button: Button::Left }, "released, nothing else posted");
    assert!(h.held.borrow().is_empty());
    // A pause is not a stop: the next batch runs.
    let r = command(&mut brain, &mut c, json!([{"cmd_id": "c4", "line": "click 5 5", "frame_seq": 1, "mode": "drive"}]));
    assert_eq!(r[0]["ok"], json!(true));
}

/// Esc twice while a command is blocked mid-batch stops everything at once:
/// held keys are released, the batch is dropped, and later batches are refused.
#[test]
fn escape_twice_mid_batch_stops_everything() {
    let (mut c, mut brain, h, _) = session_with(Mode::Background, true, |_| {}, None);
    c.capture_once().unwrap();
    drain(&mut brain);
    let r = command(&mut brain, &mut c, json!([{"cmd_id": "c1", "line": "hold shift", "frame_seq": 1, "mode": "background"}]));
    assert_eq!(r[0]["ok"], json!(true));
    let (inside_tx, inside) = channel();
    *h.block.borrow_mut() = Some(Block { after: h.posted.borrow().len() + 1, inside: inside_tx });
    let safety = c.safety();
    let tap = std::thread::spawn(move || {
        inside.recv_timeout(Duration::from_secs(5)).expect("blocked");
        let esc = |t| user(UserEventKind::KeyDown { escape: true }, t);
        (safety.observe(esc(2.0)), safety.observe(esc(2.3)))
    });
    let started = Instant::now();
    brain.say(
        "computer.commands",
        json!({"cmds": [
            {"cmd_id": "c2", "line": "click 10 10", "frame_seq": 1, "mode": "background"},
            {"cmd_id": "c3", "line": "click 20 20", "frame_seq": 1, "mode": "background"},
        ]}),
    );
    c.pump(T).unwrap();
    // Background: one Esc does not pause (the user keeps working); two stop.
    assert_eq!(tap.join().unwrap(), (Decision::Ignore, Decision::KillAll));
    assert!(started.elapsed() < Duration::from_secs(2), "stopped at once, not after the 5 s block");
    assert_eq!(brain.expect("computer.input.nack"), json!({"scope": "escape", "cmd_ids": ["c2", "c3"], "released": ["shift"]}));
    assert!(c.stopped());
    let before = h.posted.borrow().len();
    let r = command(&mut brain, &mut c, json!([{"cmd_id": "c4", "line": "click 10 10", "frame_seq": 1, "mode": "background"}]));
    assert_eq!(r[0]["error"], json!("bad_command: stopped by the user"));
    assert_eq!(h.posted.borrow().len(), before, "nothing posted after the stop");
}

/// `wait` really waits, and a stop from another thread cuts it short.
#[test]
fn a_wait_is_cut_short_by_a_stop() {
    let (mut c, mut brain, _h) = session(Mode::DryRun, false);
    let r = command(&mut brain, &mut c, json!([{"cmd_id": "w1", "line": "wait 30", "mode": "dry-run"}]));
    assert_eq!(r[0]["observed"]["via"], json!("noop"));
    let safety = c.safety();
    let stopper = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(50));
        safety.stop();
    });
    let started = Instant::now();
    brain.say("computer.commands", json!({"cmds": [{"cmd_id": "w2", "line": "wait 10000", "mode": "dry-run"}]}));
    c.pump(T).unwrap();
    stopper.join().unwrap();
    assert!(started.elapsed() < Duration::from_secs(2));
    assert_eq!(brain.expect("computer.input.nack"), json!({"scope": "escape", "cmd_ids": ["w2"], "released": []}));
}

/// The brain pausing (label Paused) lets go of held input without a NACK.
#[test]
fn a_paused_label_releases_held_input() {
    let (mut c, mut brain, h) = session(Mode::Background, true);
    c.capture_once().unwrap();
    drain(&mut brain);
    command(&mut brain, &mut c, json!([{"cmd_id": "c1", "line": "hold mouse right", "frame_seq": 1, "mode": "background"}]));
    assert_eq!(*h.held.borrow(), ["mouse_right"]);
    let r = command(&mut brain, &mut c, json!([{"cmd_id": "c2", "line": "release mouse", "frame_seq": 1, "mode": "background"}]));
    assert_eq!(r[0]["ok"], json!(true));
    assert!(h.held.borrow().is_empty());
    command(&mut brain, &mut c, json!([{"cmd_id": "c3", "line": "hold cmd", "frame_seq": 1, "mode": "background"}]));
    brain.say("computer.label.updated", json!({"label": "Paused"}));
    c.pump(T).unwrap();
    assert_eq!(*h.released.borrow(), [vec!["cmd".to_string()]]);
    assert!(brain.idle(), "no NACK for the brain's own pause");
}

// ------------------------------------------------------------ guide, points, open

#[test]
fn guide_never_acts_and_shows_points_and_ink() {
    let ui = RecUi::default();
    let events = ui.events.clone();
    let (mut c, mut brain, h, create) = session_with(Mode::Guide, true, |_| {}, Some(ui));
    assert_eq!(create["input_backend"], json!("none"));
    h.tree.borrow_mut().push(button("Search", [600, 300, 80, 30], true));
    c.capture_once().unwrap();
    drain(&mut brain);
    let el = json!({"table": "t1", "n": 1});
    let acting = [
        "click 10 10",
        "double 1 1",
        "drag 1 1 2 2",
        "move 5 5",
        "scroll 1 1 0 40",
        "type \"x\"",
        "press return",
        "hold shift",
        "release shift",
        "release all",
        "hold mouse",
        "release mouse",
        "open \"FixtureApp\"",
        "press #1",
        "type #1 \"x\"",
        "focus #1",
    ];
    let showing = ["point 10 10 \"here\"", "point #1", "circle 50 50 10", "arrow 1 1 100 100", "highlight 10 10 20 20", "clear"];
    let quiet = ["say \"look\"", "wait 1", "note \"n\""];
    let cmds: Vec<Value> = acting
        .iter()
        .chain(&showing)
        .chain(&quiet)
        .enumerate()
        .map(|(i, l)| json!({"cmd_id": format!("g{i}"), "line": l, "frame_seq": 1, "mode": "guide", "element": el}))
        .collect();
    let r = command(&mut brain, &mut c, Value::Array(cmds));
    for (i, res) in r.iter().enumerate() {
        if i < acting.len() {
            assert_eq!(res["error"], json!(GUIDE_REFUSAL), "{}", acting[i]);
        } else {
            assert_eq!(res["ok"], json!(true), "{res}");
        }
    }
    assert!(h.posted.borrow().is_empty() && h.acted.borrow().is_empty() && h.opened.borrow().is_empty());
    let marks: Vec<_> =
        events.borrow().iter().filter_map(|e| if let UiEvent::Guide(m) = e { Some(m.clone()) } else { None }).collect();
    assert_eq!(
        marks.iter().map(|m| m.kind).collect::<Vec<_>>(),
        [GuideKind::Point, GuideKind::Point, GuideKind::Circle, GuideKind::Arrow, GuideKind::Highlight, GuideKind::Clear]
    );
    assert_eq!(marks[0].label.as_deref(), Some("here"));
    let elem = marks[1].rect.unwrap();
    assert!(elem[2] > 2.0 && elem[3] > 2.0, "point #N outlines the element: {elem:?}");
}

#[test]
fn open_resolves_in_dry_run_and_stays_on_the_target() {
    let (mut c, mut brain, h) = session(Mode::DryRun, false);
    let r = command(
        &mut brain,
        &mut c,
        json!([
            {"cmd_id": "o1", "line": "open \"Safari\"", "mode": "dry-run"},
            {"cmd_id": "o2", "line": "open \"Downloads\"", "mode": "dry-run"},
            {"cmd_id": "o3", "line": "open \"Nothing\"", "mode": "dry-run"},
        ]),
    );
    assert_eq!(r[0]["observed"], json!({"via": "dry-run", "open": "app"}));
    assert_eq!(r[1]["observed"], json!({"via": "dry-run", "open": "folder"}));
    assert_eq!(r[2]["error"], json!("open_not_found"));
    assert!(h.opened.borrow().is_empty(), "dry-run opens nothing");
    let (mut c, mut brain, h) = session(Mode::Background, true);
    let r = command(
        &mut brain,
        &mut c,
        json!([
            {"cmd_id": "o4", "line": "open \"FixtureApp\"", "mode": "background"},
            {"cmd_id": "o5", "line": "open \"Safari\"", "mode": "background"},
            {"cmd_id": "o6", "line": "open \"Downloads\"", "mode": "background"},
        ]),
    );
    assert_eq!(r[0]["observed"], json!({"via": "workspace", "open": "app"}));
    assert_eq!(r[1]["error"], json!("off_target_app"));
    assert_eq!(r[2]["error"], json!("off_target_app"));
    assert_eq!(*h.opened.borrow(), [("FixtureApp".to_string(), OpenHow::Background)]);
}

#[test]
fn background_without_a_target_opens_and_posts_to_the_app_under_the_point() {
    let (mut c, mut brain, h) = session(Mode::Background, false);
    assert!(c.capture_once().unwrap());
    brain.expect("media");
    brain.expect("media.frame.meta");
    let r = command(
        &mut brain,
        &mut c,
        json!([
            {"cmd_id": "o1", "line": "open \"Safari\"", "mode": "background"},
            {"cmd_id": "o2", "line": "open \"Downloads\"", "mode": "background"},
            {"cmd_id": "o3", "line": "click 640 360", "frame_seq": 1, "mode": "background"},
        ]),
    );
    assert_eq!(r[0]["observed"], json!({"via": "workspace", "open": "app"}));
    assert_eq!(r[1]["observed"], json!({"via": "workspace", "open": "folder"}));
    assert!(r[2]["error"].is_null(), "{}", r[2]);
    assert!(h.posted.borrow().iter().all(|(m, _)| *m == Mode::Background));
    assert!(!h.posted.borrow().is_empty());
}

// ------------------------------------------------------------ confirmations

#[test]
fn the_ui_answers_confirmations_later_and_silence_or_a_stop_denies() {
    let ui = RecUi { answer: None, ..Default::default() };
    let (mut c, mut brain, _h, _) = session_with(Mode::DryRun, false, |_| {}, Some(ui));
    let ask = |brain: &mut Brain, id: &str, countdown: f64| {
        brain.say("confirm.request", json!({"confirm_id": id, "summary": "press return (send)", "countdown_s": countdown}));
    };
    ask(&mut brain, "k1", 60.0);
    c.pump(T).unwrap();
    assert!(brain.idle(), "waits for the user");
    c.reply_confirm("k1", true).unwrap();
    assert_eq!(brain.expect("confirm.reply"), json!({"confirm_id": "k1", "approved": true}));
    c.reply_confirm("k1", true).unwrap();
    assert!(brain.idle(), "an answer counts once");
    ask(&mut brain, "k2", 0.05);
    c.pump(T).unwrap();
    std::thread::sleep(Duration::from_millis(80));
    c.pump(Duration::from_millis(1)).unwrap();
    assert_eq!(brain.expect("confirm.reply"), json!({"confirm_id": "k2", "approved": false}), "a timeout is a denial");
    ask(&mut brain, "k3", 60.0);
    c.pump(T).unwrap();
    c.safety().stop();
    c.service().unwrap();
    assert_eq!(brain.expect("confirm.reply"), json!({"confirm_id": "k3", "approved": false}), "a stop denies what is pending");
    assert_eq!(brain.expect("computer.input.nack")["scope"], json!("escape"));
    ask(&mut brain, "k4", 60.0);
    c.pump(T).unwrap();
    assert_eq!(brain.expect("confirm.reply"), json!({"confirm_id": "k4", "approved": false}), "never approved after a stop");
}

#[test]
fn session_create_names_the_capture_and_confirmations_off() {
    let (_c, _b, _h, create) = session_with(Mode::DryRun, false, |cfg| cfg.confirmations = false, None);
    assert_eq!((create["capture"].clone(), create["confirmations"].clone()), (json!("screen"), json!(false)));
    assert_eq!(create["capabilities"], json!(["ax.query"]));
    let ui = RecUi { voice: true, ..Default::default() };
    let (_c, _b, _h, create) = session_with(Mode::DryRun, true, |_| {}, Some(ui));
    assert_eq!(create["capture"], json!("app"));
    assert!(create.get("confirmations").is_none());
    assert_eq!(create["capabilities"], json!(["ax.query", "ax.elements", "live", "voice.out"]));
    // Showing its work is announced only when on.
    assert!(create.get("show_work").is_none());
    let (_c, _b, _h, create) = session_with(Mode::Background, false, |cfg| cfg.show_work = true, None);
    assert_eq!(create["show_work"], json!(true));
}

// ------------------------------------------------------------ frames, queries, live

#[test]
fn unchanged_frames_are_skipped_until_the_heartbeat() {
    let (mut c, mut brain, h, _) = session_with(Mode::DryRun, false, |cfg| cfg.heartbeat = Duration::from_millis(60), None);
    *h.change.borrow_mut() = Change::Changed([10, 20, 30, 40]);
    assert!(c.capture_once().unwrap());
    brain.expect("media");
    assert_eq!(brain.expect("media.frame.meta")["changed_rect"], json!([10, 20, 30, 40]));
    *h.change.borrow_mut() = Change::Unchanged;
    assert!(!c.capture_once().unwrap(), "same picture: skipped");
    assert!(brain.idle());
    std::thread::sleep(Duration::from_millis(80));
    assert!(c.capture_once().unwrap(), "heartbeat");
    assert_eq!(brain.expect("media")["seq"], json!(2), "a skipped frame takes no seq");
    assert_eq!(brain.expect("media.frame.meta")["changed_rect"], json!([]));
    *h.change.borrow_mut() = Change::Unknown;
    assert!(c.capture_once().unwrap());
    brain.expect("media");
    assert!(brain.expect("media.frame.meta").get("changed_rect").is_none());
}

#[test]
fn ax_result_carries_the_targets_windows_in_frame_pixels() {
    let (mut c, mut brain, _h) = session(Mode::DryRun, true);
    c.capture_once().unwrap();
    drain(&mut brain);
    brain.say("ax.query", json!({"query_id": "q1"}));
    c.pump(T).unwrap();
    let res = brain.expect("ax.result");
    let w = res["windows"].as_array().unwrap();
    assert_eq!(w.len(), 1);
    let r: Vec<i64> = w[0].as_array().unwrap().iter().map(|v| v.as_i64().unwrap()).collect();
    // The window [100, 100, 800, 500] in a frame of the 8 pt padded crop.
    assert_eq!(r, [13, 12, 1254, 776]);
}

#[test]
fn live_events_and_agent_voice_reach_the_ui() {
    let ui = RecUi { voice: true, ..Default::default() };
    let events = ui.events.clone();
    let (mut c, mut brain, _h, _) = session_with(Mode::DryRun, false, |_| {}, Some(ui));
    c.start_live(None).unwrap();
    assert_eq!(brain.expect("live.start"), json!({}));
    brain.say("live.state", json!({"on": true, "provider": "fake-live", "fps": 1, "audio_rate": 24000}));
    c.pump(T).unwrap();
    assert!(c.live());
    brain.0.send_binary(media::encode(MediaKind::VoiceOut, 0.1, 1, &[1, 2, 3, 4])).unwrap();
    c.pump(T).unwrap();
    brain.say("live.activity", json!({"who": "user", "active": true, "interrupted": true}));
    c.pump(T).unwrap();
    brain.say("live.transcript", json!({"role": "agent", "text": "Opening search", "final": false}));
    c.pump(T).unwrap();
    brain.say("ink.draw", json!({"shape": "rect", "params": {"x": 1, "y": 2, "w": 3, "h": 4}}));
    c.pump(T).unwrap();
    c.send_audio(&[9, 9]).unwrap();
    assert_eq!(brain.expect("media"), json!({"kind": 2, "seq": 1}));
    c.end_audio().unwrap();
    assert_eq!(brain.expect("input.audio.end"), json!({}));
    c.stop_live().unwrap();
    assert_eq!(brain.expect("live.stop"), json!({}));
    let e = events.borrow();
    assert!(e.iter().any(|e| matches!(e, UiEvent::Live(l) if l.on)));
    assert!(e.contains(&UiEvent::Voice(vec![1, 2, 3, 4])));
    assert!(e.iter().filter(|e| **e == UiEvent::VoiceFlush).count() >= 2, "barge-in and live off flush the voice");
    assert!(e.iter().any(|e| matches!(e, UiEvent::Transcript(t) if t.text == "Opening search")));
    assert!(e.iter().any(|e| matches!(e, UiEvent::Ink { ink, .. } if ink.shape == "rect")));
}

#[test]
fn at_a_person_s_pace_it_reaches_the_point_then_types_a_letter_at_a_time() {
    use rustfall_client_core::Pace;
    let pace = Pace {
        travel: Duration::from_millis(60),
        per_char: Duration::from_millis(5),
        max_typing: Duration::from_secs(1),
        style: rustfall_client_core::human::Style::Fast,
    };
    let (mut c, mut brain, h, _) = session_with(Mode::Background, true, |cfg| cfg.pace = Some(pace), None);
    assert!(c.capture_once().unwrap());
    drain(&mut brain);
    let started = std::time::Instant::now();
    let r = command(
        &mut brain,
        &mut c,
        json!([
            {"cmd_id": "c1", "line": "click 10 10", "frame_seq": 1, "mode": "background"},
            {"cmd_id": "c2", "line": "type \"héy\"", "frame_seq": 1, "mode": "background"},
        ]),
    );
    assert!(r.iter().all(|r| r["ok"] == json!(true)), "{r:?}");
    assert!(started.elapsed() >= Duration::from_millis(60), "waited for the cursor to arrive");
    let typed: Vec<String> = h
        .posted
        .borrow()
        .iter()
        .filter_map(|(_, e)| if let PlannedEvent::Unicode { text } = e { Some(text.clone()) } else { None })
        .collect();
    assert_eq!(typed, ["h", "é", "y"]);
}

#[test]
fn steered_and_queued_input_and_memory_reach_the_ui() {
    let ui = RecUi::default();
    let events = ui.events.clone();
    let (mut c, mut brain, _h, _) = session_with(Mode::DryRun, false, |_| {}, Some(ui));
    c.send_text("also open the calendar").unwrap();
    assert_eq!(brain.expect("input.text.append"), json!({"text": "also open the calendar"}));
    brain.say("task.input", json!({"task_id": 3, "action": "queued", "text": "open the calendar", "position": 2}));
    assert!(matches!(c.pump(T).unwrap(), Some(BrainEvent::TaskInput(i)) if i.position == Some(2)));
    brain.say("task.input", json!({"task_id": 3, "action": "steered", "text": "use the blue one"}));
    c.pump(T).unwrap();
    brain.say("task.updated", json!({"task_id": 3, "state": "stopped", "title": "Tidy", "outcome": "timeout"}));
    c.pump(T).unwrap();

    c.memory_get().unwrap();
    assert_eq!(brain.expect("memory.get"), json!({}));
    c.memory_set(&MemorySet { preferences: Some(vec!["Use British English".into()]), app_notes: None }).unwrap();
    assert_eq!(brain.expect("memory.set"), json!({"preferences": ["Use British English"]}));
    c.memory_clear(&MemoryClear { scope: Some("app_notes".into()), app: Some("Mail".into()) }).unwrap();
    assert_eq!(brain.expect("memory.clear"), json!({"scope": "app_notes", "app": "Mail"}));
    c.activate_task("3").unwrap();
    assert_eq!(brain.expect("task.activate"), json!({"task_id": "3"}));
    brain.say("memory.state", json!({"preferences": ["Use British English"], "app_notes": {"mail": ["Sign off Best"]}}));
    c.pump(T).unwrap();

    let e = events.borrow();
    assert!(e.iter().any(|e| matches!(e, UiEvent::TaskInput(i) if i.action == "queued" && i.position == Some(2))));
    assert!(e.iter().any(|e| matches!(e, UiEvent::TaskInput(i) if i.action == "steered" && i.position.is_none())));
    assert!(e.iter().any(|e| matches!(e, UiEvent::Task(t) if t.outcome.as_deref() == Some("timeout"))));
    assert!(e.iter().any(|e| matches!(e, UiEvent::Memory(m) if m.app_notes["mail"] == ["Sign off Best"])));
}

#[test]
fn a_slow_reply_still_clicks_when_its_frame_was_dropped_but_the_mapping_held() {
    let (mut c, mut brain, _h) = session(Mode::DryRun, false);
    for _ in 0..40 {
        assert!(c.capture_once().unwrap());
        brain.expect("media");
        brain.expect("media.frame.meta");
    }
    let r = command(
        &mut brain,
        &mut c,
        json!([
            {"cmd_id": "s1", "line": "click 640 360", "frame_seq": 2, "mode": "dry-run"},
            {"cmd_id": "s2", "line": "click 640 360", "frame_seq": 41, "mode": "dry-run"},
        ]),
    );
    assert_eq!(r[0]["observed"]["via"], json!("dry-run"), "{r:?}");
    assert_eq!(r[1]["error"], json!("no_frame_mapping"), "a frame never sent has no mapping");
}

// ------------------------------------------------------------ whole-screen tables

const FRONT: TargetBinding = TargetBinding { pid: 77, start_time: 8 };

fn front_session(front: Option<&str>) -> (Client<MemTransport>, Brain, FakeHandles, Value) {
    let (client_end, brain_end) = mem_pair();
    let (backends, h) = fakes::backends(None);
    *h.front.borrow_mut() = front.map(|n| Frontmost { binding: FRONT, name: n.into(), bundle: Some("com.example.app".into()) });
    let mut brain = Brain(brain_end);
    brain.say("session.created", json!({"session": "s_1", "brain": "rustfall/0.2"}));
    let mut c = Client::new(ClientConfig::new("rustfall-test/0.1"), client_end, backends);
    c.start(Duration::from_secs(1)).unwrap();
    let create = brain.expect("session.create");
    (c, brain, h, create)
}

fn node(role: &str, title: &str, rect: [i64; 4]) -> AxNode {
    AxNode { role: role.into(), title: Some(title.into()), enabled: true, owner: Some(FRONT), rect, ..Default::default() }
}

#[test]
fn a_whole_screen_session_sends_the_frontmost_apps_table_without_password_values() {
    let (mut c, mut brain, h, create) = front_session(Some("Notes"));
    assert_eq!(create["capabilities"], json!(["ax.query", "ax.elements", "ax.elements.frontmost"]));
    assert!(create.get("target_app").is_none_or(Value::is_null));
    let mut pw = node("field", "Password", [10, 50, 200, 20]);
    pw.secure = true;
    pw.value = Some("hunter2".into());
    pw.ax_role = Some("AXTextField".into());
    pw.children.push(node("text", "under the password", [12, 52, 10, 10]));
    let mut search = node("field", "Search", [10, 10, 200, 20]);
    search.ax_role = Some("AXTextField".into());
    let mut other = node("button", "Other app", [10, 90, 50, 20]);
    other.owner = Some(TargetBinding { pid: 1, start_time: 1 });
    h.tree.borrow_mut().extend([search, pw, node("button", "Send", [10, 100, 50, 20]), other]);
    assert!(c.capture_once().unwrap());
    brain.expect("media");
    brain.expect("media.frame.meta");
    let table = brain.expect("ax.elements");
    assert_eq!((table["app"].clone(), table["bundle"].clone()), (json!("Notes"), json!("com.example.app")));
    let els = table["elements"].as_array().unwrap();
    let titles: Vec<_> = els.iter().map(|e| e["title"].as_str().unwrap()).collect();
    assert_eq!(titles, ["Search", "Password", "Send"], "another process and what is under a password field are not listed");
    assert_eq!(els[0]["ax_role"], json!("AXTextField"));
    assert_eq!(els[1]["subrole"], json!("AXSecureTextField"));
    assert!(els[1].get("value").is_none(), "{}", els[1]);
    assert_eq!(*h.ax_reads.borrow(), vec![FRONT], "only the frontmost app is read");
    // Same table again: unchanged. A different frontmost app is a new table.
    assert!(c.capture_once().unwrap());
    brain.expect("media");
    brain.expect("media.frame.meta");
    let again = brain.expect("ax.elements");
    assert_eq!((again["unchanged"].clone(), again["app"].clone()), (json!(true), json!("Notes")));
    h.front.borrow_mut().as_mut().unwrap().name = "Mail".into();
    assert!(c.capture_once().unwrap());
    brain.expect("media");
    brain.expect("media.frame.meta");
    let next = brain.expect("ax.elements");
    assert_eq!((next["app"].clone(), next.get("unchanged").is_none()), (json!("Mail"), true));
}

#[test]
fn a_whole_screen_element_line_acts_on_the_frontmost_app_while_it_is_in_front() {
    let (client_end, brain_end) = mem_pair();
    let (backends, h) = fakes::backends(None);
    *h.front.borrow_mut() = Some(Frontmost { binding: FRONT, name: "Notes".into(), bundle: None });
    let mut brain = Brain(brain_end);
    brain.say("session.created", json!({"session": "s_1", "brain": "rustfall/0.2"}));
    let mut cfg = ClientConfig::new("rustfall-test/0.1");
    cfg.mode = Mode::Background;
    let mut c = Client::new(cfg, client_end, backends);
    c.start(Duration::from_secs(1)).unwrap();
    brain.expect("session.create");
    h.tree.borrow_mut().push(node("button", "Send", [10, 100, 50, 20]));
    assert!(c.capture_once().unwrap());
    drain(&mut brain);
    let el = json!({"table": "t1", "n": 1});
    let r = command(
        &mut brain,
        &mut c,
        json!([{"cmd_id": "c1", "line": "press #1", "frame_seq": 1, "mode": "background", "element": el}]),
    );
    assert_eq!(r[0]["observed"]["via"], json!("ax-press"), "{r:?}");
    assert_eq!(h.acted.borrow().len(), 1);
    // Another app came forward: the table no longer describes what is in front.
    h.front.borrow_mut().as_mut().unwrap().binding = TargetBinding { pid: 78, start_time: 9 };
    let r = command(
        &mut brain,
        &mut c,
        json!([{"cmd_id": "c2", "line": "press #1", "frame_seq": 1, "mode": "background", "element": el}]),
    );
    assert_eq!(r[0]["error"], json!("stale_target"));
    assert_eq!(h.acted.borrow().len(), 1);
}

#[test]
fn a_backend_that_cannot_name_the_frontmost_app_sends_no_tables() {
    let (mut c, mut brain, h, create) = front_session(None);
    assert_eq!(create["capabilities"], json!(["ax.query"]));
    h.tree.borrow_mut().push(node("button", "Send", [10, 100, 50, 20]));
    assert!(c.capture_once().unwrap());
    brain.expect("media");
    brain.expect("media.frame.meta");
    assert!(brain.idle());
    assert!(h.ax_reads.borrow().is_empty());
}

// ------------------------------------------------------------ typing like a person

#[test]
fn typing_is_a_character_at_a_time_with_no_pace_set_and_takes_human_time() {
    let (mut c, mut brain, h, _) = session_with(Mode::Background, false, |_| {}, None);
    c.capture_once().unwrap();
    drain(&mut brain);
    let started = Instant::now();
    let r = command(
        &mut brain,
        &mut c,
        json!([{"cmd_id": "c1", "line": "type \"lichess.org\"", "frame_seq": 1, "mode": "background"}]),
    );
    assert_eq!(r[0]["ok"], json!(true), "{r:?}");
    let typed: Vec<String> = h
        .posted
        .borrow()
        .iter()
        .filter_map(|(_, e)| if let PlannedEvent::Unicode { text } = e { Some(text.clone()) } else { None })
        .collect();
    assert_eq!(typed.concat(), "lichess.org");
    assert_eq!(typed.len(), 11, "one post per character");
    // 10 gaps of 18 to 45 ms, longer after the full stop: well over 180 ms, under the cap.
    let took = started.elapsed();
    assert!(took >= Duration::from_millis(180) && took < Duration::from_millis(2500), "{took:?}");
}

#[test]
fn a_stop_between_two_characters_cuts_the_word_short() {
    let (mut c, mut brain, h, _) = session_with(Mode::Background, false, |_| {}, None);
    c.capture_once().unwrap();
    drain(&mut brain);
    let (inside_tx, inside) = channel();
    // Block once the third character is out: Esc lands mid-word.
    *h.block.borrow_mut() = Some(Block { after: 3, inside: inside_tx });
    let safety = c.safety();
    let tap = std::thread::spawn(move || {
        inside.recv_timeout(Duration::from_secs(5)).expect("blocked mid-word");
        let esc = |t| user(UserEventKind::KeyDown { escape: true }, t);
        (safety.observe(esc(2.0)), safety.observe(esc(2.3)))
    });
    let started = Instant::now();
    brain.say(
        "computer.commands",
        json!({"cmds": [{"cmd_id": "c1", "line": "type \"hello world\"", "frame_seq": 1, "mode": "background"}]}),
    );
    c.pump(T).unwrap();
    assert_eq!(tap.join().unwrap(), (Decision::Ignore, Decision::KillAll));
    assert!(started.elapsed() < Duration::from_secs(2), "stopped at once");
    let typed: String = h
        .posted
        .borrow()
        .iter()
        .filter_map(|(_, e)| if let PlannedEvent::Unicode { text } = e { Some(text.clone()) } else { None })
        .collect();
    assert_eq!(typed, "hel", "nothing after the interruption");
}

#[test]
fn dry_run_types_nothing() {
    let (mut c, mut brain, h, _) = session_with(Mode::DryRun, false, |_| {}, None);
    c.capture_once().unwrap();
    drain(&mut brain);
    let r =
        command(&mut brain, &mut c, json!([{"cmd_id": "c1", "line": "type \"lichess.org\"", "frame_seq": 1, "mode": "dry-run"}]));
    assert_eq!(r[0]["ok"], json!(true), "{r:?}");
    assert!(h.posted.borrow().is_empty() && h.acted.borrow().is_empty());
}

/// A key line planned on a frame the client no longer keeps still runs (it
/// has no point to map); a pointer line on that frame is still refused.
#[test]
fn a_key_line_outlives_its_frame_a_pointer_line_does_not() {
    let (mut c, mut brain, _h) = session(Mode::DryRun, false);
    assert!(c.capture_once().unwrap());
    brain.expect("media");
    brain.expect("media.frame.meta");
    let r = command(
        &mut brain,
        &mut c,
        json!([
            {"cmd_id": "k1", "line": "press return", "frame_seq": 99, "mode": "dry-run"},
            {"cmd_id": "k2", "line": "type \"lichess.org\"", "frame_seq": 99, "mode": "dry-run"},
            {"cmd_id": "k3", "line": "click 640 360", "frame_seq": 99, "mode": "dry-run"},
        ]),
    );
    assert_eq!(r[0]["observed"]["via"], json!("dry-run"));
    assert_eq!(r[1]["observed"]["via"], json!("dry-run"));
    assert_eq!(r[2]["error"], json!("no_frame_mapping"));
}
