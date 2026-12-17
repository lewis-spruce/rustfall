//! The OS seams. Each client implements these for its platform; `fakes`
//! implements them for tests on any OS.

use std::any::Any;
use std::fmt;
use std::rc::Rc;

use crate::plan::PlannedEvent;
use crate::privacy::{AxNode, CapturePlan, ProcessProbe, TargetBinding, WindowInfo};
use crate::protocol::{AxElement, DisplayInfo, Mode};
use crate::safety::Cancel;

/// What changed since the last frame the backend produced.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Change {
    /// The backend does not detect changes: every frame is sent, without `changed_rect`.
    #[default]
    Unknown,
    /// This area changed, `[x, y, w, h]` in frame pixels.
    Changed([i64; 4]),
    /// Same picture as before: the session skips it unless a heartbeat is due.
    Unchanged,
}

/// One encoded frame.
#[derive(Debug, Clone)]
pub struct Frame {
    pub jpeg: Vec<u8>,
    pub width: u32,
    pub height: u32,
    /// The process the pixels came from: Some(binding) for a Private-mode
    /// frame built only from that process's windows, None for full screen.
    pub owner: Option<TargetBinding>,
    /// Change since the backend's last frame (FrameGate.swift).
    pub change: Change,
}

pub trait Capture {
    fn displays(&self) -> Vec<DisplayInfo>;
    /// `[x, y, w, h]` of a display in global points.
    fn display_bounds(&self, display: u32) -> Option<[f64; 4]>;
    /// Top-level windows with their owning process (for Private mode).
    fn windows(&self) -> Vec<WindowInfo>;
    /// Capture what `plan` allows: its region, masked to `plan.keep` when set.
    /// Windows: Windows.Graphics.Capture (per window in Private mode).
    /// Linux: X11 per-window capture, or the ScreenCast portal on Wayland.
    fn grab(&mut self, display: u32, plan: &CapturePlan) -> Result<Frame, String>;
}

/// The OS's own handle to one accessibility element (an AXUIElement, a UIA
/// element, an AT-SPI accessible), carried from the tree read into the
/// element table, so an action reaches the element that was listed. The
/// table that holds it decides how long it lives.
#[derive(Clone)]
pub struct ElementHandle(Rc<dyn Any>);

impl ElementHandle {
    pub fn new<T: Any>(value: T) -> Self {
        ElementHandle(Rc::new(value))
    }
    /// The backend's own value, if it is a `T`.
    pub fn get<T: Any>(&self) -> Option<&T> {
        self.0.downcast_ref()
    }
}

impl fmt::Debug for ElementHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ElementHandle")
    }
}

impl PartialEq for ElementHandle {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum AxAction {
    Press,
    Focus,
    Insert(String),
}

/// The app in front, as the OS names it.
#[derive(Debug, Clone, PartialEq)]
pub struct Frontmost {
    pub binding: TargetBinding,
    pub name: String,
    pub bundle: Option<String>,
}

pub trait Accessibility {
    /// Whether [`Accessibility::frontmost`] works here: a whole-screen session
    /// then advertises `ax.elements.frontmost` and sends the frontmost app's tables.
    fn reads_frontmost(&self) -> bool {
        false
    }
    /// The app in front now (whole-screen sessions only).
    fn frontmost(&mut self) -> Option<Frontmost> {
        None
    }
    /// The bound target's accessibility tree, rects in pixels of the frame
    /// that shows `region` at `frame` size, each node with its handle. Reads
    /// only that process. Windows: UI Automation. Linux: AT-SPI.
    fn tree(&mut self, target: TargetBinding, region: [f64; 4], frame: [u32; 2]) -> Result<Vec<AxNode>, String>;
    /// Act on the element behind `handle` (listed as `element`) without the
    /// pointer: invoke, focus, set value. The backend refuses an element of
    /// another process (`off_target_element`) and one that changed since it
    /// was listed (`stale_target`). Returns the `observed.via` value:
    /// ax-press, ax-focus, ax-insert, ax-value.
    fn act(
        &mut self,
        target: TargetBinding,
        element: &AxElement,
        handle: &ElementHandle,
        action: &AxAction,
        cancel: &Cancel,
    ) -> Result<&'static str, String>;
    /// The focused element's frame in global points, `[x, y, w, h]`: the
    /// bound target's, or with none the frontmost app's. Only for the UI to
    /// show where keys land; never sent to the brain. Must answer fast.
    fn focused(&mut self, _target: Option<TargetBinding>) -> Option<[f64; 4]> {
        None
    }
}

pub trait Input {
    /// `input_backend` in session.create.
    fn name(&self) -> &'static str;
    /// Post events. Background mode delivers to `target` only, or with no
    /// target to the app under the events' point (never rustfall's own), and
    /// never moves the pointer; drive mode posts system input. Checks `cancel` before every
    /// event and sleeps through `cancel.sleep`, so the user can cut a command
    /// short; then returns Err and leaves what it holds for `release_all`.
    /// Returns `observed.via`.
    fn post(
        &mut self,
        events: &[PlannedEvent],
        mode: Mode,
        target: Option<TargetBinding>,
        cancel: &Cancel,
    ) -> Result<&'static str, String>;
    /// Keys and buttons held now, as `computer.input.nack.released` names
    /// them: key names, and `mouse_left`, `mouse_right`, `mouse_middle`.
    fn held(&self) -> Vec<String>;
    /// Let go of everything held. Returns the names released.
    fn release_all(&mut self) -> Vec<String>;
    /// How human pointer moves and clicks posted as real input should look.
    fn set_style(&mut self, _style: crate::human::Style) {}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenKind {
    App,
    Folder,
    Web,
}

impl OpenKind {
    pub fn as_str(self) -> &'static str {
        match self {
            OpenKind::App => "app",
            OpenKind::Folder => "folder",
            OpenKind::Web => "web",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenHow {
    /// Dry-run: resolve and check only.
    Resolve,
    /// Open without bringing anything forward.
    Background,
    /// Open and bring it forward (drive).
    Foreground,
}

/// `open "name"`: an app, a folder or a web address. Posts no input.
pub trait Opener {
    /// Resolve `name` and, unless `how` is `Resolve`, open it. With a
    /// `target`, only that app may be opened, no folder or web address: Err
    /// `off_target_app`, checked before anything opens. Err `open_not_found`
    /// when nothing matches. The result names the kind, never another app.
    fn open(&mut self, name: &str, target: Option<TargetBinding>, how: OpenHow) -> Result<OpenKind, String>;
}

/// A client that cannot open anything.
pub struct NoOpener;

impl Opener for NoOpener {
    fn open(&mut self, _name: &str, _target: Option<TargetBinding>, _how: OpenHow) -> Result<OpenKind, String> {
        Err("open_not_found".into())
    }
}

/// Every OS seam a client needs, boxed so the session is OS-neutral.
pub struct Backends {
    pub capture: Box<dyn Capture>,
    pub ax: Box<dyn Accessibility>,
    pub input: Box<dyn Input>,
    pub probe: Box<dyn ProcessProbe>,
    pub open: Box<dyn Opener>,
}
