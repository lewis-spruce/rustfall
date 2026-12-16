//! Posting input, the core's `Input` seam. Ported from `Executor.swift`
//! (background and drive paths, held-input tracking and release).
//!
//! - Background: the bound target only, and the user's pointer never moves.
//!   With no target (not Private mode): the app under the events' point, else
//!   the last app posted to, else the frontmost app; never rustfall itself.
//!   Accessibility first (a left click presses or focuses the element under
//!   the point, typed text is inserted into the focused field, Return and
//!   Escape confirm or cancel), else events posted to the target's pid.
//! - Drive: system input (moves the real pointer). In Private mode a press,
//!   release or scroll that would land on anything but a visible part of the
//!   target's windows is refused (`off_target_window`); the error never names
//!   the other app, the local note may.
//!
//! Held keys and buttons are tracked as they are posted and released when a
//! post fails, when the user takes over or stops the session, or on
//! [`Input::release_all`]. Every event waits for the session's cancel token,
//! and sleeps (drag steps) wake when it flips: the user cuts a command short
//! between two events.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use rustfall_client_core::backend::Input;
use rustfall_client_core::plan::PlannedEvent;
use rustfall_client_core::privacy::{ProcessProbe, TargetBinding};
use rustfall_client_core::protocol::Mode;
use rustfall_client_core::safety::Cancel;

use crate::ax::{AxNode, ax_click, ax_confirm};
use crate::events::{self, HeldState, Kind, OsEvent};
use crate::geometry::{click_stack, off_target, off_target_message, pid_at};
use crate::own_windows;
use crate::poster::{CgPoster, PostTarget, Poster};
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
        [m, d, u]
            if m.kind == Kind::MouseMove
                && d.kind == Kind::MouseDown
                && u.kind == Kind::MouseUp
                && d.button == rustfall_client_core::lines::Button::Left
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

pub struct MacInput {
    pub mode: Mode,
    /// Private mode: refuse drive-mode clicks off the target's windows.
    pub restrict_clicks: bool,
    /// The target's name for the `off_target_window` error.
    pub target_name: String,
    /// Background tries accessibility before events.
    pub prefer_ax: bool,
    /// Local notes for the user (may name another app); never sent to the brain.
    pub notes: Rc<RefCell<Vec<String>>>,
    held: HeldState,
    last_target: Option<PostTarget>,
    poster: Box<dyn Poster>,
    probe: MacProbe,
    /// The app the opener just brought forward: keys with no target go there.
    pub front: sys::FrontHint,
}

impl MacInput {
    /// Posts real CGEvents.
    pub fn new(mode: Mode, restrict_clicks: bool, target_name: &str) -> Self {
        Self::with_poster(mode, restrict_clicks, target_name, Box::new(CgPoster::new()))
    }

    /// Posts through `poster` (a [`crate::poster::RecordingPoster`] in tests).
    pub fn with_poster(mode: Mode, restrict_clicks: bool, target_name: &str, poster: Box<dyn Poster>) -> Self {
        MacInput {
            mode,
            restrict_clicks,
            target_name: target_name.into(),
            prefer_ax: true,
            notes: Rc::new(RefCell::new(Vec::new())),
            held: HeldState::default(),
            last_target: None,
            poster,
            probe: MacProbe,
            front: Default::default(),
        }
    }

    fn post_all(&mut self, evs: &[OsEvent], to: PostTarget, cancel: &Cancel) -> Result<(), String> {
        if self.last_target != Some(to) && !self.held.is_empty() {
            // Held input belongs to another target: let it go first.
            self.release_all();
            return Err("target_changed".into());
        }
        self.last_target = Some(to);
        for e in evs {
            // Cut short: what is held stays recorded for the session's release_all.
            cancel.check()?;
            if e.kind == Kind::Sleep {
                cancel.sleep(Duration::from_millis(e.ms))?;
                continue;
            }
            if let Err(err) = self.poster.post(e, to) {
                self.release_all();
                return Err(err);
            }
            self.held.record(e);
        }
        Ok(())
    }

    /// Executor.swift `targetPID(at:)` with no target app.
    fn untargeted_pid(&self, evs: &[OsEvent]) -> Option<i32> {
        let own = std::process::id() as i32;
        if let Some(p) = evs.iter().find_map(OsEvent::point)
            && let Some(pid) = pid_at(&sys::window_rows(true), p, own)
        {
            return Some(pid);
        }
        // An app the opener just brought forward beats the last one typed to.
        if let Some((pid, at)) = self.front.get()
            && at.elapsed() < sys::HINT_TTL
            && pid != own
        {
            return Some(pid);
        }
        if let Some(PostTarget::Process(pid)) = self.last_target {
            return Some(pid);
        }
        sys::frontmost_app().map(|a| a.pid).filter(|pid| *pid != own)
    }

