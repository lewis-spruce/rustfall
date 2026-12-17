//! The Accessibility API: the bound target's element tree and actions on its
//! elements, the core's `Accessibility` seam. Ported from `AXNode` (AX.swift),
//! `AXSearch.collect` (LiveSupport.swift), `ElementReader` (Elements.swift)
//! and `Executor.executeElement` / `axClick` / `axType` / `axPress`.
//!
//! Privacy: only the bound app instance (pid plus start time) is read, never
//! another app; secure text fields and everything under them are never read
//! (no value, no children); every read is bounded so a huge tree cannot stall
//! the session. Needs Accessibility; without it every read is empty.

use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::ptr::NonNull;

use objc2_application_services::{AXError, AXUIElement, AXValue, AXValueType};
use objc2_core_foundation::{CFArray, CFBoolean, CFNumber, CFRetained, CFString, CFType, CGPoint, CGSize};

use rustfall_client_core::backend::{Accessibility, AxAction, ElementHandle, Frontmost};
use rustfall_client_core::privacy::{ProcessProbe, TargetBinding};
use rustfall_client_core::protocol::{AxElement, Mode};
use rustfall_client_core::safety::Cancel;

use crate::ax_map::{self, AxRaw, ElementSnapshot, PRESS_ROLES};
use crate::events::{HeldState, Kind, OsEvent, chunks};
use crate::geometry::ShotMapping;
use crate::poster::{CgPoster, PostTarget, Poster};
use crate::process::{MacProbe, binding_of};

/// Nodes visited per read, like the Swift walk.
pub const MAX_NODES: usize = 4000;
/// Seconds an app may take to answer one AX call.
pub const MESSAGING_TIMEOUT_S: f32 = 1.5;

/// One accessibility element. Every call fails soft (None/false).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct AxNode(pub CFRetained<AXUIElement>);

impl AxNode {
    pub fn application(pid: i32) -> AxNode {
        // SAFETY: creates a reference to the app's accessibility element.
        let app = unsafe { AXUIElement::new_application(pid) };
        // SAFETY: plain setter on a valid element.
        unsafe { app.set_messaging_timeout(MESSAGING_TIMEOUT_S) };
        AxNode(app)
    }

    pub fn attr(&self, name: &str) -> Option<CFRetained<CFType>> {
        let key = CFString::from_str(name);
        let mut v: *const CFType = std::ptr::null();
        // SAFETY: `v` is a valid out pointer; a copied value is owned (+1).
        let err = unsafe { self.0.copy_attribute_value(&key, NonNull::from(&mut v)) };
        if err != AXError::Success {
            return None;
        }
        // SAFETY: on success `v` is a +1 CFTypeRef or null.
        NonNull::new(v as *mut CFType).map(|p| unsafe { CFRetained::from_raw(p) })
    }

    pub fn string(&self, name: &str) -> Option<String> {
        let v = self.attr(name)?;
        let v = match v.downcast::<CFString>() {
            Ok(s) => return Some(s.to_string()),
            Err(v) => v,
        };
        let n = v.downcast::<CFNumber>().ok()?;
        n.as_i64().map(|i| i.to_string()).or_else(|| n.as_f64().map(|f| f.to_string()))
    }

    pub fn string_or_empty(&self, name: &str) -> String {
        self.string(name).unwrap_or_default()
    }

    pub fn boolean(&self, name: &str) -> Option<bool> {
        self.attr(name)?.downcast::<CFBoolean>().ok().map(|b| b.as_bool())
    }

    pub fn element(&self, name: &str) -> Option<AxNode> {
        self.attr(name)?.downcast::<AXUIElement>().ok().map(AxNode)
    }

    pub fn elements(&self, name: &str) -> Vec<AxNode> {
        let Some(arr) = self.attr(name).and_then(|v| v.downcast::<CFArray>().ok()) else {
            return Vec::new();
        };
        // SAFETY: element-valued attributes are arrays of AXUIElement; checked per item below.
        let arr: CFRetained<CFArray<CFType>> = unsafe { CFRetained::cast_unchecked(arr) };
        arr.iter().filter_map(|v| v.downcast::<AXUIElement>().ok().map(AxNode)).collect()
    }

