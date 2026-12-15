//! Client-side safety: Esc twice stops everything, user input interrupts the
//! agent, the session mode gates every command. Mirrors `KillSwitch` and
//! `InputArbiter` in the Swift client.
//!
//! The decision is made where the user's input arrives, not on the session
//! thread: [`Safety`] is shared (`Send + Sync`), an input monitor on any
//! thread feeds it, and the command running now sees the [`Cancel`] token
//! flip before its next event or inside its sleep. The session thread then
//! releases held input and sends the NACK.

use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::protocol::{Mode, NackScope};

/// Tag put on every input event the agent posts, so the monitor can tell agent
/// input from the user's. Same value as the Python core and the Swift client.
pub const EVENT_TAG: i64 = 0x05C7_D1FE;

#[derive(Debug, Clone)]
pub struct KillSwitch {
    window_s: f64,
    last_escape: Option<f64>,
    reason: Option<String>,
}

impl Default for KillSwitch {
    fn default() -> Self {
        Self::new()
    }
}

impl KillSwitch {
    pub fn new() -> Self {
        KillSwitch {
            window_s: 1.0,
            last_escape: None,
            reason: None,
        }
    }
    pub fn stopped(&self) -> bool {
        self.reason.is_some()
    }
    pub fn reason(&self) -> Option<&str> {
        self.reason.as_deref()
    }
    /// Returns true when this Esc is the second within the window.
    pub fn on_escape(&mut self, t: f64) -> bool {
        if let Some(last) = self.last_escape
            && t - last >= 0.0
            && t - last <= self.window_s
        {
            self.trigger("Esc pressed twice");
            self.last_escape = None;
            return true;
        }
        self.last_escape = Some(t);
        false
    }
    pub fn trigger(&mut self, why: &str) {
        if self.reason.is_none() {
            self.reason = Some(why.to_string());
        }
    }
    pub fn reset(&mut self) {
        self.reason = None;
        self.last_escape = None;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UserEventKind {
    KeyDown { escape: bool },
    KeyUp,
    MouseDown,
    MouseUp,
    MouseMove,
    Scroll,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct UserEvent {
    pub kind: UserEventKind,
    /// The tag the OS reports for the event (`EVENT_TAG` for agent input).
    pub tag: i64,
    pub t: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Ignore,
    /// The user took over: NACK pending commands, release held input.
    Interrupt,
    /// Esc twice: stop everything, end Live, release everything.
    KillAll,
}

#[derive(Debug, Clone, Default)]
pub struct InputArbiter {
    pub kill: KillSwitch,
    moves: Vec<f64>,
}

impl InputArbiter {
    pub fn new() -> Self {
        InputArbiter {
            kill: KillSwitch::new(),
            moves: Vec::new(),
        }
    }
    pub fn observe(&mut self, e: UserEvent, agent_busy: bool) -> Decision {
        if e.tag == EVENT_TAG {
            return Decision::Ignore;
        }
        if let UserEventKind::KeyDown { escape: true } = e.kind {
            if self.kill.on_escape(e.t) {
                return Decision::KillAll;
            }
            return if agent_busy {
                Decision::Interrupt
            } else {
                Decision::Ignore
            };
        }
        if !agent_busy {
            return Decision::Ignore;
        }
        match e.kind {
            UserEventKind::KeyDown { .. } | UserEventKind::MouseDown | UserEventKind::Scroll => {
                Decision::Interrupt
            }
            UserEventKind::MouseMove => {
                self.moves.retain(|t| e.t - t <= 0.25);
                self.moves.push(e.t);
                if self.moves.len() >= 3 {
                    Decision::Interrupt
                } else {
                    Decision::Ignore
                }
            }
            UserEventKind::KeyUp | UserEventKind::MouseUp => Decision::Ignore,
        }
    }
}

/// The error a command cut short by the user ends with. Never sent: a cut
/// command is listed in the NACK instead of getting a result.
pub const INTERRUPTED: &str = "interrupted";

/// Guide mode's refusal, for every line that is not guide-safe (Swift `Executor.guideRefusal`).
pub const GUIDE_REFUSAL: &str = "guide_mode: Guide never acts; point, circle or say instead";

#[derive(Debug, Default)]
struct State {
    arbiter: InputArbiter,
    /// Commands in flight, or input held.
    busy: bool,
    /// User input interrupts a busy agent (Esc twice always stops).
    interrupts: bool,
    /// The batch running now; a pause cancels batches up to `paused_through`.
    epoch: u64,
    paused_through: u64,
    stopped: bool,
    /// The NACK the session thread still owes (escape wins over user-input).
    pending: Option<NackScope>,
    /// A single Esc since the session thread last looked (stop speech, clear ink).
    escape: bool,
}

#[derive(Debug, Default)]
struct Shared {
    state: Mutex<State>,
    changed: Condvar,
}

/// The shared safety state of one session. Clone it into the input monitor's
/// thread; [`Safety::observe`] and [`Safety::stop`] take effect at once, even
/// while a command is running on the session thread.
#[derive(Debug, Clone, Default)]
pub struct Safety(Arc<Shared>);

impl Safety {
    /// `interrupts`: whether user input stops a busy agent.
    pub fn new(interrupts: bool) -> Self {
        let s = Safety::default();
        s.lock().interrupts = interrupts;
        s
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn set_interrupts(&self, on: bool) {
        self.lock().interrupts = on;
    }

    /// Feed one user input event (from any thread).
    pub fn observe(&self, e: UserEvent) -> Decision {
        let mut s = self.lock();
        if e.tag != EVENT_TAG && e.kind == (UserEventKind::KeyDown { escape: true }) {
            s.escape = true;
        }
        let busy = s.busy && s.interrupts;
        let d = s.arbiter.observe(e, busy);
        match d {
            Decision::Ignore => return d,
            Decision::Interrupt => {
                s.paused_through = s.epoch;
                if s.pending.is_none() {
                    s.pending = Some(NackScope::UserInput);
                }
            }
            Decision::KillAll => {
                s.stopped = true;
                s.pending = Some(NackScope::Escape);
            }
        }
        drop(s);
        self.0.changed.notify_all();
        d
    }

    /// The user pressed Stop: like Esc twice.
    pub fn stop(&self) {
        let mut s = self.lock();
        s.arbiter.kill.trigger("stopped by the user");
        s.stopped = true;
        s.pending = Some(NackScope::Escape);
        drop(s);
        self.0.changed.notify_all();
    }

    pub fn stopped(&self) -> bool {
        self.lock().stopped
    }

    pub fn busy(&self) -> bool {
        self.lock().busy
    }

    pub fn set_busy(&self, busy: bool) {
        self.lock().busy = busy;
    }

    /// The NACK owed, if any. Taking it clears it.
    pub fn take_pending(&self) -> Option<NackScope> {
        self.lock().pending.take()
    }

    /// Whether the user pressed Esc since the last call.
    pub fn take_escape(&self) -> bool {
        std::mem::take(&mut self.lock().escape)
    }

    /// Start a batch: its token is cancelled by a pause during it or by a stop.
    pub fn begin(&self) -> Cancel {
        let mut s = self.lock();
        s.epoch += 1;
        Cancel {
            safety: self.clone(),
            epoch: s.epoch,
        }
    }
}

/// Whether the command running now must stop. Input backends check it before
/// every event and sleep through [`Cancel::sleep`].
#[derive(Debug, Clone)]
pub struct Cancel {
    safety: Safety,
    epoch: u64,
}

impl Cancel {
    /// A token nothing cancels (local tools that run lines without a session).
    pub fn never() -> Cancel {
        Safety::default().begin()
    }

    pub fn is_cancelled(&self) -> bool {
        let s = self.safety.lock();
        s.stopped || s.paused_through >= self.epoch
    }

    /// Err([`INTERRUPTED`]) once cancelled.
    pub fn check(&self) -> Result<(), String> {
        if self.is_cancelled() {
            Err(INTERRUPTED.into())
        } else {
            Ok(())
        }
    }

    /// Sleep `d`, waking at once when cancelled (then Err).
    pub fn sleep(&self, d: Duration) -> Result<(), String> {
        let deadline = Instant::now() + d;
        let mut s = self.safety.lock();
        loop {
            if s.stopped || s.paused_through >= self.epoch {
                return Err(INTERRUPTED.into());
            }
            let now = Instant::now();
            if now >= deadline {
                return Ok(());
            }
            s = self
                .safety
                .0
                .changed
                .wait_timeout(s, deadline - now)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }
}

/// May a command with `cmd_mode` run in a session in `session_mode`?
/// Err is the `bad_command` reason sent back.
pub fn check_mode(
    session_mode: Mode,
    cmd_mode: Option<Mode>,
    drive_consent: bool,
    bound: bool,
) -> Result<(), String> {
    if let Some(m) = cmd_mode
        && m != session_mode
    {
        return Err(format!(
            "bad_command: mode {} in a {} session",
            m.as_str(),
            session_mode.as_str()
        ));
    }
    match session_mode {
        Mode::DryRun | Mode::Guide => Ok(()),
        Mode::Background if !bound => Err("no_target_app".into()),
        Mode::Background => Ok(()),
        Mode::Drive if !drive_consent => Err("bad_command: drive needs consent".into()),
        Mode::Drive => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(escape: bool, t: f64) -> UserEvent {
        UserEvent {
            kind: UserEventKind::KeyDown { escape },
            tag: 0,
            t,
        }
    }

    #[test]
    fn escape_twice_within_a_second_kills() {
        let mut a = InputArbiter::new();
        assert_eq!(a.observe(key(true, 0.0), false), Decision::Ignore);
        assert_eq!(a.observe(key(true, 1.5), false), Decision::Ignore); // too slow: starts again
        assert_eq!(a.observe(key(true, 2.2), true), Decision::KillAll);
        assert!(a.kill.stopped());
    }

    #[test]
    fn agent_input_is_ignored_and_user_input_interrupts() {
        let mut a = InputArbiter::new();
        let ours = UserEvent {
            kind: UserEventKind::MouseDown,
            tag: EVENT_TAG,
            t: 0.0,
        };
        assert_eq!(a.observe(ours, true), Decision::Ignore);
        assert_eq!(
            a.observe(
                UserEvent {
                    kind: UserEventKind::MouseDown,
                    tag: 0,
                    t: 0.1
                },
                true
            ),
            Decision::Interrupt
        );
        assert_eq!(a.observe(key(false, 0.2), false), Decision::Ignore);
        let mv = |t| UserEvent {
            kind: UserEventKind::MouseMove,
            tag: 0,
            t,
        };
        assert_eq!(a.observe(mv(1.0), true), Decision::Ignore);
        assert_eq!(a.observe(mv(1.1), true), Decision::Ignore);
        assert_eq!(a.observe(mv(1.2), true), Decision::Interrupt);
    }

    #[test]
    fn modes_gate_commands() {
        assert!(check_mode(Mode::DryRun, Some(Mode::DryRun), false, false).is_ok());
        assert!(check_mode(Mode::DryRun, Some(Mode::Drive), true, true).is_err());
        assert_eq!(
            check_mode(Mode::Background, None, false, false),
            Err("no_target_app".into())
        );
        assert!(check_mode(Mode::Drive, None, false, true).is_err());
        assert!(check_mode(Mode::Drive, None, true, false).is_ok());
        assert!(check_mode(Mode::Guide, Some(Mode::Guide), false, false).is_ok());
    }

    #[test]
    fn a_pause_cancels_the_running_batch_only_and_a_stop_latches() {
        let s = Safety::new(true);
        let first = s.begin();
        assert_eq!(
            s.observe(UserEvent {
                kind: UserEventKind::MouseDown,
                tag: 0,
                t: 0.0
            }),
            Decision::Ignore,
            "idle"
        );
        s.set_busy(true);
        assert_eq!(
            s.observe(UserEvent {
                kind: UserEventKind::MouseDown,
                tag: 0,
                t: 0.1
            }),
            Decision::Interrupt
        );
        assert!(first.is_cancelled());
        assert_eq!(s.take_pending(), Some(NackScope::UserInput));
        let next = s.begin();
        assert!(
            !next.is_cancelled(),
            "a late pause never cancels the next batch"
        );
        // A sleeping command wakes as soon as another thread stops the session.
        let t = std::thread::spawn({
            let s = s.clone();
            move || {
                std::thread::sleep(Duration::from_millis(30));
                s.stop();
            }
        });
        let started = Instant::now();
        assert_eq!(next.sleep(Duration::from_secs(5)), Err(INTERRUPTED.into()));
        assert!(started.elapsed() < Duration::from_secs(2));
        t.join().unwrap();
        assert!(s.stopped() && s.begin().is_cancelled());
        assert_eq!(s.take_pending(), Some(NackScope::Escape));
        // Background: user input never pauses; Esc twice still stops.
        let bg = Safety::new(false);
        bg.set_busy(true);
        let esc = |t| UserEvent {
            kind: UserEventKind::KeyDown { escape: true },
            tag: 0,
            t,
        };
        assert_eq!(
            bg.observe(UserEvent {
                kind: UserEventKind::MouseDown,
                tag: 0,
                t: 0.0
            }),
            Decision::Ignore
        );
        assert_eq!(bg.observe(esc(1.0)), Decision::Ignore);
        assert!(bg.take_escape());
        assert_eq!(bg.observe(esc(1.2)), Decision::KillAll);
        assert!(Cancel::never().sleep(Duration::from_millis(1)).is_ok());
    }
}