    fn background(&mut self, evs: &[OsEvent], pid: i32, cancel: &Cancel) -> Result<&'static str, String> {
        if self.prefer_ax {
            cancel.check()?;
            let app = AxNode::application(pid);
            let via = match ax_shortcut(evs) {
                Some(AxShortcut::Click((x, y))) => app.element_or_deepest(x, y).and_then(|hit| ax_click(&hit)),
                // Typed text is never set as a value: it goes in as key events,
                // a character at a time (see `typing`), as a person types it.
                Some(AxShortcut::Type(_)) => None,
                Some(AxShortcut::Key(k)) => ax_confirm(&app, &k),
                None => None,
            };
            if let Some(via) = via {
                return Ok(via);
            }
        }
        if evs.iter().any(|e| e.point().is_some()) && ignores_background_pointer(pid) {
            return self.borrow_pointer(evs, pid, cancel);
        }
        self.post_all(evs, PostTarget::Process(pid), cancel)?;
        Ok(if evs.is_empty() { "noop" } else { "pid-events" })
    }

    /// For an app that drops pointer events sent to its process: post them
    /// as real input, then put the user's pointer back where it was.
    /// Real input lands on whatever window is on top, so the target is
    /// brought to the front first, and nothing is posted if it is still not
    /// in front and under the point.
    fn borrow_pointer(&mut self, evs: &[OsEvent], pid: i32, cancel: &Cancel) -> Result<&'static str, String> {
        let own = std::process::id() as i32;
        let on_top = |p| pid_at(&sys::window_rows(true), p, own) == Some(pid);
        let p = evs.iter().find_map(OsEvent::point).expect("checked by the caller");
        // A click on a window of an app in the back only brings it forward
        // (the browser swallows that first click), so it must be in front.
        // The window list, not NSWorkspace: that one goes stale off the main run loop.
        let in_front = || sys::window_rows(true).iter().find(|w| w.layer == 0 && w.pid != own).is_some_and(|w| w.pid == pid);
        if !in_front() || !on_top(p) {
            // AXFrontmost works from a background process; activateWithOptions
            // is refused there since macOS 14.
            let app = AxNode::application(pid);
            if !app.set("AXFrontmost", objc2_core_foundation::CFBoolean::new(true)) {
                sys::activate(pid);
            }
            cancel.sleep(Duration::from_millis(250))?;
            if !in_front() || !on_top(p) {
                return Err("target_covered".into());
            }
        }
        let home = sys::pointer();
        let posted = self.post_all(evs, PostTarget::System, cancel);
        let back = OsEvent {
            kind: Kind::MouseMove,
            x: Some(home.0),
            y: Some(home.1),
            click_state: 0,
            key: None,
            flags: 0,
            text: None,
            dx: 0,
            dy: 0,
            ms: 0,
            ..evs[0].clone()
        };
        let _ = self.poster.post(&back, PostTarget::System);
        posted.map(|()| "hid-borrowed")
    }

    fn drive(&mut self, evs: &[OsEvent], target: Option<TargetBinding>, cancel: &Cancel) -> Result<&'static str, String> {
        let presses = evs
            .iter()
            .any(|e| matches!(e.kind, Kind::MouseDown | Kind::Scroll) || e.kind == Kind::MouseUp && e.point().is_some());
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
                    self.notes.borrow_mut().push(n);
                }
                return Err(error);
            }
        }
        self.post_all(evs, PostTarget::System, cancel)?;
        Ok(if evs.is_empty() { "noop" } else { "hid-events" })
    }
}

/// Gecko browsers (Firefox, Zen, LibreWolf, Floorp, Waterfox, Tor) ignore
/// mouse events posted to their process: tested on Zen, clicks did nothing
/// while keys worked, frontmost or not.
const BACKGROUND_POINTER_IGNORED: &[&str] =
    &["org.mozilla.", "app.zen-browser.", "io.gitlab.librewolf", "one.ablaze.floorp", "net.waterfox.", "org.torproject."];

fn ignores_background_pointer(pid: i32) -> bool {
    sys::running_apps()
        .into_iter()
        .find(|a| a.pid == pid)
        .and_then(|a| a.bundle_id)
        .is_some_and(|id| BACKGROUND_POINTER_IGNORED.iter().any(|p| id.starts_with(p)))
}