    pub fn role(&self) -> String {
        self.string_or_empty("AXRole")
    }
    pub fn subrole(&self) -> String {
        self.string_or_empty("AXSubrole")
    }
    pub fn is_secure(&self) -> bool {
        ax_map::is_secure(&self.role(), &self.subrole())
    }
    pub fn is_text(&self) -> bool {
        ax_map::is_text(&self.role())
    }
    pub fn enabled(&self) -> bool {
        self.boolean("AXEnabled").unwrap_or(true)
    }
    pub fn children(&self) -> Vec<AxNode> {
        self.elements("AXChildren")
    }
    pub fn parent(&self) -> Option<AxNode> {
        self.element("AXParent")
    }
    pub fn focused(&self) -> Option<AxNode> {
        self.element("AXFocusedUIElement")
    }
    /// Value, never of a secure field.
    pub fn value(&self) -> Option<String> {
        if self.is_secure() { None } else { self.string("AXValue") }
    }

    pub fn pid(&self) -> i32 {
        let mut p: libc::pid_t = 0;
        // SAFETY: `p` is a valid out pointer.
        unsafe { self.0.pid(NonNull::from(&mut p)) };
        p
    }

    /// Frame in global points.
    pub fn frame(&self) -> Option<[f64; 4]> {
        let pos = self.attr("AXPosition")?.downcast::<AXValue>().ok()?;
        let size = self.attr("AXSize")?.downcast::<AXValue>().ok()?;
        let mut p = CGPoint { x: 0.0, y: 0.0 };
        let mut s = CGSize { width: 0.0, height: 0.0 };
        // SAFETY: out pointers of the matching AXValue types.
        let ok = unsafe {
            pos.value(AXValueType::CGPoint, NonNull::from(&mut p).cast::<c_void>())
                && size.value(AXValueType::CGSize, NonNull::from(&mut s).cast::<c_void>())
        };
        ok.then_some([p.x, p.y, s.width, s.height])
    }

    pub fn actions(&self) -> Vec<String> {
        let mut names: *const CFArray = std::ptr::null();
        // SAFETY: `names` is a valid out pointer; the copied array is owned.
        let err = unsafe { self.0.copy_action_names(NonNull::from(&mut names)) };
        let Some(p) = NonNull::new(names as *mut CFArray).filter(|_| err == AXError::Success) else {
            return Vec::new();
        };
        // SAFETY: a +1 array; CFArray<CFType> claims nothing about the items,
        // each is checked to be a CFString below.
        let arr: CFRetained<CFArray<CFType>> = unsafe { CFRetained::cast_unchecked(CFRetained::from_raw(p)) };
        arr.iter().filter_map(|v| v.downcast::<CFString>().ok().map(|s| s.to_string())).collect()
    }

    pub fn perform(&self, action: &str) -> bool {
        // SAFETY: valid element and action name.
        unsafe { self.0.perform_action(&CFString::from_str(action)) == AXError::Success }
    }

    pub fn set(&self, name: &str, value: &CFType) -> bool {
        // SAFETY: valid element, attribute and value.
        unsafe { self.0.set_attribute_value(&CFString::from_str(name), value) == AXError::Success }
    }

    pub fn is_settable(&self, name: &str) -> bool {
        let mut settable: u8 = 0;
        // SAFETY: `settable` is a valid out pointer.
        let err = unsafe { self.0.is_attribute_settable(&CFString::from_str(name), NonNull::from(&mut settable)) };
        err == AXError::Success && settable != 0
    }

    pub fn focus(&self) -> bool {
        self.set("AXFocused", CFBoolean::new(true))
    }

    /// Hit test. On an application element the app answers, even under other windows.
    pub fn element_at(&self, x: f64, y: f64) -> Option<AxNode> {
        let mut out: *const AXUIElement = std::ptr::null();
        // SAFETY: `out` is a valid out pointer; the element is owned (+1).
        let err = unsafe { self.0.copy_element_at_position(x as f32, y as f32, NonNull::from(&mut out)) };
        NonNull::new(out as *mut AXUIElement)
            .filter(|_| err == AXError::Success)
            .map(|p| AxNode(unsafe { CFRetained::from_raw(p) }))
    }

