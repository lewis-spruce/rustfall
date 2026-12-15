//! The macOS side of [`crate::host`], over the `rustfall-macos` backends.
//! No FFI here: capture, posting, the tap and AX are the client's.

use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Instant;

use rustfall_client_core::backend::{Capture, Change};
use rustfall_client_core::lines::Button;
use rustfall_client_core::privacy::{CaptureScope, plan_capture};
use rustfall_client_core::protocol::Mode;
use rustfall_client_core::safety::{Decision, Safety};
use rustfall_macos::ax::AxNode;
use rustfall_macos::capture::MacCapture;
use rustfall_macos::events::{Kind, OsEvent as MacEvent};
use rustfall_macos::poster::{CgPoster, PostTarget};
use rustfall_macos::sys;
use rustfall_macos::takeover::{PointerTolerance, Takeover};
use rustfall_macos::tap::InputTap;

use super::{CaptureSettings, Grabbed, Grabber, InputCallback, KillCallback};
use crate::act::ax::AxElement;
use crate::act::events::OsEvent;
use crate::act::executor::InputBackend;
use crate::error::{Error, Result};
use crate::safety::killswitch::KillSwitch;
use crate::types::DisplayGeometry;

pub fn displays() -> Vec<DisplayGeometry> {
    let main = sys::main_display().id;
    sys::displays()
        .into_iter()
        .map(|d| DisplayGeometry {
            display_id: d.id,
            x: d.x,
            y: d.y,
            width_pt: d.width_pt,
            height_pt: d.height_pt,
            scale: d.scale,
            is_main: d.id == main,
        })
        .collect()
}

pub fn pointer() -> (f64, f64) {
    sys::pointer()
}

/// Full-screen ScreenCaptureKit grabs of one display, planned by the client
/// core's privacy rules. rustfall's own windows are left out of the frame.
pub struct ScreenGrabber {
    display: u32,
    capture: MacCapture,
}

impl ScreenGrabber {
    pub fn new(display: u32, settings: CaptureSettings) -> Self {
        let mut capture = MacCapture::new(None);
        capture.max_edge = settings.max_edge;
        capture.jpeg_quality = settings.jpeg_quality as f64 / 100.0;
        ScreenGrabber { display, capture }
    }
}

impl Grabber for ScreenGrabber {
    fn grab(&mut self) -> std::result::Result<Grabbed, String> {
        let bounds = self.capture.display_bounds(self.display).ok_or("display not active (unknown, or asleep)")?;
        let scope = CaptureScope::FullScreen { display: self.display };
        let plan = plan_capture(&scope, bounds, &[]).map_err(|r| format!("capture refused: {r:?}"))?;
        let f = self.capture.grab(self.display, &plan)?;
        let changed = match f.change {
            Change::Changed(_) => Some(true),
            Change::Unchanged => Some(false),
            Change::Unknown => None,
        };
        Ok(Grabbed { jpeg: f.jpeg, width: f.width, height: f.height, changed })
    }
}

/// Brain-planned event to the client's macOS event. Sleeps never get here:
/// the executor waits them out against the kill switch.
fn to_mac(e: &OsEvent) -> Result<MacEvent> {
    let kind = match e.kind {
        "mouse_move" => Kind::MouseMove,
        "mouse_down" => Kind::MouseDown,
        "mouse_up" => Kind::MouseUp,
        "mouse_drag" => Kind::MouseDrag,
        "key_down" => Kind::KeyDown,
        "key_up" => Kind::KeyUp,
        "scroll" => Kind::Scroll,
        "unicode" => Kind::Unicode,
        "sleep" => Kind::Sleep,
        other => return Err(Error::value(format!("unknown OS event {other}"))),
    };
    let button = match e.button.as_str() {
        "right" => Button::Right,
        "middle" => Button::Middle,
        _ => Button::Left,
    };
    let mut m = MacEvent::new(kind);
    m.x = e.x;
    m.y = e.y;
    m.button = button;
    m.click_state = e.click_state;
    m.key = e.key.as_deref().map(|k| rustfall_macos::keys::normalize(k).unwrap_or_else(|| k.to_string()));
    m.flags = e.flags;
    m.text = e.text.clone();
    m.dx = e.dx.clamp(i32::MIN as i64, i32::MAX as i64) as i32;
    m.dy = e.dy.clamp(i32::MIN as i64, i32::MAX as i64) as i32;
    m.ms = e.ms.max(0) as u64;
    Ok(m)
}

type Job = (MacEvent, Sender<std::result::Result<(), String>>);

/// Posts through a `CgPoster` owned by its own thread (CoreGraphics objects
/// stay on the thread that made them).
struct LivePoster {
    jobs: Option<Sender<Job>>,
    thread: Option<JoinHandle<()>>,
}

impl InputBackend for LivePoster {
    fn name(&self) -> &str {
        "quartz"
    }
    fn post(&mut self, ev: &OsEvent) -> Result<()> {
        let e = to_mac(ev)?;
        let (tx, rx) = channel();
        let jobs = self.jobs.as_ref().ok_or_else(|| Error::runtime("input poster stopped"))?;
        jobs.send((e, tx)).map_err(|_| Error::runtime("input poster stopped"))?;
        rx.recv().map_err(|_| Error::runtime("input poster stopped"))?.map_err(Error::runtime)
    }
}

