//! Kill switch: Esc twice within 1 s stops everything. Pure logic + flag.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::sync::Notify;

#[derive(Debug)]
pub struct KillSwitch {
    pub window_s: f64,
    last_esc: Mutex<Option<f64>>,
    stopped: AtomicBool,
    reason: Mutex<Option<String>>,
    /// Wakes [`KillSwitch::sleep`] the moment the switch trips.
    tripped: Notify,
}

impl Default for KillSwitch {
    fn default() -> Self {
        Self::new(1.0)
    }
}

impl KillSwitch {
    pub fn new(window_s: f64) -> Self {
        KillSwitch {
            window_s,
            last_esc: Mutex::new(None),
            stopped: AtomicBool::new(false),
            reason: Mutex::new(None),
            tripped: Notify::new(),
        }
    }

    /// Feed an Esc key-down at time t (seconds). True if this triggers the stop.
    pub fn on_escape(&self, t: f64) -> bool {
        let mut last = self.last_esc.lock().unwrap();
        if let Some(prev) = *last {
            if 0.0 <= t - prev && t - prev <= self.window_s {
                *last = None;
                drop(last);
                self.trigger("Esc pressed twice");
                return true;
            }
        }
        *last = Some(t);
        false
    }

    pub fn trigger(&self, reason: &str) {
        if !self.stopped.load(Ordering::SeqCst) {
            *self.reason.lock().unwrap() = Some(reason.to_string());
            self.stopped.store(true, Ordering::SeqCst);
            self.tripped.notify_waiters();
        }
    }

    /// Sleep for `d`, waking early when the switch trips. False if it tripped
    /// (before or during the sleep), so held input is never kept waiting.
    pub async fn sleep(&self, d: Duration) -> bool {
        let tripped = self.tripped.notified();
        tokio::pin!(tripped);
        tripped.as_mut().enable(); // registered before the check: a trip in between still wakes us
        if self.stopped() {
            return false;
        }
        tokio::select! {
            _ = tokio::time::sleep(d) => !self.stopped(),
            _ = tripped => false,
        }
    }

    pub fn stopped(&self) -> bool {
        self.stopped.load(Ordering::SeqCst)
    }

    pub fn reason(&self) -> Option<String> {
        self.reason.lock().unwrap().clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn esc_twice_within_window_stops() {
        let ks = KillSwitch::default();
        assert!(!ks.on_escape(10.0));
        assert!(!ks.on_escape(11.5)); // too slow: becomes the new first press
        assert!(ks.on_escape(12.0));
        assert!(ks.stopped());
        assert_eq!(ks.reason().as_deref(), Some("Esc pressed twice"));
    }

    #[test]
    fn sleep_wakes_when_the_switch_trips() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let ks = std::sync::Arc::new(KillSwitch::default());
            let k2 = ks.clone();
            let start = std::time::Instant::now();
            let (slept, ()) = tokio::join!(ks.sleep(Duration::from_secs(10)), async move {
                tokio::time::sleep(Duration::from_millis(30)).await;
                k2.trigger("test");
            });
            assert!(!slept);
            assert!(start.elapsed() < Duration::from_secs(2));
            assert!(!ks.sleep(Duration::from_secs(10)).await, "already tripped: returns at once");
            assert!(KillSwitch::default().sleep(Duration::from_millis(1)).await);
        });
    }
}
