//! Thread-safe ring buffer of timestamped frames with async waiting.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use futures_util::future::BoxFuture;

use crate::types::Frame;

/// Where the planner loop gets frames from.
pub trait FrameSource: Send + Sync {
    fn latest(&self, n: usize) -> Vec<Frame>;
    fn newest(&self) -> Option<Frame>;
    fn wait_first(&self, timeout: f64) -> BoxFuture<'_, Option<Frame>>;
    fn wait_change_after(&self, t: f64, timeout: f64) -> BoxFuture<'_, Option<Frame>>;
}

struct Inner {
    frames: VecDeque<Frame>,
    seq: u64,
    last_changed_t: Option<f64>,
}

pub struct FrameRing {
    size: usize,
    inner: Mutex<Inner>,
}

impl Default for FrameRing {
    fn default() -> Self {
        Self::new(8)
    }
}

impl FrameRing {
    pub fn new(size: usize) -> Self {
        FrameRing { size: size.max(1), inner: Mutex::new(Inner { frames: VecDeque::new(), seq: 0, last_changed_t: None }) }
    }

    pub fn push(&self, mut frame: Frame) -> Frame {
        self.push_seq(&mut frame, None);
        frame
    }

    /// Push with an explicit sequence number (client frames carry their own).
    pub fn push_seq(&self, frame: &mut Frame, seq: Option<u64>) {
        let mut g = self.inner.lock().unwrap();
        g.seq = seq.unwrap_or(g.seq + 1);
        frame.seq = g.seq;
        if frame.changed {
            g.last_changed_t = Some(frame.t);
        }
        if g.frames.len() == self.size {
            g.frames.pop_front();
        }
        g.frames.push_back(frame.clone());
    }

    /// Merge client-sent metadata into the kept frame with this sequence
    /// number (`media.frame.meta`). False when no such frame is kept.
    pub fn update_meta(&self, seq: u64, meta: serde_json::Map<String, serde_json::Value>) -> bool {
        let mut g = self.inner.lock().unwrap();
        match g.frames.iter_mut().find(|f| f.seq == seq) {
            Some(f) => {
                f.meta.extend(meta);
                true
            }
            None => false,
        }
    }

    pub fn seq(&self) -> u64 {
        self.inner.lock().unwrap().seq
    }

    pub fn last_changed_t(&self) -> Option<f64> {
        self.inner.lock().unwrap().last_changed_t
    }

    /// The screen still matches the newest kept frame: record when that was
    /// last verified, so the observation clock measures real staleness.
    pub fn set_verified_t(&self, t: f64) {
        let mut g = self.inner.lock().unwrap();
        if let Some(f) = g.frames.back_mut() {
            f.meta.insert("verified_t".into(), serde_json::json!(t));
        }
    }

    /// First kept frame marked changed with capture time > t.
    pub fn changed_after(&self, t: f64) -> Option<Frame> {
        self.inner.lock().unwrap().frames.iter().find(|f| f.changed && f.t > t).cloned()
    }

    pub async fn wait_for(&self, pred: impl Fn(&Frame) -> bool, timeout: f64) -> Option<Frame> {
        let poll = Duration::from_millis(15);
        let deadline = Instant::now() + Duration::from_secs_f64(timeout.max(0.0));
        loop {
            if let Some(f) = self.inner.lock().unwrap().frames.iter().find(|f| pred(f)).cloned() {
                return Some(f);
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            tokio::time::sleep(poll.min(deadline - now)).await;
        }
    }
}

impl FrameSource for FrameRing {
    fn latest(&self, n: usize) -> Vec<Frame> {
        let g = self.inner.lock().unwrap();
        let skip = g.frames.len().saturating_sub(n);
        if n == 0 { vec![] } else { g.frames.iter().skip(skip).cloned().collect() }
    }
    fn newest(&self) -> Option<Frame> {
        self.inner.lock().unwrap().frames.back().cloned()
    }
    fn wait_first(&self, timeout: f64) -> BoxFuture<'_, Option<Frame>> {
        Box::pin(self.wait_for(|_| true, timeout))
    }
    fn wait_change_after(&self, t: f64, timeout: f64) -> BoxFuture<'_, Option<Frame>> {
        Box::pin(self.wait_for(move |f| f.changed && f.t > t, timeout))
    }
}