    /// Every window that can be reached: AXWindows can be empty (windows on
    /// another Space), so also the main and focused window and window children.
    pub fn all_windows(&self) -> Vec<AxNode> {
        let mut out = self.elements("AXWindows");
        let focused = self.focused();
        let extra = [
            self.element("AXMainWindow"),
            self.element("AXFocusedWindow"),
            focused.as_ref().and_then(|f| f.element("AXWindow")),
            focused.filter(|f| f.role() == "AXWindow"),
        ];
        for w in extra.into_iter().flatten() {
            if !out.contains(&w) {
                out.push(w);
            }
        }
        for c in self.children() {
            if c.role() == "AXWindow" && !out.contains(&c) {
                out.push(c);
            }
        }
        out
    }

    /// Hit test with a fallback: when the app answers coarsely (a container,
    /// or nothing right after launch), the smallest element holding the point.
    pub fn element_or_deepest(&self, x: f64, y: f64) -> Option<AxNode> {
        let holds = |f: Option<[f64; 4]>| f.is_some_and(|f| x >= f[0] && x < f[0] + f[2] && y >= f[1] && y < f[1] + f[3]);
        let hit = self.element_at(x, y).filter(|h| h.role() == "AXApplication" || holds(h.frame()));
        const CONTAINERS: [&str; 6] = ["AXApplication", "AXWindow", "AXGroup", "AXScrollArea", "AXSplitGroup", "AXLayoutArea"];
        if let Some(h) = &hit
            && !CONTAINERS.contains(&h.role().as_str())
        {
            return hit;
        }
        let roots = match &hit {
            Some(h) if h.role() != "AXApplication" => vec![h.clone()],
            _ => self.all_windows(),
        };
        let mut stack: Vec<AxNode> = roots.into_iter().filter(|n| holds(n.frame())).collect();
        let mut best: Option<(AxNode, f64)> = None;
        let mut seen = 0;
        while let Some(n) = stack.pop() {
            seen += 1;
            if seen > 3000 {
                break;
            }
            let Some(f) = n.frame().filter(|f| holds(Some(*f))) else {
                continue;
            };
            let area = f[2] * f[3];
            if best.as_ref().is_none_or(|b| area <= b.1) {
                best = Some((n.clone(), area));
            }
            stack.extend(n.children());
        }
        best.map(|b| b.0)
    }

    /// The fields the mapper needs. Secure fields: no value.
    pub fn raw(&self) -> AxRaw {
        let role = self.role();
        let subrole = self.subrole();
        let secure = ax_map::is_secure(&role, &subrole);
        AxRaw {
            title: self.string_or_empty("AXTitle"),
            description: self.string_or_empty("AXDescription"),
            placeholder: self.string_or_empty("AXPlaceholderValue"),
            identifier: self.string_or_empty("AXIdentifier"),
            value: if secure { None } else { self.string("AXValue") },
            enabled: self.enabled(),
            frame: self.frame(),
            pid: self.pid(),
            children: Vec::new(),
            role,
            subrole,
        }
    }

    pub fn snapshot(&self) -> Option<ElementSnapshot> {
        ElementSnapshot::of(&self.raw())
    }
}

/// Read the tree under `roots`, at most `budget` nodes, never below a secure
/// or text element. Returns the tree and the handle of each node, in the
/// same depth-first order as [`flatten`].
pub fn read_tree(roots: &[AxNode], budget: usize) -> (Vec<AxRaw>, Vec<AxNode>) {
    // Some apps link back up the tree (a child listing an ancestor or the
    // menu bar); each element is read once.
    fn walk(n: &AxNode, left: &mut usize, handles: &mut Vec<AxNode>, seen: &mut HashSet<AxNode>) -> Option<AxRaw> {
        if *left == 0 {
            return None;
        }
        *left -= 1;
        let mut raw = n.raw();
        handles.push(n.clone());
        if !ax_map::is_secure(&raw.role, &raw.subrole) && !ax_map::is_text(&raw.role) {
            for c in n.children() {
                if !seen.insert(c.clone()) {
                    continue;
                }
                match walk(&c, left, handles, seen) {
                    Some(r) => raw.children.push(r),
                    None => break,
                }
            }
        }
        Some(raw)
    }
    let mut left = budget;
    let mut handles = Vec::new();
    let mut seen: HashSet<AxNode> = roots.iter().cloned().collect();
    let tree = roots.iter().map_while(|r| walk(r, &mut left, &mut handles, &mut seen)).collect();
    (tree, handles)
}

