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
use rustfall_client_core::human::{self, Style};
use rustfall_client_core::plan::PlannedEvent;
use rustfall_client_core::privacy::{ProcessProbe, TargetBinding};
use rustfall_client_core::protocol::Mode;
use rustfall_client_core::safety::Cancel;

use crate::ax::{AxNode, ax_click, ax_confirm, ax_press_direct};
use crate::events::{self, HeldState, Kind, OsEvent};
use crate::geometry::{click_stack, off_target, off_target_message, pid_at};
use crate::own_windows;
use crate::poster::{CgPoster, PostTarget, Poster};
use crate::process::MacProbe;
use crate::sys;

/// Waiting for an app brought forward: up to 1.2 s, checked every 100 ms.
const FORWARD_POLLS: u32 = 12;
const FORWARD_POLL_MS: u64 = 100;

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

/// What input needs to know about the desktop to borrow the keyboard: which
/// window is in front, and how to bring one forward. [`RealDesktop`] asks the
/// system; tests give a fake.
pub trait Desktop {
    /// The process whose normal window is in front.
    fn front_pid(&self) -> Option<i32>;
    /// Ask for `pid`'s app to come to the front (it may take a moment).
    fn bring_forward(&mut self, pid: i32);
    /// Does this process drop events posted to it while it is in the back?
    fn ignores_background_input(&self, pid: i32) -> bool;
}

pub struct RealDesktop;

impl Desktop for RealDesktop {
    fn front_pid(&self) -> Option<i32> {
        let own = std::process::id() as i32;
        sys::window_rows(true).iter().find(|w| w.layer == 0 && w.pid != own).map(|w| w.pid)
    }

    fn bring_forward(&mut self, pid: i32) {
        // AXFrontmost works from a background process; activateWithOptions
        // is refused there since macOS 14.
        let app = AxNode::application(pid);
        if !app.set("AXFrontmost", objc2_core_foundation::CFBoolean::new(true)) {
            sys::activate(pid);
        }
    }

    fn ignores_background_input(&self, pid: i32) -> bool {
        ignores_background_pointer(pid)
    }
}

/// How an app that drops events sent to its process gets them instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Borrow {
    /// Real pointer events, the user's pointer put back after.
    Pointer,
    /// Real key events, once the app is in front.
    Keyboard,
}

