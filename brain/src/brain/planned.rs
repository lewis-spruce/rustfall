//! What the planner expects the screen to look like by the time each
//! streamed line runs.
//!
//! Lines are risk-assessed while the model is still writing, so earlier
//! lines have not run yet. This walks the lines of one turn in order and
//! tells the gate where the pointer will be, which element will have focus,
//! which keys will be held and which element a pixel click will land on.
//! Unknown stays unknown: anything that may move focus clears it, and a
//! pointer or element the table cannot place gives no hint.

use crate::commands::{Args, Command, Element};
use crate::elements::ElementTable;
use crate::safety::gate::{Hints, browser_after, focus_after, is_address_bar, is_browser_name};
use crate::safety::names;

#[derive(Debug, Default)]
pub struct Planned {
    pointer: Option<(i64, i64)>,
    focus: Option<Element>,
    held: Vec<String>,
    /// A browser is in front (or will be, by an earlier line of this turn).
    browser: bool,
    /// Plain text the lines typed since focus last moved.
    typed: String,
    /// Height of the frame the last table was read for, to tell the top of a
    /// browser window from its page.
    frame_h: std::cell::Cell<i64>,
}

fn geti(el: &Element, k: &str) -> i64 {
    el.get(k).and_then(serde_json::Value::as_i64).unwrap_or(0)
}

/// The smallest element of the table under a pixel (the same pick as `point`
/// snapping); `None` without a table or off every element.
fn element_at(table: Option<&ElementTable>, x: i64, y: i64) -> Option<Element> {
    table?
        .elements
        .iter()
        .filter(|(_, el)| {
            geti(el, "x") <= x && x < geti(el, "x") + geti(el, "w") && geti(el, "y") <= y && y < geti(el, "y") + geti(el, "h")
        })
        .min_by_key(|(n, el)| (geti(el, "w") * geti(el, "h"), *n))
        .map(|(_, el)| el.clone())
}

fn names_risky(el: &Element) -> bool {
    names::element_names(el).iter().any(|n| names::risky(n))
}

/// A field a click puts the caret in. A secure (password) field counts: focus
/// must land on it so the gate's sensitive-field rule sees what is typed next.
fn is_text_field(el: &Element) -> bool {
    matches!(names::element_role_raw(el).as_str(), "AXTextField" | "AXSearchField" | "AXTextArea" | "AXComboBox")
        || crate::safety::gate::is_secure(el)
}

fn center(el: &Element) -> (i64, i64) {
    (geti(el, "x") + geti(el, "w") / 2, geti(el, "y") + geti(el, "h") / 2)
}

impl Planned {
    /// A fresh turn: the pointer and focus are unknown until a line says.
    pub fn new() -> Self {
        Self::default()
    }

    /// A fresh turn, with the app in front known to be a browser or not.
    pub fn with_browser(browser: bool) -> Self {
        Planned { browser, ..Self::default() }
    }

    /// `with_browser` from an app name the client reported.
    pub fn in_app(app: Option<&str>) -> Self {
        Self::with_browser(app.is_some_and(is_browser_name))
    }

    /// What to tell the gate about `cmd`, given every earlier line of the turn.
    pub fn hints(&self, cmd: &Command, table: Option<&ElementTable>) -> Hints {
        if let Some(t) = table {
            self.frame_h.set(t.height);
        }
        let under = match &cmd.args {
            Args::Click { x, y, .. } => element_at(table, *x, *y),
            Args::Xy { x, y } if cmd.verb == "double" => element_at(table, *x, *y),
            // A drag presses at the start and lets go at the end, where a
            // button fires: the end counts, unless the start is the risky one.
            Args::Line { x1, y1, x2, y2 } => {
                let (start, end) = (element_at(table, *x1, *y1), element_at(table, *x2, *y2));
                match (start, end) {
                    (Some(s), e) if names_risky(&s) && !e.as_ref().is_some_and(names_risky) => Some(s),
                    (s, e) => e.or(s),
                }
            }
            Args::Key { key, .. } if key == "mouse" => self.pointer.and_then(|(x, y)| element_at(table, x, y)),
            _ => None,
        };
        Hints {
            under,
            focus: self.focus.clone(),
            held: self.held.clone(),
            typed: Some(self.typed.clone()).filter(|t| !t.is_empty()),
        }
    }