/// Depth-first order of a raw tree (matches the handles of [`read_tree`]).
pub fn flatten(roots: &[AxRaw]) -> Vec<&AxRaw> {
    fn walk<'a>(n: &'a AxRaw, out: &mut Vec<&'a AxRaw>) {
        out.push(n);
        for c in &n.children {
            walk(c, out);
        }
    }
    let mut out = Vec::new();
    for r in roots {
        walk(r, &mut out);
    }
    out
}

/// What an element handle in the core's table holds: the AX element and how
/// it looked when it was listed, for the stale check before acting.
#[derive(Debug, Clone)]
pub struct MacElement {
    pub node: AxNode,
    pub listed: ElementSnapshot,
}

// ---------------------------------------------------------------- actions shared with input

/// Press the hit itself or its parent when it is a button, link or the
/// like (never a container further up): for browsers, where a press on an
/// ancestor of a web element can report success and do nothing. Returns
/// `observed.via`, or None to click for real instead.
pub fn ax_press_direct(hit: &AxNode) -> Option<&'static str> {
    let mut node = Some(hit.clone());
    for _ in 0..2 {
        let n = node?;
        if PRESS_ROLES.contains(&n.role().as_str()) && n.actions().iter().any(|a| a == "AXPress") {
            return n.perform("AXPress").then_some("ax-press");
        }
        node = n.parent();
    }
    None
}

/// Press a button-like element or focus a text element, walking up to four
/// parents from a hit (`Executor.axClick`). Returns `observed.via`.
pub fn ax_click(hit: &AxNode) -> Option<&'static str> {
    let mut node = Some(hit.clone());
    for _ in 0..4 {
        let n = node?;
        if n.is_text() {
            return n.focus().then_some("ax-focus");
        }
        if PRESS_ROLES.contains(&n.role().as_str()) && n.actions().iter().any(|a| a == "AXPress") {
            return n.perform("AXPress").then_some("ax-press");
        }
        node = n.parent();
    }
    None
}

/// Insert text into `field` (`Executor.axType`): replace the selection
/// (inserts at the caret, like typing), else set the whole value; each
/// checked by reading the value back.
pub fn ax_insert(field: &AxNode, text: &str) -> Option<&'static str> {
    if !may_insert(&field.role(), &field.subrole()) {
        return None;
    }
    let before = field.value().unwrap_or_default();
    let t = CFString::from_str(text);
    if field.is_settable("AXSelectedText") && field.set("AXSelectedText", &t) {
        let after = field.value().unwrap_or_default();
        if after != before && after.contains(text) {
            return Some("ax-insert");
        }
    }
    let whole = format!("{before}{text}");
    if field.is_settable("AXValue")
        && field.set("AXValue", &CFString::from_str(&whole))
        && field.value().as_deref() == Some(whole.as_str())
    {
        return Some("ax-value");
    }
    None
}

/// Only plain text fields take an AX insert. A secure field (role or
/// subrole AXSecureTextField) never does: its value is never read, and the
/// text goes in as keystrokes instead.
fn may_insert(role: &str, subrole: &str) -> bool {
    ax_map::is_text(role) && !ax_map::is_secure(role, subrole)
}

/// Return confirms and Escape cancels the focused element when it supports it.
pub fn ax_confirm(app: &AxNode, key: &str) -> Option<&'static str> {
    let f = app.focused()?;
    let action = match key {
        "return" => "AXConfirm",
        "escape" => "AXCancel",
        _ => return None,
    };
    (f.actions().iter().any(|a| a == action) && f.perform(action)).then_some("ax-confirm")
}

/// The accessibility backend for one session.
pub struct MacAccessibility {
    pub mode: Mode,
    probe: MacProbe,
    poster: Box<dyn Poster>,
    /// Apps already asked to build their full accessibility tree.
    woken: std::collections::HashSet<i32>,
}

impl MacAccessibility {
    /// Fallback clicks and keys post real CGEvents.
    pub fn new(mode: Mode) -> Self {
        Self::with_poster(mode, Box::new(CgPoster::new()))
    }

    pub fn with_poster(mode: Mode, poster: Box<dyn Poster>) -> Self {
        MacAccessibility { mode, probe: MacProbe, poster, woken: Default::default() }
    }

    fn check_alive(&self, t: TargetBinding) -> Result<(), String> {
        if self.probe.start_time(t.pid) == Some(t.start_time) { Ok(()) } else { Err("no_target_app".into()) }
    }