/// Which borrowing `evs` need for an app that ignores background input, if
/// any. Pointer events win: they bring the app forward as well, and the keys
/// of the same line follow it. Pure.
pub fn borrow_for(evs: &[OsEvent], ignores_background: bool) -> Option<Borrow> {
    if !ignores_background {
        return None;
    }
    if evs.iter().any(|e| e.point().is_some()) {
        return Some(Borrow::Pointer);
    }
    evs.iter().any(|e| matches!(e.kind, Kind::KeyDown | Kind::KeyUp | Kind::Unicode)).then_some(Borrow::Keyboard)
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
    desktop: Box<dyn Desktop>,
    /// How human real pointer moves and clicks look.
    style: Style,
    moves: u64,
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
            desktop: Box::new(RealDesktop),
            style: Style::Fast,
            moves: 0,
        }
    }

    /// One left click at global point `p` on a Firefox-family app, as real
    /// input: brought forward and checked on top first, the user's pointer
    /// put back after (see `borrow_pointer`).
    pub fn real_click(&mut self, pid: i32, p: (f64, f64), cancel: &Cancel) -> Result<&'static str, String> {
        let mut evs = vec![OsEvent::new(Kind::MouseMove), OsEvent::new(Kind::MouseDown), OsEvent::new(Kind::MouseUp)];
        for e in &mut evs {
            e.x = Some(p.0);
            e.y = Some(p.1);
        }
        self.borrow_pointer(&evs, pid, cancel)
    }

    /// The same, with `desktop` answering what is in front (tests).
    pub fn with_desktop(mut self, desktop: Box<dyn Desktop>) -> Self {
        self.desktop = desktop;
        self
    }

    fn post_all(&mut self, evs: &[OsEvent], to: PostTarget, cancel: &Cancel) -> Result<(), String> {
        if self.last_target != Some(to) && !self.held.is_empty() {
            // Held input belongs to another target: let it go first.
            self.release_all();
            return Err("target_changed".into());
        }
        self.last_target = Some(to);
        // Only Drive shows the real pointer moving like a hand: in Background
        // the user's own pointer is theirs, borrowed for an instant at most.
        let human = to == PostTarget::System && self.style != Style::Fast && self.mode == Mode::Drive;
        let mut moved = false;
        for e in evs {
            // Cut short: what is held stays recorded for the session's release_all.
            cancel.check()?;
            if e.kind == Kind::Sleep {
                cancel.sleep(Duration::from_millis(e.ms))?;
                continue;
            }
            // Real input the user sees: the pointer travels like a hand, and
            // a press waits a moment and is held as a finger holds it.
            if human && e.kind == Kind::MouseMove && e.point().is_some() {
                self.travel(e, cancel)?;
                moved = true;
                continue;
            }
            if human && e.kind == Kind::MouseDown {
                self.moves += 1;
                let (dwell, _) = human::click_timing(self.style, &self.moves.to_string());
                if moved {
                    cancel.sleep(Duration::from_millis(dwell))?;
                }
            }
            if human && e.kind == Kind::MouseUp {
                let (_, hold) = human::click_timing(self.style, &self.moves.to_string());
                cancel.sleep(Duration::from_millis(hold))?;
            }
            if let Err(err) = self.poster.post(e, to) {
                self.release_all();
                return Err(err);
            }
            self.held.record(e);
        }
        Ok(())
    }

    /// One pointer move as a hand makes it, from where the pointer is now.
    /// A held button stays held: the path is a drag.
    fn travel(&mut self, e: &OsEvent, cancel: &Cancel) -> Result<(), String> {
        let to = e.point().expect("checked by the caller");
        self.moves += 1;
        let path = human::mouse_path(sys::pointer(), to, 30.0, self.style, &self.moves.to_string());
        let mut t = 0.0;
        for (p, at) in path {
            cancel.sleep(Duration::from_secs_f64((at - t).max(0.0)))?;
            t = at;
            let step = OsEvent { x: Some(p.0), y: Some(p.1), ..e.clone() };
            if let Err(err) = self.poster.post(&step, PostTarget::System) {
                self.release_all();
                return Err(err);
            }
        }
        self.held.record(e);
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
        // Firefox-family browsers: a button or link right under the point
        // takes AXPress, so the user's pointer stays put. Anything else (a
        // board square, a div with a click handler) gets the real pointer,
        // borrowed for an instant: an AXPress further up the tree can report
        // success and do nothing.
        let gecko = self.desktop.ignores_background_input(pid);
        if self.prefer_ax {
            cancel.check()?;
            let app = AxNode::application(pid);
            let via = match ax_shortcut(evs) {
                Some(AxShortcut::Click((x, y))) if gecko => app.element_or_deepest(x, y).and_then(|hit| ax_press_direct(&hit)),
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
        match borrow_for(evs, gecko) {
            Some(Borrow::Pointer) => return self.borrow_pointer(evs, pid, cancel),
            Some(Borrow::Keyboard) => return self.borrow_keyboard(evs, pid, cancel),
            None => {}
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
            // Firefox-family browsers can take most of a second to come
            // forward: 250 ms often failed the click as covered.
            let mut ready = false;
            for _ in 0..FORWARD_POLLS {
                cancel.sleep(Duration::from_millis(FORWARD_POLL_MS))?;
                if in_front() && on_top(p) {
                    ready = true;
                    break;
                }
            }
            if !ready {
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
        // Background: the user's pointer goes straight back. Drive with
        // human moves: left where it clicked, as a person leaves it.
        if self.style == Style::Fast || self.mode != Mode::Drive {
            let _ = self.poster.post(&back, PostTarget::System);
        }
        posted.map(|()| "hid-borrowed")
    }

    /// For an app that drops key events sent to its process while it is not in
    /// front (Firefox and its kin): post them as real input, to the app in
    /// front, so it is brought to the front and verified first, and checked
    /// again before every key goes down. The stop check runs before every
    /// event, so Esc or the user's own input cuts a word short; the pointer is
    /// never touched.
    fn borrow_keyboard(&mut self, evs: &[OsEvent], pid: i32, cancel: &Cancel) -> Result<&'static str, String> {
        if self.desktop.front_pid() != Some(pid) {
            self.desktop.bring_forward(pid);
            let mut ready = false;
            for _ in 0..FORWARD_POLLS {
                cancel.sleep(Duration::from_millis(FORWARD_POLL_MS))?;
                if self.desktop.front_pid() == Some(pid) {
                    ready = true;
                    break;
                }
            }
            if !ready {
                return Err("target_covered".into());
            }
        }
        if self.last_target != Some(PostTarget::System) && !self.held.is_empty() {
            self.release_all();
            return Err("target_changed".into());
        }
        self.last_target = Some(PostTarget::System);
        for e in evs {
            cancel.check()?;
            if e.kind == Kind::Sleep {
                cancel.sleep(Duration::from_millis(e.ms))?;
                continue;
            }
            // Real keys land on whatever is in front now: never on another app.
            if matches!(e.kind, Kind::KeyDown | Kind::Unicode) && self.desktop.front_pid() != Some(pid) {
                self.release_all();
                return Err("target_covered".into());
            }
            if let Err(err) = self.poster.post(e, PostTarget::System) {
                self.release_all();
                return Err(err);
            }
            self.held.record(e);
        }
        // The word goes on: the next characters, and the keys after it, go to this app.
        self.front.set(Some((pid, std::time::Instant::now())));
        Ok(if evs.is_empty() { "noop" } else { "hid-keys-borrowed" })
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
/// They also drop key events posted to their process while they are not in
/// front, so keys are borrowed the same way ([`Borrow::Keyboard`]).
const BACKGROUND_POINTER_IGNORED: &[&str] =
    &["org.mozilla.", "app.zen-browser.", "io.gitlab.librewolf", "one.ablaze.floorp", "net.waterfox.", "org.torproject."];

/// Is this bundle id a Gecko browser? Pure.
pub fn is_gecko_bundle(id: &str) -> bool {
    BACKGROUND_POINTER_IGNORED.iter().any(|p| id.starts_with(p))
}

/// Chromium browsers, which drop mouse events posted to their process too.
const CHROMIUM_BROWSERS: &[&str] = &[
    "com.google.Chrome",
    "com.brave.Browser",
    "com.microsoft.edgemac",
    "company.thebrowser.",
    "com.vivaldi.Vivaldi",
    "com.operasoftware.",
    "org.chromium.Chromium",
];

/// Does this app drop mouse events posted to its process? Gecko and
/// Chromium browsers, and Electron apps (Slack, Discord, VS Code, Notion…),
/// which are Chromium inside: a click sent to Slack's process did nothing.
pub fn ignores_background_pointer(pid: i32) -> bool {
    let Some(app) = sys::running_apps().into_iter().find(|a| a.pid == pid) else { return false };
    app.bundle_id.as_deref().is_some_and(|id| is_gecko_bundle(id) || CHROMIUM_BROWSERS.iter().any(|p| id.starts_with(p)))
        || app.bundle_path.as_deref().is_some_and(is_electron_bundle)
}

/// Is the app at `path` built on Electron?
pub fn is_electron_bundle(path: &str) -> bool {
    std::path::Path::new(path).join("Contents/Frameworks/Electron Framework.framework").exists()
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
    fn set_style(&mut self, style: Style) {
        self.style = style;
    }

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

    struct FakeDesktop {
        front: std::rc::Rc<std::cell::Cell<Option<i32>>>,
        /// Comes forward when asked.
        obeys: bool,
        gecko: bool,
        asked: std::rc::Rc<std::cell::Cell<u32>>,
        /// After this many looks, someone else takes the front.
        steal_after: std::rc::Rc<std::cell::Cell<Option<u32>>>,
        looks: std::cell::Cell<u32>,
    }

    impl Desktop for FakeDesktop {
        fn front_pid(&self) -> Option<i32> {
            let n = self.looks.get() + 1;
            self.looks.set(n);
            if self.steal_after.get().is_some_and(|k| n > k) {
                self.front.set(Some(999));
            }
            self.front.get()
        }
        fn bring_forward(&mut self, pid: i32) {
            self.asked.set(self.asked.get() + 1);
            if self.obeys {
                self.front.set(Some(pid));
            }
        }
        fn ignores_background_input(&self, _pid: i32) -> bool {
            self.gecko
        }
    }

    use std::cell::Cell;
    type Shared<T> = Rc<Cell<T>>;

    type GeckoRig = (MacInput, RecordingPoster, Shared<Option<i32>>, Shared<u32>, Shared<Option<u32>>);

    fn gecko_input(front: Option<i32>, obeys: bool, gecko: bool) -> GeckoRig {
        let rec = RecordingPoster::default();
        let (front, asked, steal) = (Rc::new(Cell::new(front)), Rc::new(Cell::new(0)), Rc::new(Cell::new(None)));
        let desk = FakeDesktop {
            front: front.clone(),
            obeys,
            gecko,
            asked: asked.clone(),
            steal_after: steal.clone(),
            looks: Default::default(),
        };
        let input = MacInput::with_poster(Mode::Background, false, "", Box::new(rec.clone())).with_desktop(Box::new(desk));
        (input, rec, front, asked, steal)
    }

    #[test]
    fn gecko_bundles_and_the_borrow_choice_are_pure() {
        for id in ["org.mozilla.firefox", "app.zen-browser.zen", "io.gitlab.librewolf-community.librewolf"] {
            assert!(is_gecko_bundle(id), "{id}");
        }
        for id in ["com.apple.Safari", "com.google.Chrome", "com.apple.TextEdit"] {
            assert!(!is_gecko_bundle(id), "{id}");
        }
        assert_eq!(borrow_for(&os("type \"hi\""), true), Some(Borrow::Keyboard));
        assert_eq!(borrow_for(&os("press cmd+t"), true), Some(Borrow::Keyboard));
        assert_eq!(borrow_for(&os("click 10 10"), true), Some(Borrow::Pointer));
        assert_eq!(borrow_for(&os("type \"hi\""), false), None);
        assert_eq!(borrow_for(&[], true), None);
        assert_eq!(borrow_for(&os("wait 100"), true), None);
    }

    #[test]
    fn firefox_keys_come_forward_then_are_posted_as_real_input() {
        let (mut input, rec, front, asked, _) = gecko_input(Some(5), true, true);
        let via = input.background(&os("type \"hi\""), 42, &Cancel::never());
        assert_eq!(via, Ok("hid-keys-borrowed"));
        assert_eq!(asked.get(), 1, "brought forward once");
        assert_eq!(input.front.get().map(|(p, _)| p), Some(42), "later keys with no target follow it");
        assert_eq!(front.get(), Some(42));
        let log = rec.log.borrow();
        assert!(!log.is_empty() && log.iter().all(|(_, t)| *t == PostTarget::System), "{log:?}");
    }

    #[test]
    fn firefox_keys_are_not_posted_when_it_will_not_come_forward() {
        let (mut input, rec, _, asked, _) = gecko_input(Some(5), false, true);
        assert_eq!(input.background(&os("press cmd+t"), 42, &Cancel::never()), Err("target_covered".into()));
        assert_eq!(asked.get(), 1);
        assert!(rec.log.borrow().is_empty(), "nothing typed into the app that is in front");
    }

    #[test]
    fn firefox_keys_stop_when_another_app_takes_the_front_mid_word() {
        let (mut input, rec, _, _, steal) = gecko_input(Some(42), true, true);
        steal.set(Some(3)); // the first looks pass, then another app is in front
        let word: Vec<OsEvent> = (0..8).flat_map(|_| os("type \"a\"")).collect();
        let r = input.background(&word, 42, &Cancel::never());
        assert_eq!(r, Err("target_covered".into()));
        let n = rec.log.borrow().iter().filter(|(e, _)| e.kind == Kind::Unicode || e.kind == Kind::KeyDown).count();
        assert!((1..8).contains(&n), "typing stopped part way: {n}");
    }

    #[test]
    fn firefox_keys_check_the_kill_switch_between_events() {
        let (mut input, rec, ..) = gecko_input(Some(42), true, true);
        let safety = rustfall_client_core::safety::Safety::new(true);
        let cancel = safety.begin();
        safety.stop();
        assert!(input.background(&os("type \"abc\""), 42, &cancel).is_err());
        assert!(rec.log.borrow().is_empty());
    }

    #[test]
    fn other_apps_keep_getting_pid_events() {
        let (mut input, rec, front, asked, _) = gecko_input(Some(5), true, false);
        assert_eq!(input.background(&os("type \"hi\""), 42, &Cancel::never()), Ok("pid-events"));
        assert_eq!(asked.get(), 0);
        assert_eq!(front.get(), Some(5), "the user's front app is left alone");
        assert!(rec.log.borrow().iter().all(|(_, t)| *t == PostTarget::Process(42)));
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
