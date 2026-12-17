//! Fake OS backends: a fixture frame, a scripted accessibility tree, an input
//! recorder and an opener that opens nothing. They run on any OS and never
//! touch the real screen, pointer, keyboard or apps, so the whole client is
//! testable on a Mac.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::mpsc::Sender;
use std::time::Duration;

use crate::backend::{
    Accessibility, AxAction, Backends, Capture, Change, ElementHandle, Frame, Frontmost, Input, OpenHow, OpenKind, Opener,
};
use crate::lines::Button;
use crate::plan::PlannedEvent;
use crate::privacy::{AxNode, CapturePlan, ProcessProbe, TargetBinding, WindowInfo};
use crate::protocol::{AxElement, DisplayInfo, Mode};
use crate::safety::Cancel;

/// 1280x800 JPEG: white, a blue button-sized block in the middle.
pub const FIXTURE_JPEG: &[u8] = include_bytes!("../fixtures/frame.jpg");
pub const FIXTURE_SIZE: [u32; 2] = [1280, 800];

pub struct FakeCapture {
    pub display: DisplayInfo,
    pub windows: Vec<WindowInfo>,
    /// The owner the next frames report (Private mode). None = full screen.
    pub owner: Option<TargetBinding>,
    pub grabs: Rc<RefCell<u32>>,
    /// What the next frames report as changed.
    pub change: Rc<RefCell<Change>>,
}

impl FakeCapture {
    pub fn new() -> Self {
        FakeCapture {
            display: DisplayInfo { id: 1, width_pt: 1280.0, height_pt: 800.0, scale: 1.0, origin: [0.0, 0.0] },
            windows: Vec::new(),
            owner: None,
            grabs: Rc::new(RefCell::new(0)),
            change: Rc::new(RefCell::new(Change::Unknown)),
        }
    }
}

impl Default for FakeCapture {
    fn default() -> Self {
        Self::new()
    }
}

impl Capture for FakeCapture {
    fn displays(&self) -> Vec<DisplayInfo> {
        vec![self.display.clone()]
    }
    fn display_bounds(&self, display: u32) -> Option<[f64; 4]> {
        (display == self.display.id).then_some([
            self.display.origin[0],
            self.display.origin[1],
            self.display.width_pt,
            self.display.height_pt,
        ])
    }
    fn windows(&self) -> Vec<WindowInfo> {
        self.windows.clone()
    }
    fn grab(&mut self, _display: u32, plan: &CapturePlan) -> Result<Frame, String> {
        *self.grabs.borrow_mut() += 1;
        // The fixture stands in for whatever the plan allows; Private-mode
        // frames report the owner the test set.
        let owner = if plan.keep.is_some() { self.owner } else { None };
        let change = *self.change.borrow();
        Ok(Frame { jpeg: FIXTURE_JPEG.to_vec(), width: FIXTURE_SIZE[0], height: FIXTURE_SIZE[1], owner, change })
    }
}

/// What the fake accessibility backend puts in each handle: the element's name.
#[derive(Debug, Clone, PartialEq)]
pub struct FakeElement(pub String);

#[derive(Default)]
pub struct FakeAccessibility {
    pub tree: Rc<RefCell<Vec<AxNode>>>,
    /// (name from the handle acted on, action).
    pub acted: Rc<RefCell<Vec<(String, AxAction)>>>,
    pub reads: Rc<RefCell<Vec<TargetBinding>>>,
    /// The focused element's frame in global points, if any.
    pub focus: Rc<RefCell<Option<[f64; 4]>>>,
    /// The app in front. None: the backend cannot tell (no whole-screen tables).
    pub front: Rc<RefCell<Option<Frontmost>>>,
}

fn with_handles(n: &AxNode) -> AxNode {
    let name = n.title.clone().or(n.label.clone()).unwrap_or_default();
    AxNode {
        handle: n.handle.clone().or_else(|| Some(ElementHandle::new(FakeElement(name)))),
        children: n.children.iter().map(with_handles).collect(),
        ..n.clone()
    }
}

