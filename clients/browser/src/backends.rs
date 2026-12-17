//! The client's OS seams on one headless page.
//!
//! The "screen" is the page's 1280x800 viewport: one display at the origin,
//! scale 1, so global points, frame pixels and CSS pixels are the same.
//! There is one app on it, "Chromium" (the browser's own pid), always
//! frontmost, with one window filling the display. Whole-screen and
//! Private-mode sessions both work on that.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use rustfall_client_core::backend::{
    Accessibility, AxAction, Backends, Capture, Change, ElementHandle, Frame, Frontmost, Input, OpenHow, OpenKind, Opener,
};
use rustfall_client_core::plan::PlannedEvent;
use rustfall_client_core::privacy::{AxNode, CapturePlan, ProcessProbe, TargetBinding, WindowInfo};
use rustfall_client_core::protocol::{AxElement, DisplayInfo, Mode};
use rustfall_client_core::safety::Cancel;
use serde_json::{Value, json};

use crate::chrome::{Chrome, VIEWPORT, jpeg_size};
use crate::input::{Action, InputState};

pub const APP_NAME: &str = "Chromium";
pub const APP_BUNDLE: &str = "org.chromium.Chromium";
/// Names `open "..."` accepts for the browser itself.
const APP_NAMES: [&str; 5] = ["chromium", "chrome", "google chrome", "google chrome for testing", "browser"];
const AX_JS: &str = include_str!("ax.js");
pub const JPEG_QUALITY: u8 = 80;

/// The browser and what the input backend holds, shared by every seam.
pub struct Tab {
    pub chrome: Chrome,
    pub input: InputState,
    pub binding: TargetBinding,
    /// Every DevTools input call posted, for the run's record.
    pub posted: u64,
    /// Keep every distinct frame sent to the brain here (`NNNN.jpg`).
    pub frames_dir: Option<std::path::PathBuf>,
    frames_kept: u32,
    last_frame: Vec<u8>,
}

pub type Shared = Rc<RefCell<Tab>>;

impl Tab {
    pub fn new(chrome: Chrome) -> Shared {
        let binding = TargetBinding { pid: chrome.pid(), start_time: 1 };
        Rc::new(RefCell::new(Tab {
            chrome,
            input: InputState::default(),
            binding,
            posted: 0,
            frames_dir: None,
            frames_kept: 0,
            last_frame: Vec::new(),
        }))
    }

    fn display() -> DisplayInfo {
        DisplayInfo { id: 1, width_pt: VIEWPORT[0] as f64, height_pt: VIEWPORT[1] as f64, scale: 1.0, origin: [0.0, 0.0] }
    }

    /// Run the actions for input events, checking `cancel` before each.
    fn exec(&mut self, actions: Vec<Action>, cancel: &Cancel) -> Result<(), String> {
        for a in actions {
            cancel.check()?;
            match a {
                Action::Cdp { method, params } => {
                    self.chrome.cdp.call(method, params)?;
                    self.posted += 1;
                }
                Action::Sleep(ms) => cancel.sleep(Duration::from_millis(ms))?,
                Action::Navigate(url) => {
                    self.chrome.navigate(&url, Duration::from_secs(15))?;
                }
                Action::Reload => {
                    self.chrome.cdp.call("Page.reload", json!({}))?;
                    self.chrome.cdp.wait_loaded(Duration::from_secs(15));
                }
                Action::Back | Action::Forward => {
                    // The browser's own history, as its back button uses it; nothing at either end.
                    let h = self.chrome.cdp.call("Page.getNavigationHistory", json!({}))?;
                    let step = if a == Action::Back { -1 } else { 1 };
                    let to = h["currentIndex"].as_i64().unwrap_or(0) + step;
                    if let Some(entry) = usize::try_from(to).ok().and_then(|i| h["entries"].get(i)) {
                        self.chrome.cdp.call("Page.navigateToHistoryEntry", json!({ "entryId": entry["id"] }))?;
                        self.chrome.cdp.wait_loaded(Duration::from_secs(10));
                    }
                }
                Action::Omnibox(shown) => {
                    let (text, selected) = shown.map(|(t, s)| (json!(t), s)).unwrap_or((Value::Null, false));
                    self.chrome.cdp.eval(&format!("({OMNIBOX_JS})({text}, {selected})"))?;
                }
            }
        }
        Ok(())
    }