    /// The element a left click on text field `el` puts focus in. In a
    /// browser, a field at the top of the window that is not named for
    /// anything risky or sensitive is its address bar (Firefox-family bars
    /// are often unnamed): the gate then treats it as one.
    fn landed_on(&self, el: &Element) -> Element {
        let h = self.frame_h.get();
        let field = matches!(names::element_role_raw(el).as_str(), "AXTextField" | "AXComboBox" | "AXSearchField");
        let top = h > 0 && geti(el, "y") + geti(el, "h") / 2 < h * 15 / 100;
        let names = names::element_names(el);
        let plain = names.iter().all(|n| !names::risky(n) && !names::sensitive(n));
        if self.browser && field && top && plain && !crate::safety::gate::is_secure(el) && !is_address_bar(el) {
            return crate::instant::address_bar();
        }
        el.clone()
    }

    /// Keep what was typed since focus moved, as the gate's own buffer does.
    fn note_typed(&mut self, cmd: &Command) {
        const CARET: &[&str] = &["up", "down", "left", "right", "home", "end", "pageup", "pagedown", "shift"];
        match cmd.verb.as_str() {
            "type" => match cmd.text() {
                Some(t) if !t.chars().any(|c| c.is_control()) => self.typed.push_str(t),
                _ => self.typed.clear(),
            },
            "wait" | "note" | "say" | "inspect" | "task" | "done" | "hold" | "release" => {}
            "press" if cmd.keys().iter().all(|k| CARET.contains(&k.as_str())) => {}
            _ => self.typed.clear(),
        }
    }

    /// Apply `cmd` (which had `hints`) to the plan.
    pub fn advance(&mut self, cmd: &Command, hints: &Hints) {
        match &cmd.args {
            Args::Click { x, y, .. } | Args::Xy { x, y } | Args::Scroll { x, y, .. } => self.pointer = Some((*x, *y)),
            Args::Line { x2, y2, .. } => self.pointer = Some((*x2, *y2)),
            Args::Element { element, .. } if matches!(cmd.verb.as_str(), "el_press" | "el_point") => {
                self.pointer = Some(center(element));
            }
            _ => {}
        }
        // The point lane runs lines of its own, anywhere.
        if cmd.verb == "point" {
            self.pointer = None;
        }
        self.focus = match cmd.verb.as_str() {
            "point" => None,
            // A plain left click on a text field (secure ones too) puts
            // focus in it. A right click or a drag leaves focus unknown.
            "click" | "double" => match (&cmd.args, &hints.under) {
                (Args::Click { button, .. }, Some(el)) if button == "left" && is_text_field(el) => Some(self.landed_on(el)),
                (Args::Xy { .. }, Some(el)) if is_text_field(el) => Some(self.landed_on(el)),
                _ => None,
            },
            _ => focus_after(cmd, self.focus.as_ref(), self.browser),
        };
        self.note_typed(cmd);
        self.browser = browser_after(cmd, self.browser);
        if let Args::Key { key, button, .. } = &cmd.args {
            match cmd.verb.as_str() {
                "hold" => {
                    let k = if button.is_some() { "mouse".to_string() } else { key.clone() };
                    if !self.held.contains(&k) {
                        self.held.push(k);
                    }
                }
                "release" if key == "all" => self.held.clear(),
                "release" => {
                    let k = if button.is_some() { "mouse" } else { key.as_str() };
                    self.held.retain(|h| h != k);
                }
                _ => {}
            }
        }
    }
}
