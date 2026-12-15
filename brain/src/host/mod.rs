//! This computer, for the brain's standalone paths (`rustfall run`, `bench`,
//! `doctor`, and a session without a client): displays, screen capture,
//! input, the stop tap and accessibility reads.
//!
//! The brain carries no OS code of its own. On macOS everything here goes
//! through the `rustfall-macos` client backends (ScreenCaptureKit capture,
//! CGEvent posting, the listen-only tap, the AX API) with the client core's
//! capture planning and safety rules, so `rustfall run` and the app share one
//! implementation. Elsewhere `run` stays dry-run and live input is refused.

#[cfg(target_os = "macos")]
mod macos;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::json;

use crate::act::ax::AxElement;
use crate::act::executor::InputBackend;
use crate::capture::ring::FrameRing;
use crate::clock::SessionClock;
use crate::config::Config;
use crate::error::{Error, Result};
use crate::pyfmt::py_round;
use crate::safety::killswitch::KillSwitch;
use crate::types::{DisplayGeometry, Frame};

/// The capture backend name in run output, logs and frame metadata.
pub const CAPTURE_BACKEND: &str = "screencapturekit";

fn capture_error(msg: impl Into<String>) -> Error {
    Error::new("CaptureError", msg)
}

/// Active displays, main display first, then left to right.
pub fn list_displays() -> Result<Vec<DisplayGeometry>> {
    #[cfg(target_os = "macos")]
    {
        let mut out = macos::displays();
        out.sort_by(|a, b| (!a.is_main, a.x, a.y).partial_cmp(&(!b.is_main, b.x, b.y)).unwrap_or(std::cmp::Ordering::Equal));
        Ok(out)
    }
    #[cfg(not(target_os = "macos"))]
    {
        Err(Error::runtime("display enumeration needs macOS in this build"))
    }
}

pub fn cursor_position() -> Result<(f64, f64)> {
    #[cfg(target_os = "macos")]
    {
        Ok(macos::pointer())
    }
    #[cfg(not(target_os = "macos"))]
    {
        Err(Error::runtime("cursor position needs macOS in this build"))
    }
}

pub fn display_at(x: f64, y: f64, displays: &[DisplayGeometry]) -> Option<DisplayGeometry> {
    displays.iter().find(|d| d.x <= x && x < d.x + d.width_pt && d.y <= y && y < d.y + d.height_pt).copied()
}

/// index 0 = display under the cursor; 1..N = sorted list (main first).
pub fn pick_display(index: i64) -> Result<DisplayGeometry> {
    let displays = list_displays()?;
    pick_from(&displays, index, cursor_position().ok())
}

pub fn pick_from(displays: &[DisplayGeometry], index: i64, cursor: Option<(f64, f64)>) -> Result<DisplayGeometry> {
    if displays.is_empty() {
        return Err(Error::runtime("no active display: the screen is asleep or locked, wake it and retry"));
    }
    if index > 0 {
        return Ok(displays[(index as usize).min(displays.len()) - 1]);
    }
    Ok(cursor.and_then(|(x, y)| display_at(x, y, displays)).unwrap_or(displays[0]))
}

/// One grabbed, scaled and JPEG-encoded frame.
pub struct Grabbed {
    pub jpeg: Vec<u8>,
    pub width: u32,
    pub height: u32,
    /// Whether the picture changed since the last grab; None = not known.
    pub changed: Option<bool>,
}

/// Grabs one display. Built and used on one thread (the OS objects behind it
/// need not be `Send`).
pub trait Grabber {
    fn grab(&mut self) -> std::result::Result<Grabbed, String>;
}

/// Builds a grabber on the thread that will use it.
pub type GrabberFactory = Box<dyn FnOnce() -> Box<dyn Grabber> + Send>;

/// The settings a capture runs with (from the config).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CaptureSettings {
    pub fps: f64,
    pub max_edge: u32,
    /// 1..=100
    pub jpeg_quality: u8,
    pub heartbeat_s: f64,
}

impl CaptureSettings {
    pub fn from_config(cfg: &Config) -> Self {
        CaptureSettings {
            fps: cfg.fps,
            max_edge: cfg.max_edge.clamp(1, u32::MAX as i64) as u32,
            jpeg_quality: cfg.jpeg_quality.clamp(1, 100) as u8,
            heartbeat_s: cfg.heartbeat_s,
        }
    }
}