impl Input for MacInput {
    fn name(&self) -> &'static str {
        match self.mode {
            Mode::Background => "ax+pid",
            Mode::Drive => "cgevent",
            Mode::DryRun | Mode::Guide => "none",
        }
    }

    fn post(
        &mut self,
        planned: &[PlannedEvent],
        mode: Mode,
        target: Option<TargetBinding>,
        cancel: &Cancel,
    ) -> Result<&'static str, String> {
        let evs = events::to_os(planned, &self.held)?;
        match mode {
            Mode::DryRun | Mode::Guide => Err("dry-run and guide never post".into()),
            Mode::Background => {
                let pid = match target {
                    Some(t) if self.probe.start_time(t.pid) != Some(t.start_time) => return Err("no_target_app".into()),
                    Some(t) => t.pid as i32,
                    None => self.untargeted_pid(&evs).ok_or("no_target_app")?,
                };
                self.background(&evs, pid, cancel)
            }
            Mode::Drive => self.drive(&evs, target, cancel),
        }
    }

    fn held(&self) -> Vec<String> {
        self.held.names()
    }

    /// Let go of every held key and button, to where they were posted.
    fn release_all(&mut self) -> Vec<String> {
        let names = self.held.names();
        if names.is_empty() {
            return names;
        }
        let evs = events::release_all(&mut self.held);
        if let Some(t) = self.last_target {
            for e in &evs {
                let _ = self.poster.post(e, t);
            }
        }
        names
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustfall_client_core::lines::parse;
    use rustfall_client_core::plan::{Mapping, plan};

    use crate::poster::RecordingPoster;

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
        let rec = RecordingPoster::default();
        let mut bg = MacInput::with_poster(Mode::Background, false, "FixtureApp", Box::new(rec.clone()));
        assert_eq!(bg.name(), "ax+pid");
        let ev = [PlannedEvent::MouseMove { x: 1.0, y: 1.0 }];
        let never = Cancel::never();
        assert!(bg.post(&ev, Mode::DryRun, None, &never).is_err());
        assert!(bg.post(&ev, Mode::Guide, None, &never).is_err());
        let gone = TargetBinding { pid: u32::MAX / 2, start_time: 1 };
        assert_eq!(bg.post(&ev, Mode::Background, Some(gone), &never).unwrap_err(), "no_target_app");
        let mut drive = MacInput::with_poster(Mode::Drive, true, "FixtureApp", Box::new(rec.clone()));
        assert_eq!(drive.name(), "cgevent");
        let click = [
            PlannedEvent::MouseMove { x: 1.0, y: 1.0 },
            PlannedEvent::MouseDown { button: rustfall_client_core::lines::Button::Left },
        ];
        assert_eq!(drive.post(&click, Mode::Drive, Some(gone), &never).unwrap_err(), "no_target_app");
        assert!(bg.held().is_empty() && bg.release_all().is_empty());
        assert!(rec.log.borrow().is_empty());
    }

    /// A stop while a drag sleeps between its steps: the rest of the drag is
    /// never posted, the button stays recorded, and release_all lets it go.
    #[test]
    fn a_cancelled_drag_stops_between_events_and_releases_the_button() {
        let rec = RecordingPoster::default();
        let mut drive = MacInput::with_poster(Mode::Drive, false, "", Box::new(rec.clone()));
        let drag = [
            PlannedEvent::MouseMove { x: 1.0, y: 1.0 },
            PlannedEvent::MouseDown { button: rustfall_client_core::lines::Button::Left },
            PlannedEvent::Sleep { ms: 5_000 },
            PlannedEvent::MouseMove { x: 50.0, y: 50.0 },
        ];
        let safety = rustfall_client_core::safety::Safety::new(true);
        let cancel = safety.begin();
        let stopper = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(30));
            safety.stop();
        });
        let started = std::time::Instant::now();
        assert_eq!(drive.post(&drag, Mode::Drive, None, &cancel).unwrap_err(), rustfall_client_core::safety::INTERRUPTED);
        stopper.join().unwrap();
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
        assert_eq!(rec.log.borrow().len(), 2, "move and down only");
        assert_eq!(drive.held(), ["mouse_left"]);
        assert_eq!(drive.release_all(), ["mouse_left"]);
        let log = rec.log.borrow();
        assert_eq!((log[2].0.kind, log[2].1), (Kind::MouseUp, PostTarget::System));
        assert!(drive.held().is_empty());
    }
}
