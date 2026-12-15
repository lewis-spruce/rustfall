//! Posting input, the core's `Input` seam. Ported from `Executor.swift`
//! (background and drive paths, held-input tracking and release).
//!
//! - Background: the bound target only, and the user's pointer never moves.
//!   Accessibility first (a left click presses or focuses the element under
//!   the point, typed text is inserted into the focused field, Return and
//!   Escape confirm or cancel), else events posted to the target's pid.
//! - Drive: system input (moves the real pointer). In Private mode a press,
//!   release or scroll that would land on anything but a visible part of the
//!   target's windows is refused (`off_target_window`); the error never names
//!   the other app, the local note may.
//!
//! Held keys and buttons are tracked as they are posted and released when a
//! post fails, when the session stops, or on [`InputControl::release_all`].

use std::cell::RefCell;
use std::rc::Rc;

use freefall_client_core::backend::Input;
use freefall_client_core::plan::PlannedEvent;
use freefall_client_core::privacy::{ProcessProbe, TargetBinding};
use freefall_client_core::protocol::Mode;

use crate::ax::{AxNode, ax_click, ax_confirm, ax_insert};
use crate::events::{self, HeldState, Kind, OsEvent};
use crate::geometry::{click_stack, off_target, off_target_message};
use crate::own_windows;
use crate::poster::{CgPoster, PostTarget};
use crate::process::MacProbe;
use crate::sys;

/// The AX shortcut for one background command, if its events allow one.
#[derive(Debug, Clone, PartialEq)]
pub enum AxShortcut {
    /// A single left click at a point.
    Click((f64, f64)),
    /// Only typed text.
    Type(String),
    /// Return or Escape alone, no modifiers.
    Key(String),
}

/// Which background commands accessibility can do directly. Pure.
pub fn ax_shortcut(evs: &[OsEvent]) -> Option<AxShortcut> {
    match evs {
        [m, d, u] if m.kind == Kind::MouseMove
            && d.kind == Kind::MouseDown
            && u.kind == Kind::MouseUp
            && d.button == freefall_client_core::lines::Button::Left
            && d.click_state == 1
            && d.flags == 0 =>
        {
            d.point().map(AxShortcut::Click)
        }
        [d, u] if d.kind == Kind::KeyDown && u.kind == Kind::KeyUp && d.key == u.key && d.flags == 0 => {
            d.key.as_deref().filter(|k| *k == "return" || *k == "escape").map(|k| AxShortcut::Key(k.into()))
        }
        _ if !evs.is_empty() && evs.iter().all(|e| e.kind == Kind::Unicode && e.flags == 0) => {
            Some(AxShortcut::Type(evs.iter().filter_map(|e| e.text.as_deref()).collect()))
        }
        _ => None,
    }
}

/// Shared state between the input backend and the session thread.
#[derive(Clone)]
pub struct InputControl {
    held: Rc<RefCell<HeldState>>,
    poster: Rc<RefCell<CgPoster>>,
    last_target: Rc<RefCell<Option<PostTarget>>>,
    /// Local notes for the user (may name another app); never sent to the brain.
    pub notes: Rc<RefCell<Vec<String>>>,
}

impl InputControl {
    /// What is held now, as `computer.input.nack.released` names it.
    pub fn held(&self) -> Vec<String> {
        self.held.borrow().names()
    }

    /// Let go of every held key and button (stop, NACK, crash). Returns the names released.
    pub fn release_all(&self) -> Vec<String> {
        let names = self.held.borrow().names();
        if names.is_empty() {
            return names;
        }
        let evs = events::release_all(&mut self.held.borrow_mut());
        if let Some(t) = *self.last_target.borrow() {
            let mut p = self.poster.borrow_mut();
            for e in &evs {
                let _ = p.post(e, t);
            }
        }
        names
    }
}

pub struct MacInput {
    pub mode: Mode,
    /// Private mode: refuse drive-mode clicks off the target's windows.
    pub restrict_clicks: bool,
    /// The target's name for the `off_target_window` error.
    pub target_name: String,
    /// Background tries accessibility before events.
    pub prefer_ax: bool,
    ctl: InputControl,
    probe: MacProbe,
}

impl MacInput {
    pub fn new(mode: Mode, restrict_clicks: bool, target_name: &str) -> Self {
        MacInput {
            mode,
            restrict_clicks,
            target_name: target_name.into(),
            prefer_ax: true,
            ctl: InputControl {
                held: Rc::new(RefCell::new(HeldState::default())),
                poster: Rc::new(RefCell::new(CgPoster::new())),
                last_target: Rc::new(RefCell::new(None)),
                notes: Rc::new(RefCell::new(Vec::new())),
            },
            probe: MacProbe,
        }
    }

    pub fn control(&self) -> InputControl {
        self.ctl.clone()
    }

    fn post_all(&self, evs: &[OsEvent], to: PostTarget) -> Result<(), String> {
        if *self.ctl.last_target.borrow() != Some(to) && !self.ctl.held.borrow().is_empty() {
            // Held input belongs to another target: let it go first.
            self.ctl.release_all();
            return Err("target_changed".into());
        }
        *self.ctl.last_target.borrow_mut() = Some(to);
        let mut poster = self.ctl.poster.borrow_mut();
        for e in evs {
            if let Err(err) = poster.post(e, to) {
                drop(poster);
                self.ctl.release_all();
                return Err(err);
            }
            self.ctl.held.borrow_mut().record(e);
        }
        Ok(())
    }

