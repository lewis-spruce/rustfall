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
use rustfall_macos::takeover::{ObservedInput, PointerTolerance, Takeover};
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
        let mut logic = TapLogic::new(killswitch, on_input, on_kill, last_input);
        let reader = std::thread::Builder::new()
            .name("rustfall-stop-tap".into())
            .spawn(move || {
                for e in rx {
                    logic.feed(&e);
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

/// What the stop tap does with each observed event (pure: tests feed it).
struct TapLogic {
    killswitch: Arc<KillSwitch>,
    on_input: Option<InputCallback>,
    on_kill: Option<KillCallback>,
    last_input: Arc<Mutex<Option<Instant>>>,
    safety: Safety,
    takeover: Takeover,
    interrupts: bool,
}

impl TapLogic {
    fn new(
        killswitch: Arc<KillSwitch>,
        on_input: Option<InputCallback>,
        on_kill: Option<KillCallback>,
        last_input: Arc<Mutex<Option<Instant>>>,
    ) -> Self {
        // Without on_input (dry-run) only Esc twice matters.
        let interrupts = on_input.is_some();
        let safety = Safety::new(interrupts);
        safety.set_busy(interrupts);
        let takeover = Takeover::new(Mode::Drive, PointerTolerance::default(), Some(interrupts));
        TapLogic { killswitch, on_input, on_kill, last_input, safety, takeover, interrupts }
    }

    fn feed(&mut self, e: &ObservedInput) {
        if e.is_ours() {
            return;
        }
        *self.last_input.lock().unwrap() = Some(Instant::now());
        let Some(ue) = self.takeover.feed(e, self.interrupts) else { return };
        match self.safety.observe(ue) {
            Decision::KillAll => {
                self.killswitch.trigger("Esc pressed twice");
                if let Some(k) = &self.on_kill {
                    k();
                }
            }
            Decision::Interrupt => {
                let _ = self.safety.take_pending();
                if let Some(cb) = &self.on_input {
                    cb(if e.is_escape() { "key_down" } else { "input" });
                }
            }
            Decision::Ignore => {}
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

    /// Every key the brain can plan has the same code in the client.
    #[test]
    fn brain_key_names_post_the_same_codes() {
        for (name, code) in crate::act::keys::KEY_CODES {
            let m = to_mac(&OsEvent { key: Some(name.to_string()), ..OsEvent::new("key_down") }).unwrap();
            assert_eq!(rustfall_macos::keys::code(m.key.as_deref().unwrap()), Some(*code), "{name}");
        }
    }

    use rustfall_client_core::safety::EVENT_TAG;
    use rustfall_macos::keys::ESCAPE_KEY_CODE;
    use rustfall_macos::takeover::InputKind;

    struct Seen {
        logic: TapLogic,
        ks: Arc<KillSwitch>,
        kills: Arc<Mutex<u32>>,
        inputs: Arc<Mutex<u32>>,
    }

    fn tap(live: bool) -> Seen {
        let (ks, kills, inputs) = (Arc::new(KillSwitch::default()), Arc::new(Mutex::new(0)), Arc::new(Mutex::new(0)));
        let (k2, i2) = (kills.clone(), inputs.clone());
        let on_input: Option<InputCallback> = live.then(|| Arc::new(move |_: &str| *i2.lock().unwrap() += 1) as InputCallback);
        let on_kill: KillCallback = Arc::new(move || *k2.lock().unwrap() += 1);
        Seen { logic: TapLogic::new(ks.clone(), on_input, Some(on_kill), Arc::default()), ks, kills, inputs }
    }

    fn esc(t: f64) -> ObservedInput {
        ObservedInput { key_code: Some(ESCAPE_KEY_CODE), ..ObservedInput::new(InputKind::KeyDown, t) }
    }

    fn mv(t: f64) -> ObservedInput {
        ObservedInput { x: Some(100.0 + t * 1000.0), y: Some(100.0), ..ObservedInput::new(InputKind::MouseMove, t) }
    }

    #[test]
    fn esc_twice_trips_the_kill_switch() {
        let mut s = tap(false);
        s.logic.feed(&esc(0.0));
        s.logic.feed(&esc(2.5)); // too slow
        assert!(!s.ks.stopped());
        s.logic.feed(&esc(2.9));
        assert!(s.ks.stopped() && *s.kills.lock().unwrap() == 1);
        assert!(s.logic.last_input.lock().unwrap().is_some());

        let mut ours = tap(false);
        for t in [0.0, 0.3] {
            ours.logic.feed(&ObservedInput { user_data: EVENT_TAG, ..esc(t) });
        }
        assert!(!ours.ks.stopped(), "our own posted Esc never stops anything");
        assert!(ours.logic.last_input.lock().unwrap().is_none());
    }

    #[test]
    fn user_input_interrupts_only_when_live_and_deliberate() {
        let mut dry = tap(false);
        dry.logic.feed(&ObservedInput::new(InputKind::MouseDown, 0.0));
        assert_eq!(*dry.inputs.lock().unwrap(), 0);

        let mut live = tap(true);
        live.logic.feed(&mv(0.0));
        live.logic.feed(&mv(0.1));
        assert_eq!(*live.inputs.lock().unwrap(), 0, "two moves are not a takeover");
        live.logic.feed(&mv(0.2));
        assert_eq!(*live.inputs.lock().unwrap(), 1, "three moves within 250 ms are");
        live.logic.feed(&ObservedInput::new(InputKind::MouseDown, 1.0));
        assert_eq!(*live.inputs.lock().unwrap(), 2);
        assert!(!live.ks.stopped());
    }
}