impl Accessibility for FakeAccessibility {
    fn reads_frontmost(&self) -> bool {
        self.front.borrow().is_some()
    }
    fn frontmost(&mut self) -> Option<Frontmost> {
        self.front.borrow().clone()
    }
    fn tree(&mut self, target: TargetBinding, _region: [f64; 4], _frame: [u32; 2]) -> Result<Vec<AxNode>, String> {
        self.reads.borrow_mut().push(target);
        Ok(self.tree.borrow().iter().map(with_handles).collect())
    }
    fn act(
        &mut self,
        _target: TargetBinding,
        _element: &AxElement,
        handle: &ElementHandle,
        action: &AxAction,
        cancel: &Cancel,
    ) -> Result<&'static str, String> {
        cancel.check()?;
        let FakeElement(name) = handle.get::<FakeElement>().cloned().ok_or("stale_target")?;
        self.acted.borrow_mut().push((name, action.clone()));
        Ok(match action {
            AxAction::Press => "ax-press",
            AxAction::Focus => "ax-focus",
            AxAction::Insert(_) => "ax-insert",
        })
    }
    fn focused(&mut self, _target: Option<TargetBinding>) -> Option<[f64; 4]> {
        *self.focus.borrow()
    }
}

/// Blocks inside `post` after `after` events in all have been posted: tells
/// the test over `inside`, then waits for the cancel token (at most 5 s).
pub struct Block {
    pub after: usize,
    pub inside: Sender<()>,
}

#[derive(Default)]
pub struct FakeInput {
    pub posted: Rc<RefCell<Vec<(Mode, PlannedEvent)>>>,
    pub held: Rc<RefCell<Vec<String>>>,
    /// Every `release_all` that let something go.
    pub released: Rc<RefCell<Vec<Vec<String>>>>,
    pub block: Rc<RefCell<Option<Block>>>,
    last_mode: Option<Mode>,
}

fn button_name(b: Button) -> String {
    match b {
        Button::Left => "mouse_left",
        Button::Right => "mouse_right",
        Button::Middle => "mouse_middle",
    }
    .into()
}

impl Input for FakeInput {
    fn name(&self) -> &'static str {
        "fake"
    }
    fn post(
        &mut self,
        events: &[PlannedEvent],
        mode: Mode,
        target: Option<TargetBinding>,
        cancel: &Cancel,
    ) -> Result<&'static str, String> {
        assert!(matches!(mode, Mode::Background | Mode::Drive), "dry-run and guide must never reach an input backend");
        self.last_mode = Some(mode);
        for e in events {
            cancel.check()?;
            if let PlannedEvent::Sleep { ms } = e {
                cancel.sleep(Duration::from_millis(*ms))?;
            }
            self.posted.borrow_mut().push((mode, e.clone()));
            let mut held = self.held.borrow_mut();
            match e {
                PlannedEvent::MouseDown { button } => held.push(button_name(*button)),
                PlannedEvent::MouseUp { button } => held.retain(|h| *h != button_name(*button)),
                PlannedEvent::KeyDown { key } if !held.contains(key) => held.push(key.clone()),
                PlannedEvent::KeyUp { key } => held.retain(|h| h != key),
                _ => {}
            }
            drop(held);
            let due = self.block.borrow().as_ref().is_some_and(|b| self.posted.borrow().len() == b.after);
            if due && let Some(b) = self.block.borrow_mut().take() {
                let _ = b.inside.send(());
                cancel.sleep(Duration::from_secs(5))?;
            }
        }
        Ok(if mode == Mode::Background && target.is_some() { "pid-events" } else { "hid-events" })
    }
    fn held(&self) -> Vec<String> {
        self.held.borrow().clone()
    }
    fn release_all(&mut self) -> Vec<String> {
        let names = std::mem::take(&mut *self.held.borrow_mut());
        if names.is_empty() {
            return names;
        }
        let mode = self.last_mode.unwrap_or(Mode::Background);
        let ups = crate::plan::release_all(&names);
        self.posted.borrow_mut().extend(ups.into_iter().map(|e| (mode, e)));
        self.released.borrow_mut().push(names.clone());
        names
    }
}

