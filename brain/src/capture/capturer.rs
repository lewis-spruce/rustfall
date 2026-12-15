//! Continuous change-gated capture loop on a background thread.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::json;

use super::backends::CaptureBackend;
use super::gate::{ChangeGate, encode_jpeg};
use super::ring::{FrameRing, FrameSource};
use crate::clock::SessionClock;
use crate::error::Result;
use crate::pyfmt::py_round;
use crate::types::{DisplayGeometry, Frame};

#[derive(Debug, Clone, Default, PartialEq)]
pub struct CaptureStats {
    pub grabs: u64,
    pub kept: u64,
    pub errors: u64,
    pub grab_ms: f64,
    pub encode_ms: f64,
}

struct Shared {
    backend: Box<dyn CaptureBackend>,
    gate: ChangeGate,
}

/// Grabs the chosen display at up to `fps`, keeps changed (or heartbeat)
/// frames, encodes them to JPEG and pushes them into a FrameRing.
pub struct Capturer {
    pub display: DisplayGeometry,
    pub clock: SessionClock,
    pub ring: Arc<FrameRing>,
    pub fps: f64,
    pub max_edge: u32,
    pub jpeg_quality: u8,
    pub backend_name: String,
    shared: Arc<Mutex<Shared>>,
    stats: Arc<Mutex<CaptureStats>>,
    last_error: Arc<Mutex<Option<String>>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Capturer {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        backend: Box<dyn CaptureBackend>,
        display: DisplayGeometry,
        clock: SessionClock,
        ring: Arc<FrameRing>,
        fps: f64,
        max_edge: u32,
        jpeg_quality: u8,
        gate: ChangeGate,
    ) -> Self {
        let backend_name = backend.name().to_string();
        Capturer {
            display,
            clock,
            ring,
            fps,
            max_edge,
            jpeg_quality,
            backend_name,
            shared: Arc::new(Mutex::new(Shared { backend, gate })),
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

    pub fn capture_once(&self) -> Result<Option<Frame>> {
        capture_once(&self.shared, &self.stats, &self.ring, &self.clock, &self.display, self.max_edge, self.jpeg_quality)
    }

    pub fn start(&mut self) {
        if self.thread.is_some() {
            return;
        }
        let (shared, stats, ring, clock, display) =
            (self.shared.clone(), self.stats.clone(), self.ring.clone(), self.clock, self.display);
        let (stop, last_error) = (self.stop.clone(), self.last_error.clone());
        let (max_edge, quality) = (self.max_edge, self.jpeg_quality);
        let period = Duration::from_secs_f64(1.0 / self.fps.max(0.1));
        self.thread = Some(
            std::thread::Builder::new()
                .name("freefall-capture".into())
                .spawn(move || {
                    while !stop.load(Ordering::SeqCst) {
                        let start = Instant::now();
                        if let Err(e) = capture_once(&shared, &stats, &ring, &clock, &display, max_edge, quality) {
                            // keep capturing; surface the last error
                            stats.lock().unwrap().errors += 1;
                            *last_error.lock().unwrap() = Some(e.message);
                        }
                        let wait = period.saturating_sub(start.elapsed());
                        let until = Instant::now() + wait;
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

impl Drop for Capturer {
    fn drop(&mut self) {
        self.stop();
    }
}

fn capture_once(
    shared: &Mutex<Shared>,
    stats: &Mutex<CaptureStats>,
    ring: &FrameRing,
    clock: &SessionClock,
    display: &DisplayGeometry,
    max_edge: u32,
    quality: u8,
) -> Result<Option<Frame>> {
    let mut sh = shared.lock().unwrap();
    let t = clock.now();
    let t0 = Instant::now();
    let img = sh.backend.grab(display, max_edge)?;
    let t1 = Instant::now();
    let grab_ms = py_round((t1 - t0).as_secs_f64() * 1000.0, 1);
    {
        let mut s = stats.lock().unwrap();
        s.grabs += 1;
        s.grab_ms = grab_ms;
    }
    let (keep, changed, score) = sh.gate.check(&img, t);
    if !keep {
        // The screen still matches the newest kept frame: record that so the
        // observation clock measures real staleness, not gate hold time.
        ring.set_verified_t(t);
        return Ok(None);
    }
    let jpeg = encode_jpeg(&img, quality)?;
    let encode_ms = py_round(t1.elapsed().as_secs_f64() * 1000.0, 1);
    {
        let mut s = stats.lock().unwrap();
        s.encode_ms = encode_ms;
        s.kept += 1;
    }
    let mut frame = Frame::new(jpeg, img.width(), img.height(), t).with_display(*display);
    frame.changed = changed;
    frame.diff = py_round(score, 2);
    frame.meta.insert("grab_ms".into(), json!(grab_ms));
    frame.meta.insert("encode_ms".into(), json!(encode_ms));
    frame.meta.insert("backend".into(), json!(sh.backend.name()));
    let frame = ring.push(frame);
    let _ = ring.newest();
    Ok(Some(frame))
}
