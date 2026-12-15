//! Listen-only OS input monitor: real user input interrupts the agent, Esc x2
//! kills. macOS uses a CGEvent tap (listen-only), which neither modifies nor
//! blocks events. Our own injected events carry OUR_TAG and are ignored. The
//! tap needs Input Monitoring; without it the tap cannot be created and the
//! caller is warned instead.

use std::sync::{Arc, Mutex};
use std::time::Instant;

use crate::safety::killswitch::KillSwitch;

pub const ESC_KEYCODE: i64 = if cfg!(windows) { 0x1B } else { 53 };

pub type InputCallback = Arc<dyn Fn(&str) + Send + Sync>;
pub type KillCallback = Arc<dyn Fn() + Send + Sync>;

pub struct MonitorState {
    pub last_user_input: Option<f64>,
    pub user_events: u64,
}

/// The pure part of the monitor (tests feed synthetic events).
pub struct UserInputMonitor {
    pub killswitch: Arc<KillSwitch>,
    pub on_user_input: Option<InputCallback>,
    pub on_kill: Option<KillCallback>,
    pub state: Mutex<MonitorState>,
    pub error: Mutex<Option<String>>,
    pub t0: Instant,
    #[cfg(target_os = "macos")]
    run_loop: Mutex<Option<usize>>,
}

impl UserInputMonitor {
    pub fn new(killswitch: Arc<KillSwitch>, on_user_input: Option<InputCallback>, on_kill: Option<KillCallback>) -> Arc<Self> {
        Arc::new(UserInputMonitor {
            killswitch,
            on_user_input,
            on_kill,
            state: Mutex::new(MonitorState { last_user_input: None, user_events: 0 }),
            error: Mutex::new(None),
            t0: Instant::now(),
            #[cfg(target_os = "macos")]
            run_loop: Mutex::new(None),
        })
    }

    fn now(&self) -> f64 {
        self.t0.elapsed().as_secs_f64()
    }

    /// Feed one event (`now` in seconds; None = the monitor's clock).
    pub fn handle(&self, kind: &str, keycode: Option<i64>, tagged: bool, now: Option<f64>) {
        if tagged {
            return;
        }
        let now = now.unwrap_or_else(|| self.now());
        if kind == "key_down" && keycode == Some(ESC_KEYCODE) && self.killswitch.on_escape(now) {
            if let Some(k) = &self.on_kill {
                k();
                return;
            }
        }
        {
            let mut s = self.state.lock().unwrap();
            s.last_user_input = Some(now);
            s.user_events += 1;
        }
        if let Some(cb) = &self.on_user_input {
            cb(kind);
        }
    }

    pub fn idle_for(&self) -> f64 {
        match self.state.lock().unwrap().last_user_input {
            None => f64::INFINITY,
            Some(t) => self.now() - t,
        }
    }

    pub fn error(&self) -> Option<String> {
        self.error.lock().unwrap().clone()
    }

    /// Start the OS tap on its own thread; waits up to 2 s for it to come up.
    pub fn start(self: &Arc<Self>) {
        #[cfg(target_os = "macos")]
        crate::act::macos::tap::start(self.clone());
        #[cfg(windows)]
        {
            let e = crate::act::windows::run_hook().err().map(|e| format!("Windows input monitor failed: {}", e.message));
            *self.error.lock().unwrap() = e;
        }
        #[cfg(not(any(target_os = "macos", windows)))]
        {
            *self.error.lock().unwrap() = Some("no input monitor on this platform".into());
        }
    }

    pub fn stop(&self) {
        #[cfg(target_os = "macos")]
        if let Some(rl) = self.run_loop.lock().unwrap().take() {
            crate::act::macos::tap::stop(rl);
        }
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn set_run_loop(&self, rl: usize) {
        *self.run_loop.lock().unwrap() = Some(rl);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_monitor_logic() {
        let ks = Arc::new(KillSwitch::default());
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let killed = Arc::new(Mutex::new(0));
        let (s2, k2) = (seen.clone(), killed.clone());
        let mon = UserInputMonitor::new(
            ks.clone(),
            Some(Arc::new(move |k: &str| s2.lock().unwrap().push(k.to_string()))),
            Some(Arc::new(move || *k2.lock().unwrap() += 1)),
        );
        mon.handle("mouse_move", None, true, Some(0.0)); // our own event: ignored
        assert!(seen.lock().unwrap().is_empty());
        mon.handle("mouse_down", None, false, Some(0.1));
        assert_eq!(*seen.lock().unwrap(), vec!["mouse_down".to_string()]);
        mon.handle("key_down", Some(ESC_KEYCODE), false, Some(1.0));
        assert!(!ks.stopped());
        mon.handle("key_down", Some(ESC_KEYCODE), false, Some(2.5)); // too slow
        assert!(!ks.stopped());
        mon.handle("key_down", Some(ESC_KEYCODE), false, Some(3.2));
        assert!(ks.stopped() && *killed.lock().unwrap() == 1);
    }
}