    /// Background fallback for an element without the AX action: a click at
    /// its centre posted to the target's pid (the real pointer stays put).
    fn click_center(&mut self, pid: i32, snap: &ElementSnapshot, cancel: &Cancel) -> Result<&'static str, String> {
        if self.mode != Mode::Background {
            return Err("bad_command: the element has no accessibility action; click it by its position instead".into());
        }
        let (x, y) = snap.center();
        let mut evs = vec![OsEvent::new(Kind::MouseMove), OsEvent::new(Kind::MouseDown), OsEvent::new(Kind::MouseUp)];
        for e in &mut evs {
            e.x = Some(x);
            e.y = Some(y);
        }
        cancel.check()?;
        // Down and up go together: a cut between them would leave the button held.
        for e in &evs {
            self.poster.post(e, PostTarget::Process(pid))?;
        }
        Ok("pid-events")
    }
}

/// Put each raw node's AX handle on the mapped node. The raw tree and the
/// mapped tree have the same shape (the reader never goes below secure or
/// text elements), and the handles are in the raw tree's depth-first order.
fn attach(raw: &AxRaw, node: &mut rustfall_client_core::privacy::AxNode, handles: &[AxNode], next: &mut usize) {
    let i = *next;
    *next += 1;
    if let (Some(h), Some(listed)) = (handles.get(i), ElementSnapshot::of(raw)) {
        node.handle = Some(ElementHandle::new(MacElement { node: h.clone(), listed }));
    }
    for (rc, nc) in raw.children.iter().zip(node.children.iter_mut()) {
        attach(rc, nc, handles, next);
    }
}

/// Seconds one app may take to say where its focus is: the overlay asks
/// before each key command, so a hung app must not hold the command up.
const FOCUS_TIMEOUT_S: f32 = 0.1;

impl Accessibility for MacAccessibility {
    fn focused(&mut self, target: Option<TargetBinding>) -> Option<[f64; 4]> {
        // Never ask our own process: an accessibility read of rustfall's own
        // web views off the main thread crashes WebKit. Without a target, ask
        // the app in front directly (not the system-wide element, which would
        // route into us whenever the composer has the keyboard).
        let me = std::process::id() as i32;
        let pid = match target {
            Some(t) => t.pid as i32,
            None => crate::sys::frontmost_app()?.pid,
        };
        if pid == me {
            return None;
        }
        // SAFETY: creates a reference to an accessibility element.
        let root = unsafe { AXUIElement::new_application(pid) };
        // SAFETY: plain setter on a valid element.
        unsafe { root.set_messaging_timeout(FOCUS_TIMEOUT_S) };
        let el = AxNode(root).focused()?;
        if el.pid() == me {
            return None;
        }
        // SAFETY: as above, on the element the app returned.
        unsafe { el.0.set_messaging_timeout(FOCUS_TIMEOUT_S) };
        let f = el.frame()?;
        (f[2] > 0.0 && f[3] > 0.0).then_some(f)
    }

    fn reads_frontmost(&self) -> bool {
        true
    }

    /// The app in front, pinned by pid and start time like a Private target.
    fn frontmost(&mut self) -> Option<Frontmost> {
        // The app with the top normal window: what the user sees. Not
        // NSWorkspace's frontmost app: off the main run loop (the app's
        // session thread) it goes stale and named an app on another display,
        // whose table then had no element in the frame. Not rustfall itself
        // either (the composer has the keyboard): never an accessibility
        // read of our own process.
        let own = std::process::id() as i32;
        let rows = crate::sys::window_rows(true);
        let top = rows.iter().find(|w| w.layer == 0 && w.pid != own && w.alpha > 0.0)?.pid;
        let app = crate::sys::running_apps().into_iter().find(|a| a.pid == top)?;
        let binding = binding_of(app.pid)?;
        let name = app.name.clone().or(app.executable.clone()).or(app.bundle_id.clone())?;
        Some(Frontmost { binding, name, bundle: app.bundle_id })
    }