impl Drop for LivePoster {
    fn drop(&mut self) {
        self.jobs = None;
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

pub fn live_input() -> Result<Box<dyn InputBackend>> {
    if !rustfall_macos::poster::can_post() {
        return Err(Error::runtime(
            "posting events needs Accessibility for this terminal (System Settings > Privacy & Security > Accessibility)",
        ));
    }
    let (jobs, rx) = channel::<Job>();
    let thread = std::thread::Builder::new()
        .name("rustfall-input".into())
        .spawn(move || {
            let mut poster = CgPoster::new();
            for (e, reply) in rx {
                let _ = reply.send(poster.post(&e, PostTarget::System));
            }
        })
        .map_err(|e| Error::runtime(e.to_string()))?;
    Ok(Box::new(LivePoster { jobs: Some(jobs), thread: Some(thread) }))
}

/// The client's listen-only tap, read on a thread that feeds the client
/// core's `Safety`: Esc twice trips the brain's kill switch; with
/// `on_input`, deliberate user input (the client's takeover rules: a click,
/// a key, or 3 pointer moves within 250 ms) interrupts the agent.
pub struct Tap {
    tap: InputTap,
    reader: Option<JoinHandle<()>>,
}

impl Tap {
    pub fn start(
        killswitch: Arc<KillSwitch>,
        on_input: Option<InputCallback>,
        on_kill: Option<KillCallback>,
        last_input: Arc<Mutex<Option<Instant>>>,
    ) -> std::result::Result<Tap, String> {
        let (tap, rx) = InputTap::start()?;
        let interrupts = on_input.is_some();
        let reader = std::thread::Builder::new()
            .name("rustfall-stop-tap".into())
            .spawn(move || {
                let safety = Safety::new(interrupts);
                safety.set_busy(interrupts);
                let mut takeover = Takeover::new(Mode::Drive, PointerTolerance::default(), Some(interrupts));
                for e in rx {
                    if e.is_ours() {
                        continue;
                    }
                    *last_input.lock().unwrap() = Some(Instant::now());
                    let Some(ue) = takeover.feed(&e, interrupts) else { continue };
                    match safety.observe(ue) {
                        Decision::KillAll => {
                            killswitch.trigger("Esc pressed twice");
                            if let Some(k) = &on_kill {
                                k();
                            }
                        }
                        Decision::Interrupt => {
                            let _ = safety.take_pending();
                            if let Some(cb) = &on_input {
                                cb(if e.is_escape() { "key_down" } else { "input" });
                            }
                        }
                        Decision::Ignore => {}
                    }
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(Tap { tap, reader: Some(reader) })
    }

    pub fn stop(&mut self) {
        self.tap.stop(); // ends the run loop; the reader ends with the channel
        if let Some(t) = self.reader.take() {
            let _ = t.join();
        }
    }
}

fn describe(n: &AxNode) -> AxElement {
    let f = n.frame().unwrap_or_default();
    AxElement {
        role: n.role(),
        subrole: n.subrole(),
        title: n.string_or_empty("AXTitle"),
        description: n.string_or_empty("AXDescription"),
        value: n.value().unwrap_or_default(), // None for secure fields
        x: f[0],
        y: f[1],
        w: f[2],
        h: f[3],
    }
}

/// The element at a global point (asked of the app whose window is
/// frontmost there) and up to `depth` ancestors below the application.
pub fn element_chain(gx: f64, gy: f64, depth: usize) -> Vec<AxElement> {
    let inside = |b: [f64; 4]| gx >= b[0] && gx < b[0] + b[2] && gy >= b[1] && gy < b[1] + b[3];
    let Some(row) = sys::window_rows(true).into_iter().find(|w| w.alpha > 0.0 && inside(w.bounds)) else {
        return Vec::new();
    };
    let Some(hit) = AxNode::application(row.pid).element_at(gx, gy) else {
        return Vec::new();
    };
    let mut chain = vec![describe(&hit)];
    let mut cur = hit;
    for _ in 0..depth {
        let Some(p) = cur.parent() else { break };
        let d = describe(&p);
        if d.role == "AXApplication" {
            break;
        }
        chain.push(d);
        cur = p;
    }
    chain
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn brain_events_map_to_client_events() {
        let mut e = OsEvent::new("key_down");
        e.key = Some("ctrl".into());
        e.flags = 0x40000;
        let m = to_mac(&e).unwrap();
        assert_eq!((m.kind, m.key.as_deref(), m.flags), (Kind::KeyDown, Some("control"), 0x40000));
        let mut e = OsEvent::new("mouse_down");
        (e.x, e.y, e.button, e.click_state) = (Some(10.0), Some(20.0), "right".into(), 2);
        let m = to_mac(&e).unwrap();
        assert_eq!((m.point(), m.button, m.click_state), (Some((10.0, 20.0)), Button::Right, 2));
        let mut e = OsEvent::new("scroll");
        e.dy = -3;
        assert_eq!(to_mac(&e).unwrap().dy, -3);
        assert!(to_mac(&OsEvent::new("warp")).is_err());
    }
}
