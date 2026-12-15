//! Pointer lane contract: a fast model that does the mouse work for one
//! instruction (`point "Click the Search button"`). The planner loop hands
//! the instruction to a `Pointer`, which watches the frames and returns
//! ordinary command lines through `PointDispatch`; each line goes through
//! the safety gate like any other. `dexter` is the dexter-server lane,
//! `setup` builds it from config.

pub mod dexter;
pub mod gestures;
pub mod setup;
pub mod wire;

use std::sync::Arc;

use futures_util::future::BoxFuture;

use crate::capture::ring::FrameSource;

pub use dexter::{DexterPointer, check_url, cleartext_remote, pointer_error};
pub use setup::{get_pointer, guard_for, pointer_url};

#[derive(Debug, Clone, Default, PartialEq)]
pub struct PointResult {
    /// done | pressed (dry-run) | impossible | timeout | stopped | error
    pub status: String,
    pub detail: String,
    pub steps: i64,
    /// request sent -> step received
    pub step_ms: Vec<f64>,
    /// as the server reports it
    pub inference_ms: Vec<f64>,
    pub lines: Vec<String>,
    /// connect + view + warmup + session
    pub setup_ms: f64,
    /// instruction -> first click-like line
    pub first_press_ms: Option<f64>,
    /// the view the dexter-server set (frame px)
    pub capture: Option<wire::Rect>,
}

impl PointResult {
    pub fn new(status: &str) -> Self {
        PointResult { status: status.into(), ..Default::default() }
    }

    pub fn summary(&self) -> String {
        let mut s = format!("pointer {}", self.status);
        if !self.detail.is_empty() {
            s += &format!(" ({})", self.detail);
        }
        let median_max = |v: &[f64]| {
            let mut o = v.to_vec();
            o.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            (o[o.len() / 2], o[o.len() - 1])
        };
        if !self.step_ms.is_empty() {
            let (med, max) = median_max(&self.step_ms);
            s += &format!(", {} steps, step median {med:.0} ms, max {max:.0} ms", self.steps);
        }
        if !self.inference_ms.is_empty() {
            s += &format!(", inference median {:.0} ms", median_max(&self.inference_ms).0);
        }
        s += &format!(", setup {:.0} ms", self.setup_ms);
        if let Some(f) = self.first_press_ms {
            s += &format!(", first press {f:.0} ms");
        }
        s
    }
}

/// Runs one line the pointer produced through the gate and the executor.
/// True when it ran (not denied, no error).
pub trait PointDispatch: Send {
    fn dispatch(&mut self, line: String) -> BoxFuture<'_, bool>;
}

pub trait Pointer: Send + Sync {
    fn name(&self) -> String;
    fn point<'a>(
        &'a self,
        instruction: &'a str,
        frames: Arc<dyn FrameSource>,
        dispatch: &'a mut dyn PointDispatch,
        should_stop: &'a (dyn Fn() -> bool + Send + Sync),
        stop_after_press: bool,
    ) -> BoxFuture<'a, PointResult>;
}