    fn background(&self, evs: &[OsEvent], t: TargetBinding) -> Result<&'static str, String> {
        let pid = t.pid as i32;
        if self.prefer_ax {
            let app = AxNode::application(pid);
            let via = match ax_shortcut(evs) {
                Some(AxShortcut::Click((x, y))) => app.element_or_deepest(x, y).and_then(|hit| ax_click(&hit)),
                Some(AxShortcut::Type(text)) => app.focused().filter(|f| f.pid() == pid).and_then(|f| ax_insert(&f, &text)),
                Some(AxShortcut::Key(k)) => ax_confirm(&app, &k),
                None => None,
            };
            if let Some(via) = via {
                return Ok(via);
            }
        }
        self.post_all(evs, PostTarget::Process(pid))?;
        Ok(if evs.is_empty() { "noop" } else { "pid-events" })
    }

    fn drive(&self, evs: &[OsEvent], target: Option<TargetBinding>) -> Result<&'static str, String> {
        let presses = evs.iter().any(|e| matches!(e.kind, Kind::MouseDown | Kind::Scroll) || e.kind == Kind::MouseUp && e.point().is_some());
        if let (true, true, Some(t)) = (self.restrict_clicks, presses, target) {
            if self.probe.start_time(t.pid) != Some(t.start_time) {
                return Err("no_target_app".into());
            }
            let own = own_windows::snapshot();
            let ct: Vec<i64> = own.click_through.iter().copied().collect();
            let stack = click_stack(&sys::window_rows(true), t.pid as i32, std::process::id() as i32, &ct, &own.taking_clicks);
            if let Some((_, blocker)) = off_target(evs, &stack, sys::pointer()) {
                let (error, note) = off_target_message(&self.target_name, blocker.as_ref());
                if let Some(n) = note {
                    self.ctl.notes.borrow_mut().push(n);
                }
                return Err(error);
            }
        }
        self.post_all(evs, PostTarget::System)?;
        Ok(if evs.is_empty() { "noop" } else { "hid-events" })
    }
}

impl Input for MacInput {
    fn name(&self) -> &'static str {
        match self.mode {
            Mode::Background => "ax+pid",
            Mode::Drive => "cgevent",
            Mode::DryRun => "none",
        }
    }

    fn post(&mut self, planned: &[PlannedEvent], mode: Mode, target: Option<TargetBinding>) -> Result<&'static str, String> {
        let evs = events::to_os(planned, &self.ctl.held.borrow())?;
        match mode {
            Mode::DryRun => Err("dry-run never posts".into()),
            Mode::Background => {
                let t = target.ok_or("no_target_app")?;
                if self.probe.start_time(t.pid) != Some(t.start_time) {
                    return Err("no_target_app".into());
                }
                self.background(&evs, t)
            }
            Mode::Drive => self.drive(&evs, target),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use freefall_client_core::lines::parse;
    use freefall_client_core::plan::{Mapping, plan};

    fn os(line: &str) -> Vec<OsEvent> {
        let m = Mapping { region: [0.0, 0.0, 100.0, 100.0], frame: [100, 100] };
        events::to_os(&plan(&parse(line).unwrap(), &m).unwrap(), &HeldState::default()).unwrap()
    }

    #[test]
    fn accessibility_takes_single_clicks_typing_and_return() {
        assert_eq!(ax_shortcut(&os("click 10 20")), Some(AxShortcut::Click((10.5, 20.5))));
        assert_eq!(ax_shortcut(&os("click 10 20 right")), None);
        assert_eq!(ax_shortcut(&os("double 10 20")), None);
        assert_eq!(ax_shortcut(&os(&format!("type \"{}\"", "a".repeat(30)))), Some(AxShortcut::Type("a".repeat(30))));
        assert_eq!(ax_shortcut(&os("press return")), Some(AxShortcut::Key("return".into())));
        assert_eq!(ax_shortcut(&os("press esc")), Some(AxShortcut::Key("escape".into())));
        assert_eq!(ax_shortcut(&os("press cmd+return")), None);
        assert_eq!(ax_shortcut(&os("press tab")), None);
        assert_eq!(ax_shortcut(&os("drag 1 1 5 5")), None);
        assert_eq!(ax_shortcut(&[]), None);
    }

    /// No event is posted for a dry run or a target that is gone; the input
    /// backend names itself by mode.
    #[test]
    fn refuses_before_posting_anything() {
        let mut bg = MacInput::new(Mode::Background, false, "FixtureApp");
        assert_eq!(bg.name(), "ax+pid");
        let ev = [PlannedEvent::MouseMove { x: 1.0, y: 1.0 }];
        assert!(bg.post(&ev, Mode::DryRun, None).is_err());
        assert_eq!(bg.post(&ev, Mode::Background, None).unwrap_err(), "no_target_app");
        let gone = TargetBinding { pid: u32::MAX / 2, start_time: 1 };
        assert_eq!(bg.post(&ev, Mode::Background, Some(gone)).unwrap_err(), "no_target_app");
        let mut drive = MacInput::new(Mode::Drive, true, "FixtureApp");
        assert_eq!(drive.name(), "cgevent");
        let click = [PlannedEvent::MouseMove { x: 1.0, y: 1.0 }, PlannedEvent::MouseDown { button: freefall_client_core::lines::Button::Left }];
        assert_eq!(drive.post(&click, Mode::Drive, Some(gone)).unwrap_err(), "no_target_app");
        assert!(bg.control().held().is_empty() && bg.control().release_all().is_empty());
    }
}
