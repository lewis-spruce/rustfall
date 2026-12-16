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
use crate::safety::gate::{Hints, focus_after};
use crate::safety::names;

#[derive(Debug, Default)]
pub struct Planned {
    pointer: Option<(i64, i64)>,
    focus: Option<Element>,
    held: Vec<String>,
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

fn is_text_field(el: &Element) -> bool {
    let role = names::element_role_raw(el);
    let secure = format!("{role} {}", el.get("subrole").and_then(|v| v.as_str()).unwrap_or("")).to_lowercase().contains("secure");
    matches!(role.as_str(), "AXTextField" | "AXSearchField" | "AXTextArea" | "AXComboBox") && !secure
}

fn center(el: &Element) -> (i64, i64) {
    (geti(el, "x") + geti(el, "w") / 2, geti(el, "y") + geti(el, "h") / 2)
}

impl Planned {
    /// A fresh turn: the pointer and focus are unknown until a line says.
    pub fn new() -> Self {
        Self::default()
    }

    /// What to tell the gate about `cmd`, given every earlier line of the turn.
    pub fn hints(&self, cmd: &Command, table: Option<&ElementTable>) -> Hints {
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
        Hints { under, focus: self.focus.clone(), held: self.held.clone() }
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
            // A plain left click on a named text field puts focus in it. A
            // field the click may not reach (secure, unnamed, a right click
            // or a drag) leaves focus unknown, as in the gate.
            "click" | "double" => match (&cmd.args, &hints.under) {
                (Args::Click { button, .. }, Some(el)) if button == "left" && is_text_field(el) => Some(el.clone()),
                (Args::Xy { .. }, Some(el)) if is_text_field(el) => Some(el.clone()),
                _ => None,
            },
            _ => focus_after(cmd, self.focus.as_ref()),
        };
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