#[derive(Default, Clone)]
pub struct FakeProbe {
    pub alive: Rc<RefCell<HashMap<u32, u64>>>,
}

impl ProcessProbe for FakeProbe {
    fn start_time(&self, pid: u32) -> Option<u64> {
        self.alive.borrow().get(&pid).copied()
    }
}

/// Knows two apps (Safari, FixtureApp) and one folder (Downloads); records
/// what it would open and opens nothing. With a target only FixtureApp may open.
#[derive(Default)]
pub struct FakeOpener {
    pub opened: Rc<RefCell<Vec<(String, OpenHow)>>>,
}

impl Opener for FakeOpener {
    fn open(&mut self, name: &str, target: Option<TargetBinding>, how: OpenHow) -> Result<OpenKind, String> {
        let low = name.trim().to_lowercase();
        let kind = match low.as_str() {
            "safari" | "fixtureapp" => OpenKind::App,
            "downloads" => OpenKind::Folder,
            _ => return Err("open_not_found".into()),
        };
        if target.is_some() && (kind == OpenKind::Folder || low != "fixtureapp") {
            return Err("off_target_app".into());
        }
        if how != OpenHow::Resolve {
            self.opened.borrow_mut().push((name.to_string(), how));
        }
        Ok(kind)
    }
}

/// Handles to inspect the fakes after they are boxed into `Backends`.
pub struct FakeHandles {
    pub grabs: Rc<RefCell<u32>>,
    pub change: Rc<RefCell<Change>>,
    pub tree: Rc<RefCell<Vec<AxNode>>>,
    pub acted: Rc<RefCell<Vec<(String, AxAction)>>>,
    pub ax_reads: Rc<RefCell<Vec<TargetBinding>>>,
    pub focus: Rc<RefCell<Option<[f64; 4]>>>,
    pub front: Rc<RefCell<Option<Frontmost>>>,
    pub posted: Rc<RefCell<Vec<(Mode, PlannedEvent)>>>,
    pub held: Rc<RefCell<Vec<String>>>,
    pub released: Rc<RefCell<Vec<Vec<String>>>>,
    pub block: Rc<RefCell<Option<Block>>>,
    pub alive: Rc<RefCell<HashMap<u32, u64>>>,
    pub opened: Rc<RefCell<Vec<(String, OpenHow)>>>,
}

/// Fake backends. `target` makes the fake capture report frames from that
/// app instance and lists one window for it; it is also alive in the probe.
pub fn backends(target: Option<TargetBinding>) -> (Backends, FakeHandles) {
    let mut capture = FakeCapture::new();
    let probe = FakeProbe::default();
    if let Some(t) = target {
        capture.owner = Some(t);
        capture.windows.push(WindowInfo { owner: t, rect: [100.0, 100.0, 800.0, 500.0], on_screen: true });
        probe.alive.borrow_mut().insert(t.pid, t.start_time);
    }
    let ax = FakeAccessibility::default();
    let input = FakeInput::default();
    let open = FakeOpener::default();
    let handles = FakeHandles {
        grabs: capture.grabs.clone(),
        change: capture.change.clone(),
        tree: ax.tree.clone(),
        acted: ax.acted.clone(),
        ax_reads: ax.reads.clone(),
        focus: ax.focus.clone(),
        front: ax.front.clone(),
        posted: input.posted.clone(),
        held: input.held.clone(),
        released: input.released.clone(),
        block: input.block.clone(),
        alive: probe.alive.clone(),
        opened: open.opened.clone(),
    };
    (
        Backends {
            capture: Box::new(capture),
            ax: Box::new(ax),
            input: Box::new(input),
            probe: Box::new(probe),
            open: Box::new(open),
        },
        handles,
    )
}