    fn tree(
        &mut self,
        target: TargetBinding,
        region: [f64; 4],
        frame: [u32; 2],
    ) -> Result<Vec<rustfall_client_core::privacy::AxNode>, String> {
        self.check_alive(target)?;
        let pid = target.pid as i32;
        // Never read our own process (off the main thread that crashes WebKit):
        // rustfall lists nothing of itself.
        if pid == std::process::id() as i32 {
            return Ok(Vec::new());
        }
        let app = AxNode::application(pid);
        // Chromium and Electron apps (Chrome, Slack, Teams, VS Code) list only
        // their window frame until asked for the whole tree; the page or the
        // app's own controls then follow within a frame or two. Others ignore it.
        if self.woken.insert(pid) {
            app.set("AXManualAccessibility", CFBoolean::new(true));
        }
        let (raw, handles) = read_tree(&app.all_windows(), MAX_NODES);
        let display = crate::sys::containing(region[0] + region[2] / 2.0, region[1] + region[3] / 2.0)
            .unwrap_or_else(crate::sys::main_display);
        let m = ShotMapping::new(frame[0], frame[1], display.with_region(region));
        let mut starts: HashMap<i32, Option<TargetBinding>> = HashMap::new();
        let owner = |p: i32| {
            if p == pid {
                return Some(target);
            }
            *starts.entry(p).or_insert_with(|| binding_of(p))
        };
        let owner = std::cell::RefCell::new(owner);
        let mut nodes: Vec<_> = raw.iter().map(|r| ax_map::to_ax(r, &m, &|p| (owner.borrow_mut())(p))).collect();
        let mut next = 0;
        for (r, n) in raw.iter().zip(nodes.iter_mut()) {
            attach(r, n, &handles, &mut next);
        }
        Ok(nodes)
    }