    /// The page's URL now.
    pub fn url(&mut self) -> String {
        self.chrome.cdp.eval("location.href").ok().and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default()
    }
}

/// Draws (or with `null` removes) the fake address bar over the page.
const OMNIBOX_JS: &str = r#"(text, selected) => {
  let d = document.getElementById('__rf_omnibox');
  if (text === null) { if (d) d.remove(); return; }
  if (!d) {
    d = document.createElement('div');
    d.id = '__rf_omnibox';
    d.style.cssText = 'position:fixed;top:10px;left:50%;transform:translateX(-50%);width:760px;z-index:2147483647;' +
      'background:#fff;border:2px solid #1a73e8;border-radius:24px;padding:10px 18px;font:15px -apple-system,Helvetica,Arial,sans-serif;' +
      'color:#202124;box-shadow:0 6px 20px rgba(0,0,0,.28);white-space:nowrap;overflow:hidden';
    document.documentElement.appendChild(d);
  }
  d.textContent = '';
  const t = document.createElement('span');
  t.textContent = text || 'Search or type web address';
  if (!text) t.style.color = '#80868b';
  if (selected && text) t.style.background = '#c3d9ff';
  const caret = document.createElement('span');
  caret.textContent = '|';
  caret.style.cssText = 'color:#1a73e8;margin-left:1px';
  d.append(t, caret);
}"#;

pub struct BrowserCapture(pub Shared);

impl Capture for BrowserCapture {
    fn displays(&self) -> Vec<DisplayInfo> {
        vec![Tab::display()]
    }
    fn display_bounds(&self, display: u32) -> Option<[f64; 4]> {
        (display == 1).then_some([0.0, 0.0, VIEWPORT[0] as f64, VIEWPORT[1] as f64])
    }
    fn windows(&self) -> Vec<WindowInfo> {
        let owner = self.0.borrow().binding;
        vec![WindowInfo { owner, rect: [0.0, 0.0, VIEWPORT[0] as f64, VIEWPORT[1] as f64], on_screen: true }]
    }
    fn grab(&mut self, _display: u32, plan: &CapturePlan) -> Result<Frame, String> {
        let mut tab = self.0.borrow_mut();
        let jpeg = tab.chrome.cdp.screenshot_jpeg(JPEG_QUALITY)?;
        let [width, height] = jpeg_size(&jpeg).ok_or("screenshot is not a JPEG")?;
        if [width, height] != VIEWPORT {
            return Err(format!("screenshot is {width}x{height}, not the {}x{} viewport", VIEWPORT[0], VIEWPORT[1]));
        }
        if jpeg != tab.last_frame {
            if let Some(dir) = tab.frames_dir.clone() {
                tab.frames_kept += 1;
                let _ = std::fs::write(dir.join(format!("{:04}.jpg", tab.frames_kept)), &jpeg);
            }
            tab.last_frame = jpeg.clone();
        }
        // The window fills the display: a Private-mode frame is all the browser's.
        let owner = plan.keep.is_some().then_some(tab.binding);
        Ok(Frame { jpeg, width, height, owner, change: Change::Unknown })
    }
}

/// What a handle holds: the id the page gave the element when it was listed.
#[derive(Debug, Clone, PartialEq)]
pub struct PageElement(pub String);

pub struct BrowserAx(pub Shared);