/// Check a `--capture-backend` / `--exclude-app` request before capturing.
pub fn check_capture(prefer: &str, exclude_bundle_ids: &[String]) -> Result<()> {
    if !matches!(prefer, "auto" | "sck" | "screencapturekit" | "mss") {
        return Err(capture_error(format!("unknown capture backend {prefer}")));
    }
    if !exclude_bundle_ids.is_empty() {
        // Never silently ignore a privacy request.
        return Err(capture_error(
            "--exclude-app is not supported: rustfall run captures the whole display (minus its own windows); \
             to limit capture to one app use the rustfall app in Private mode",
        ));
    }
    let mut errors: Vec<&str> = Vec::new();
    if prefer != "mss" {
        if cfg!(target_os = "macos") {
            return Ok(());
        }
        errors.push("sck: ScreenCaptureKit needs macOS");
    }
    if prefer != "sck" && prefer != "screencapturekit" {
        errors.push("mss: not available in this build");
    }
    Err(capture_error(errors.join("; ")))
}

/// A grabber for `display` on this computer, privacy rules applied (full
/// screen, rustfall's own windows left out). Call on the thread that uses it.
pub fn screen_grabber(display: DisplayGeometry, settings: CaptureSettings) -> Result<Box<dyn Grabber>> {
    #[cfg(target_os = "macos")]
    {
        Ok(Box::new(macos::ScreenGrabber::new(display.display_id, settings)))
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (display, settings);
        Err(capture_error("screen capture needs macOS in this build"))
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct CaptureStats {
    pub grabs: u64,
    pub kept: u64,
    pub errors: u64,
    /// grab, scale and encode, ms
    pub grab_ms: f64,
    /// encode alone, when the backend reports it separately (else 0)
    pub encode_ms: f64,
}

/// Continuous capture on a background thread: grabs at up to `fps`, keeps
/// changed frames (and one every `heartbeat_s`), pushes them into the ring.
pub struct ScreenCapture {
    pub display: DisplayGeometry,
    pub settings: CaptureSettings,
    pub backend_name: String,
    factory: Option<GrabberFactory>,
    clock: SessionClock,
    ring: Arc<FrameRing>,
    stats: Arc<Mutex<CaptureStats>>,
    last_error: Arc<Mutex<Option<String>>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl ScreenCapture {
    /// Screen capture of `display` on this computer.
    pub fn screen(display: DisplayGeometry, settings: CaptureSettings, clock: SessionClock, ring: Arc<FrameRing>) -> Self {
        let factory: GrabberFactory = Box::new(move || match screen_grabber(display, settings) {
            Ok(g) => g,
            Err(e) => Box::new(Failing(e.message)),
        });
        Self::with_grabber(CAPTURE_BACKEND, factory, display, settings, clock, ring)
    }

    /// Capture through any grabber (tests, offline runs).
    pub fn with_grabber(
        name: &str,
        factory: GrabberFactory,
        display: DisplayGeometry,
        settings: CaptureSettings,
        clock: SessionClock,
        ring: Arc<FrameRing>,
    ) -> Self {
        ScreenCapture {
            display,
            settings,
            backend_name: name.to_string(),
            factory: Some(factory),
            clock,
            ring,
            stats: Arc::new(Mutex::new(CaptureStats::default())),
            last_error: Arc::new(Mutex::new(None)),
            stop: Arc::new(AtomicBool::new(false)),
            thread: None,
        }
    }

    pub fn stats(&self) -> CaptureStats {
        self.stats.lock().unwrap().clone()
    }

    pub fn last_error(&self) -> Option<String> {
        self.last_error.lock().unwrap().clone()
    }

    pub fn start(&mut self) {
        let Some(factory) = self.factory.take() else { return };
        let mut tick = Tick {
            name: self.backend_name.clone(),
            display: self.display,
            heartbeat_s: self.settings.heartbeat_s,
            clock: self.clock,
            ring: self.ring.clone(),
            stats: self.stats.clone(),
            last_error: self.last_error.clone(),
            last_kept: None,
        };
        let stop = self.stop.clone();
        let period = Duration::from_secs_f64(1.0 / self.settings.fps.max(0.1));
        self.thread = Some(
            std::thread::Builder::new()
                .name("rustfall-capture".into())
                .spawn(move || {
                    let mut grabber = factory();
                    while !stop.load(Ordering::SeqCst) {
                        let start = Instant::now();
                        tick.once(grabber.as_mut());
                        let until = Instant::now() + period.saturating_sub(start.elapsed());
                        while !stop.load(Ordering::SeqCst) && Instant::now() < until {
                            std::thread::sleep(Duration::from_millis(5).min(until - Instant::now()));
                        }
                    }
                })
                .expect("capture thread"),
        );
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for ScreenCapture {
    fn drop(&mut self) {
        self.stop();
    }
}

impl crate::server::session::LocalCapture for ScreenCapture {
    fn start(&mut self) {
        ScreenCapture::start(self)
    }
    fn stop(&mut self) {
        ScreenCapture::stop(self)
    }
}

struct Failing(String);

impl Grabber for Failing {
    fn grab(&mut self) -> std::result::Result<Grabbed, String> {
        Err(self.0.clone())
    }
}

/// One capture step's state, owned by the capture thread.
struct Tick {
    name: String,
    display: DisplayGeometry,
    heartbeat_s: f64,
    clock: SessionClock,
    ring: Arc<FrameRing>,
    stats: Arc<Mutex<CaptureStats>>,
    last_error: Arc<Mutex<Option<String>>>,
    last_kept: Option<f64>,
}

impl Tick {
    fn once(&mut self, grabber: &mut dyn Grabber) {
        let t = self.clock.now();
        let t0 = Instant::now();
        let g = match grabber.grab() {
            Ok(g) => g,
            Err(e) => {
                // keep capturing; surface the last error
                self.stats.lock().unwrap().errors += 1;
                *self.last_error.lock().unwrap() = Some(e);
                return;
            }
        };
        let grab_ms = py_round(t0.elapsed().as_secs_f64() * 1000.0, 1);
        {
            let mut s = self.stats.lock().unwrap();
            s.grabs += 1;
            s.grab_ms = grab_ms;
        }
        let changed = g.changed.unwrap_or(true);
        let heartbeat = self.last_kept.is_none_or(|k| t - k >= self.heartbeat_s);
        if !changed && !heartbeat {
            // The screen still matches the newest kept frame: record that so the
            // observation clock measures real staleness, not gate hold time.
            self.ring.set_verified_t(t);
            return;
        }
        self.last_kept = Some(t);
        self.stats.lock().unwrap().kept += 1;
        let mut frame = Frame::new(g.jpeg, g.width, g.height, t).with_display(self.display);
        frame.changed = changed;
        frame.diff = if changed { 255.0 } else { 0.0 };
        frame.meta.insert("grab_ms".into(), json!(grab_ms));
        frame.meta.insert("backend".into(), json!(self.name));
        self.ring.push(frame);
    }
}

/// Live input on this computer: brain-planned events posted with CGEvent,
/// tagged so the stop tap tells them from the user's own input.
pub fn live_input() -> Result<Box<dyn InputBackend>> {
    #[cfg(target_os = "macos")]
    {
        macos::live_input()
    }
    #[cfg(not(target_os = "macos"))]
    {
        Err(Error::runtime("live input needs macOS in this build; run without --live for a dry run"))
    }
}

pub type InputCallback = Arc<dyn Fn(&str) + Send + Sync>;
pub type KillCallback = Arc<dyn Fn() + Send + Sync>;

/// The listen-only stop tap: Esc twice trips the kill switch; with
/// `on_input`, the user's own input (a click, a key, a deliberate pointer
/// move) interrupts the agent. Our own posted events are ignored.
pub struct StopTap {
    last_input: Arc<Mutex<Option<Instant>>>,
    #[cfg(target_os = "macos")]
    inner: Option<macos::Tap>,
}

impl StopTap {
    /// Err when the tap cannot run (no Input Monitoring, another OS).
    pub fn start(
        killswitch: Arc<KillSwitch>,
        on_input: Option<InputCallback>,
        on_kill: Option<KillCallback>,
    ) -> std::result::Result<StopTap, String> {
        let last_input: Arc<Mutex<Option<Instant>>> = Arc::new(Mutex::new(None));
        #[cfg(target_os = "macos")]
        {
            let inner = macos::Tap::start(killswitch, on_input, on_kill, last_input.clone())?;
            Ok(StopTap { last_input, inner: Some(inner) })
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (killswitch, on_input, on_kill, last_input);
            Err("no input monitor on this platform".into())
        }
    }

    /// Seconds since the user's last input (infinite before any).
    pub fn idle_for(&self) -> f64 {
        idle_since(*self.last_input.lock().unwrap())
    }

    /// A shareable idle reader.
    pub fn idle_fn(&self) -> Arc<dyn Fn() -> f64 + Send + Sync> {
        let last = self.last_input.clone();
        Arc::new(move || idle_since(*last.lock().unwrap()))
    }

    pub fn stop(&mut self) {
        #[cfg(target_os = "macos")]
        if let Some(mut t) = self.inner.take() {
            t.stop();
        }
    }
}

impl Drop for StopTap {
    fn drop(&mut self) {
        self.stop();
    }
}

fn idle_since(t: Option<Instant>) -> f64 {
    t.map_or(f64::INFINITY, |t| t.elapsed().as_secs_f64())
}

/// The accessibility element at a global point plus up to `depth`
/// ancestors. Empty without the permission or off macOS.
pub fn ax_chain(gx: f64, gy: f64, depth: usize) -> Vec<AxElement> {
    #[cfg(target_os = "macos")]
    {
        macos::element_chain(gx, gy, depth)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (gx, gy, depth);
        Vec::new()
    }
}

/// `doctor` permission rows: (name, status, what needs it).
pub fn permission_rows() -> Vec<(String, String, String)> {
    let row = |n: &str, s: &str, w: &str| (n.to_string(), s.to_string(), w.to_string());
    #[cfg(target_os = "macos")]
    {
        use rustfall_macos::permissions::{MicStatus, status};
        let s = status();
        let ok = |b: bool| if b { "ok" } else { "MISSING" };
        let mic = match s.microphone {
            MicStatus::NotDetermined => "not asked yet",
            MicStatus::Restricted => "restricted",
            MicStatus::Denied => "DENIED",
            MicStatus::Authorized => "ok",
        };
        vec![
            row("Screen Recording", ok(s.screen_recording), "capture"),
            row("Input Monitoring", ok(s.listen_events), "user-input interrupt, Esc x2"),
            row("Post events", ok(s.post_events), "--live injection"),
            row("Accessibility", ok(s.accessibility), "AX inspect, --live injection"),
            row("Microphone", mic, "--voice"),
        ]
    }
    #[cfg(not(target_os = "macos"))]
    {
        vec![row("Screen capture", "not available", "rustfall run needs macOS; use the rustfall client for this OS")]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::ring::FrameSource;

    #[test]
    fn pick_by_index_and_cursor() {
        let a = DisplayGeometry::new(1, 0.0, 0.0, 1512.0, 982.0, 2.0);
        let mut b = DisplayGeometry::new(2, 1512.0, 0.0, 1920.0, 1080.0, 1.0);
        b.is_main = false;
        let ds = [a, b];
        assert_eq!(pick_from(&ds, 2, None).unwrap().display_id, 2);
        assert_eq!(pick_from(&ds, 9, None).unwrap().display_id, 2);
        assert_eq!(pick_from(&ds, 0, Some((2000.0, 10.0))).unwrap().display_id, 2);
        assert_eq!(pick_from(&ds, 0, Some((-5.0, 10.0))).unwrap().display_id, 1);
        assert!(pick_from(&[], 0, None).is_err());
    }

    #[test]
    fn capture_requests_are_checked() {
        assert!(check_capture("bogus", &[]).unwrap_err().message.contains("unknown capture backend"));
        assert!(check_capture("auto", &["com.apple.Safari".into()]).unwrap_err().message.contains("--exclude-app"));
        assert_eq!(check_capture("mss", &[]).unwrap_err().message, "mss: not available in this build");
        assert_eq!(check_capture("auto", &[]).is_ok(), cfg!(target_os = "macos"));
    }

    struct Script(Vec<Option<bool>>);

    impl Grabber for Script {
        fn grab(&mut self) -> std::result::Result<Grabbed, String> {
            let changed = if self.0.is_empty() { return Err("done".into()) } else { self.0.remove(0) };
            Ok(Grabbed { jpeg: vec![0xFF, 0xD8], width: 4, height: 3, changed })
        }
    }

    /// Unchanged frames are dropped (and only verify the newest) until a
    /// heartbeat is due; changed and unknown ones are kept.
    #[test]
    fn tick_keeps_changed_and_heartbeat_frames() {
        let ring = Arc::new(FrameRing::new(8));
        let d = DisplayGeometry::new(7, 0.0, 0.0, 4.0, 3.0, 1.0);
        let mut tick = Tick {
            name: "script".into(),
            display: d,
            heartbeat_s: 1000.0,
            clock: SessionClock::new(),
            ring: ring.clone(),
            stats: Arc::default(),
            last_error: Arc::default(),
            last_kept: None,
        };
        let mut g = Script(vec![Some(false), Some(false), Some(true), None]);
        for _ in 0..5 {
            tick.once(&mut g);
        }
        let s = tick.stats.lock().unwrap().clone();
        assert_eq!((s.grabs, s.kept, s.errors), (4, 3, 1));
        let frames = ring.latest(8);
        assert_eq!(frames.iter().map(|f| f.changed).collect::<Vec<_>>(), [false, true, true]);
        assert_eq!(frames[0].display.unwrap().display_id, 7);
        assert_eq!(frames[0].meta["backend"], "script");
        assert_eq!(tick.last_error.lock().unwrap().as_deref(), Some("done"));
    }
}