    fn act(
        &mut self,
        target: TargetBinding,
        _element: &AxElement,
        handle: &ElementHandle,
        action: &AxAction,
        cancel: &Cancel,
    ) -> Result<&'static str, String> {
        self.check_alive(target)?;
        let pid = target.pid as i32;
        if pid == std::process::id() as i32 {
            return Err("stale_target".into());
        }
        let MacElement { node, listed } = handle.get::<MacElement>().cloned().ok_or("stale_target")?;
        if node.pid() != pid || listed.pid != pid {
            return Err("off_target_element".into());
        }
        let now = node.snapshot();
        if let Some(why) = ax_map::changed(&listed, now.as_ref()) {
            return Err(format!("stale_target: {why}"));
        }
        let now = now.ok_or("stale_target")?;
        cancel.check()?;
        match action {
            AxAction::Press => {
                // A Firefox-family browser: a button or link takes AXPress
                // (the user's pointer stays put); anything else, a real click.
                if self.mode == Mode::Background && !node.is_text() && crate::input::ignores_background_pointer(pid) {
                    if PRESS_ROLES.contains(&node.role().as_str())
                        && node.actions().iter().any(|a| a == "AXPress")
                        && node.perform("AXPress")
                    {
                        return Ok("ax-press");
                    }
                    let mut input = crate::input::MacInput::new(self.mode, false, "");
                    return input.real_click(pid, now.center(), cancel);
                }
                if node.is_text() {
                    if node.focus() {
                        return Ok("ax-focus");
                    }
                } else if node.actions().iter().any(|a| a == "AXPress") && node.perform("AXPress") {
                    return Ok("ax-press");
                }
                self.click_center(pid, &now, cancel)
            }
            AxAction::Focus => {
                if node.focus() {
                    return Ok("ax-focus");
                }
                self.click_center(pid, &now, cancel)
            }
            AxAction::Insert(text) => {
                if !node.focus() {
                    self.click_center(pid, &now, cancel)?;
                }
                if let Some(via) = ax_insert(&node, text) {
                    return Ok(via);
                }
                // Keys to the focused field: to the pid in background; in
                // drive only while the target is frontmost.
                let post_to = match self.mode {
                    Mode::Background => PostTarget::Process(pid),
                    Mode::Drive if crate::sys::frontmost_app().map(|a| a.pid) == Some(pid) => PostTarget::System,
                    Mode::Drive => {
                        return Err("off_target_element: target app is not frontmost; keys would reach another app".into());
                    }
                    Mode::DryRun | Mode::Guide => return Err("dry-run and guide never act".into()),
                };
                let held = HeldState::default();
                for c in chunks(text) {
                    cancel.check()?;
                    let mut e = OsEvent::new(Kind::Unicode);
                    e.text = Some(c);
                    e.flags = held.flags();
                    self.poster.post(&e, post_to)?;
                }
                Ok(if post_to == PostTarget::System { "hid-events" } else { "pid-events" })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::poster::RecordingPoster;

    /// A secure field is never inserted into by AX (so its value is never
    /// read): by role or by subrole, e.g. an AXTextField with subrole
    /// AXSecureTextField.
    #[test]
    fn secure_fields_never_take_an_ax_insert() {
        assert!(may_insert("AXTextField", ""));
        assert!(may_insert("AXTextArea", "AXSearchField"));
        assert!(!may_insert("AXTextField", "AXSecureTextField"));
        assert!(!may_insert("AXSecureTextField", ""));
        assert!(!may_insert("AXButton", ""));
    }

    #[test]
    fn flatten_is_depth_first() {
        let leaf = |t: &str| AxRaw { title: t.into(), ..Default::default() };
        let tree = vec![
            AxRaw {
                title: "a".into(),
                children: vec![leaf("b"), AxRaw { title: "c".into(), children: vec![leaf("d")], ..Default::default() }],
                ..Default::default()
            },
            leaf("e"),
        ];
        let order: Vec<&str> = flatten(&tree).iter().map(|r| r.title.as_str()).collect();
        assert_eq!(order, ["a", "b", "c", "d", "e"]);
    }

    /// Without Accessibility, a missing or exited target reads nothing and
    /// another process is never read in its place.
    #[test]
    fn a_target_that_is_gone_reads_nothing() {
        let mut child = std::process::Command::new("/bin/sleep").arg("5").spawn().unwrap();
        let pid = child.id() as i32;
        let bound = binding_of(pid).unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
        let mut ax = MacAccessibility::with_poster(Mode::DryRun, Box::new(RecordingPoster::default()));
        assert_eq!(ax.tree(bound, [0.0, 0.0, 100.0, 100.0], [100, 100]).unwrap_err(), "no_target_app");
        let el = AxElement { role: "button".into(), ..Default::default() };
        let handle = ElementHandle::new(());
        assert_eq!(ax.act(bound, &el, &handle, &AxAction::Press, &Cancel::never()).unwrap_err(), "no_target_app");
    }

    /// Our own process: alive, no windows; the read is empty, not an error,
    /// and nothing can be acted on.
    #[test]
    fn a_bound_process_without_windows_lists_nothing() {
        let me = binding_of(std::process::id() as i32).unwrap();
        let mut ax = MacAccessibility::with_poster(Mode::DryRun, Box::new(RecordingPoster::default()));
        let tree = ax.tree(me, [0.0, 0.0, 800.0, 600.0], [800, 600]).unwrap();
        assert!(tree.is_empty());
        let el = AxElement { role: "button".into(), title: Some("OK".into()), ..Default::default() };
        // A handle that is not one of ours (the core never makes one) is refused.
        let handle = ElementHandle::new(());
        assert_eq!(ax.act(me, &el, &handle, &AxAction::Press, &Cancel::never()).unwrap_err(), "stale_target");
    }

    /// Read-only, on a real app (Finder) when Accessibility is granted: every
    /// row of the core's element table maps back to an element handle, so
    /// `press #N` can find what it names.
    #[test]
    fn every_table_row_has_a_handle() {
        if !crate::permissions::status().accessibility {
            eprintln!("skipped: Accessibility not granted");
            return;
        }
        let Some(app) = crate::sys::find_app("com.apple.finder") else {
            eprintln!("skipped: Finder not running");
            return;
        };
        let bound = binding_of(app.pid).unwrap();
        let d = crate::sys::main_display();
        let (w, h) =
            crate::geometry::frame_size(d.width_pt.max(1.0), d.height_pt.max(1.0), d.scale.max(1.0), crate::geometry::MAX_EDGE);
        let mut ax = MacAccessibility::with_poster(Mode::DryRun, Box::new(RecordingPoster::default()));
        let tree = ax.tree(bound, d.rect(), [w, h]).unwrap();
        let (rows, _) = rustfall_client_core::privacy::element_rows(&tree, bound, [w, h]);
        let missing: Vec<_> =
            rows.iter().filter(|(_, h)| h.as_ref().and_then(|h| h.get::<MacElement>()).is_none()).map(|(e, _)| e).collect();
        assert!(missing.is_empty(), "rows without a handle: {missing:?}");
        eprintln!("{} rows, all with handles", rows.len());
    }
}