/// The page's elements as one window node holding them, rects in frame pixels.
pub fn tree_from(page: &Value, owner: TargetBinding) -> Vec<AxNode> {
    let s = |v: &Value| v.as_str().map(str::to_string).filter(|s| !s.is_empty());
    let children = page["nodes"]
        .as_array()
        .map(|nodes| {
            nodes
                .iter()
                .map(|n| {
                    let r = |i: usize| n["rect"][i].as_i64().unwrap_or(0);
                    AxNode {
                        role: s(&n["role"]).unwrap_or_else(|| "group".into()),
                        title: s(&n["title"]),
                        label: s(&n["label"]),
                        placeholder: s(&n["placeholder"]),
                        id: None,
                        value: if n["secure"] == true { None } else { s(&n["value"]) },
                        enabled: n["enabled"] != false,
                        secure: n["secure"] == true,
                        owner: Some(owner),
                        ax_role: s(&n["ax_role"]),
                        subrole: s(&n["subrole"]),
                        rect: [r(0), r(1), r(2), r(3)],
                        children: Vec::new(),
                        handle: s(&n["id"]).map(|id| ElementHandle::new(PageElement(id))),
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    vec![AxNode {
        role: "window".into(),
        title: s(&page["title"]),
        enabled: true,
        owner: Some(owner),
        ax_role: Some("AXWindow".into()),
        rect: [0, 0, VIEWPORT[0] as i64, VIEWPORT[1] as i64],
        children,
        ..Default::default()
    }]
}

/// Act on the element with `id`: press (click), focus, or insert text at
/// its caret. "stale" when the document changed or the element is gone.
const ACT_JS: &str = r#"(id, action) => {
  const el = window.__rf && window.__rf.els.get(id);
  if (!el || !el.isConnected) return 'stale';
  if (action === 'press') {
    if (el.focus) el.focus({ preventScroll: true });
    el.click();
  } else {
    el.focus({ preventScroll: true });
    if (action === 'insert' && document.activeElement !== el && !el.contains(document.activeElement)) return 'unfocusable';
  }
  return 'ok';
}"#;

impl Accessibility for BrowserAx {
    fn reads_frontmost(&self) -> bool {
        true
    }
    fn frontmost(&mut self) -> Option<Frontmost> {
        let binding = self.0.borrow().binding;
        Some(Frontmost { binding, name: APP_NAME.into(), bundle: Some(APP_BUNDLE.into()) })
    }
    fn tree(&mut self, target: TargetBinding, _region: [f64; 4], _frame: [u32; 2]) -> Result<Vec<AxNode>, String> {
        let mut tab = self.0.borrow_mut();
        if target != tab.binding {
            return Err("no_target_app".into());
        }
        let page = tab.chrome.cdp.eval(AX_JS)?;
        Ok(tree_from(&page, tab.binding))
    }
    fn act(
        &mut self,
        target: TargetBinding,
        _element: &AxElement,
        handle: &ElementHandle,
        action: &AxAction,
        cancel: &Cancel,
    ) -> Result<&'static str, String> {
        cancel.check()?;
        let mut tab = self.0.borrow_mut();
        if target != tab.binding {
            return Err("off_target_element".into());
        }
        let PageElement(id) = handle.get::<PageElement>().cloned().ok_or("stale_target")?;
        let verb = match action {
            AxAction::Press => "press",
            AxAction::Focus => "focus",
            AxAction::Insert(_) => "insert",
        };
        let r = tab.chrome.cdp.eval(&format!("({ACT_JS})({}, {})", json!(id), json!(verb)))?;
        match r.as_str() {
            Some("ok") => {}
            Some("stale") => return Err("stale_target".into()),
            Some(other) => return Err(format!("element_{other}")),
            None => return Err("stale_target".into()),
        }
        Ok(match action {
            AxAction::Press => "ax-press",
            AxAction::Focus => "ax-focus",
            AxAction::Insert(text) => {
                tab.chrome.cdp.call("Input.insertText", json!({ "text": text }))?;
                "ax-insert"
            }
        })
    }
    fn focused(&mut self, _target: Option<TargetBinding>) -> Option<[f64; 4]> {
        let js = "(() => { const e = document.activeElement; if (!e || e === document.body) return null; \
                  const r = e.getBoundingClientRect(); return [r.left, r.top, r.width, r.height]; })()";
        let v = self.0.borrow_mut().chrome.cdp.eval(js).ok()?;
        let a = v.as_array()?;
        Some([a.first()?.as_f64()?, a.get(1)?.as_f64()?, a.get(2)?.as_f64()?, a.get(3)?.as_f64()?])
    }
}

pub struct BrowserInput(pub Shared);

impl Input for BrowserInput {
    fn name(&self) -> &'static str {
        "cdp"
    }
    fn post(
        &mut self,
        events: &[PlannedEvent],
        mode: Mode,
        target: Option<TargetBinding>,
        cancel: &Cancel,
    ) -> Result<&'static str, String> {
        if matches!(mode, Mode::DryRun | Mode::Guide) {
            return Err("input refused in this mode".into());
        }
        let mut tab = self.0.borrow_mut();
        if target.is_some_and(|t| t != tab.binding) {
            return Err("no_target_app".into());
        }
        if events.iter().any(|e| matches!(e, PlannedEvent::KeyDown { .. })) {
            tab.input.url = tab.url();
        }
        for e in events {
            cancel.check()?;
            let actions = tab.input.map(e, Instant::now());
            tab.exec(actions, cancel)?;
        }
        Ok("cdp")
    }
    fn held(&self) -> Vec<String> {
        self.0.borrow().input.held()
    }
    fn release_all(&mut self) -> Vec<String> {
        let mut tab = self.0.borrow_mut();
        let (actions, names) = tab.input.release_all();
        let _ = tab.exec(actions, &Cancel::never());
        names
    }
}

pub struct BrowserOpener(pub Shared);

impl Opener for BrowserOpener {
    fn open(&mut self, name: &str, target: Option<TargetBinding>, how: OpenHow) -> Result<OpenKind, String> {
        let app = APP_NAMES.contains(&name.trim().to_lowercase().as_str());
        if app {
            return Ok(OpenKind::App);
        }
        let url = crate::web::web_address(name).ok_or("open_not_found")?;
        // The client contract: with a target app, no web address opens.
        if target.is_some() {
            return Err("off_target_app".into());
        }
        if how != OpenHow::Resolve {
            self.0.borrow_mut().chrome.navigate(&url, Duration::from_secs(15))?;
        }
        Ok(OpenKind::Web)
    }
}

pub struct BrowserProbe(pub TargetBinding);

impl ProcessProbe for BrowserProbe {
    fn start_time(&self, pid: u32) -> Option<u64> {
        (pid == self.0.pid).then_some(self.0.start_time)
    }
}

/// Every seam on `tab`.
pub fn backends(tab: &Shared) -> Backends {
    let binding = tab.borrow().binding;
    Backends {
        capture: Box::new(BrowserCapture(tab.clone())),
        ax: Box::new(BrowserAx(tab.clone())),
        input: Box::new(BrowserInput(tab.clone())),
        probe: Box::new(BrowserProbe(binding)),
        open: Box::new(BrowserOpener(tab.clone())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustfall_client_core::privacy::front_rows;

    #[test]
    fn page_nodes_become_a_window_of_listed_elements() {
        let owner = TargetBinding { pid: 9, start_time: 1 };
        let page = json!({"title": "Chat", "nodes": [
            {"id": "a:1", "role": "button", "ax_role": "AXButton", "title": "Send", "enabled": true, "rect": [10, 20, 60, 30]},
            {"id": "a:2", "role": "field", "ax_role": "AXTextField", "subrole": "AXSecureTextField", "label": "Password",
             "value": "hunter2", "secure": true, "enabled": true, "rect": [10, 60, 200, 30]},
            {"id": "a:3", "role": "field", "ax_role": "AXTextArea", "placeholder": "Message Priya", "value": "hi",
             "enabled": false, "rect": [10, 700, 600, 40]}
        ]});
        let tree = tree_from(&page, owner);
        assert_eq!(tree[0].children.len(), 3);
        let (rows, _) = front_rows(&tree, owner, [1280, 800]);
        let shown: Vec<_> = rows
            .iter()
            .map(|(e, h)| (e.title.clone().or(e.label.clone()), e.value.clone(), e.subrole.clone(), h.is_some()))
            .collect();
        assert_eq!(
            shown,
            [
                (Some("Send".into()), None, None, true),
                (Some("Password".into()), None, Some("AXSecureTextField".into()), true),
                (None, Some("hi".into()), None, true),
            ]
        );
        let h = rows[0].1.as_ref().unwrap();
        assert_eq!(h.get::<PageElement>(), Some(&PageElement("a:1".into())));
    }
}
