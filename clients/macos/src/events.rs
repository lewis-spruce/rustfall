//! The core's OS-neutral planned events to macOS input events. Pure: ported
//! from `FreefallCore/EventPlan.swift` (`OSEvent`, `HeldState`) and the
//! held-input tracking of `Executor.swift`.
//!
//! The core plans `mouse_move x y`, `mouse_down`, `key_down cmd` and so on.
//! macOS needs more on each event: the point on button and scroll events,
//! the click count (a double click is two downs with click state 1 and 2), a
//! drag type while a button is held, the modifier flags held at that moment,
//! Unicode text in chunks of at most 20 UTF-16 units (the limit of
//! `CGEventKeyboardSetUnicodeString`), and scroll distances in line units.

use std::fmt;

use rustfall_client_core::lines::Button;
use rustfall_client_core::plan::PlannedEvent;

use crate::keys;

/// Pixels of the frame per scroll line (`act/events.py`).
pub use rustfall_client_core::plan::SCROLL_PX_PER_LINE;
/// `CGEventKeyboardSetUnicodeString` takes up to 20 UTF-16 units.
pub const TYPE_CHUNK: usize = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    MouseMove,
    MouseDown,
    MouseUp,
    MouseDrag,
    KeyDown,
    KeyUp,
    Scroll,
    Unicode,
    Sleep,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::MouseMove => "mouse_move",
            Kind::MouseDown => "mouse_down",
            Kind::MouseUp => "mouse_up",
            Kind::MouseDrag => "mouse_drag",
            Kind::KeyDown => "key_down",
            Kind::KeyUp => "key_up",
            Kind::Scroll => "scroll",
            Kind::Unicode => "unicode",
            Kind::Sleep => "sleep",
        }
    }
}

pub fn button_name(b: Button) -> &'static str {
    match b {
        Button::Left => "left",
        Button::Right => "right",
        Button::Middle => "middle",
    }
}

/// One macOS input event, ready for `CGEvent`. Points are Quartz global points.
#[derive(Debug, Clone, PartialEq)]
pub struct OsEvent {
    pub kind: Kind,
    pub x: Option<f64>,
    pub y: Option<f64>,
    pub button: Button,
    pub click_state: i64,
    /// Canonical key name (`keys::normalize`).
    pub key: Option<String>,
    pub flags: u64,
    pub text: Option<String>,
    /// Scroll lines: CGEvent line units, negative = down / right.
    pub dx: i32,
    pub dy: i32,
    pub ms: u64,
}

impl OsEvent {
    pub fn new(kind: Kind) -> Self {
        OsEvent {
            kind,
            x: None,
            y: None,
            button: Button::Left,
            click_state: 1,
            key: None,
            flags: 0,
            text: None,
            dx: 0,
            dy: 0,
            ms: 0,
        }
    }
    fn at(mut self, p: Option<(f64, f64)>) -> Self {
        if let Some((x, y)) = p {
            self.x = Some(x);
            self.y = Some(y);
        }
        self
    }
    pub fn point(&self) -> Option<(f64, f64)> {
        self.x.zip(self.y)
    }
    /// The ANSI key code of `key` (named keys keep this code on every layout).
    pub fn key_code(&self) -> Option<u16> {
        self.key.as_deref().and_then(keys::code)
    }
}

impl fmt::Display for OsEvent {
    /// Same text as `OSEvent.describe` in the Swift client.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let fl = if self.flags != 0 {
            format!(" flags=0x{:x}", self.flags)
        } else {
            String::new()
        };
        match self.kind {
            Kind::MouseMove | Kind::MouseDown | Kind::MouseUp | Kind::MouseDrag => {
                let at = match self.point() {
                    Some((x, y)) => format!("{x:.1},{y:.1}"),
                    None => "cursor".into(),
                };
                let btn = if self.kind == Kind::MouseMove {
                    String::new()
                } else {
                    format!(" {}", button_name(self.button))
                };
                let n = if matches!(self.kind, Kind::MouseDown | Kind::MouseUp)
                    && self.click_state > 1
                {
                    format!(" n={}", self.click_state)
                } else {
                    String::new()
                };
                write!(f, "{}({at}){btn}{n}{fl}", self.kind.as_str())
            }
            Kind::KeyDown | Kind::KeyUp => {
                write!(
                    f,
                    "{}({}=0x{:02x}){fl}",
                    self.kind.as_str(),
                    self.key.as_deref().unwrap_or("?"),
                    self.key_code().unwrap_or(0)
                )
            }
            Kind::Scroll => {
                write!(
                    f,
                    "scroll({:.1},{:.1} dx={} dy={})",
                    self.x.unwrap_or(0.0),
                    self.y.unwrap_or(0.0),
                    self.dx,
                    self.dy
                )
            }
            Kind::Unicode => {
                let t = self.text.as_deref().unwrap_or("");
                let head: String = t.chars().take(40).collect();
                write!(
                    f,
                    "unicode(\"{head}{}\")",
                    if t.chars().count() > 40 { "..." } else { "" }
                )
            }
            Kind::Sleep => write!(f, "sleep({}ms)", self.ms),
        }
    }
}

/// Keys and the mouse button the agent holds, in press order.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct HeldState {
    pub keys: Vec<String>,
    pub button: Option<Button>,
    /// Where the last pointer event went (button events without a move act here).
    pub last_point: Option<(f64, f64)>,
}

impl HeldState {
    pub fn modifiers(&self) -> impl Iterator<Item = &str> {
        self.keys
            .iter()
            .map(String::as_str)
            .filter(|k| keys::is_modifier(k))
    }
    pub fn flags(&self) -> u64 {
        keys::flags(self.modifiers())
    }
    pub fn is_empty(&self) -> bool {
        self.keys.is_empty() && self.button.is_none()
    }
    /// Names for `computer.input.nack.released`, e.g. ["shift", "mouse_left"].
    pub fn names(&self) -> Vec<String> {
        let mut out = self.keys.clone();
        if let Some(b) = self.button {
            out.push(format!("mouse_{}", button_name(b)));
        }
        out
    }
    /// Track one event that was actually posted.
    pub fn record(&mut self, e: &OsEvent) {
        match e.kind {
            Kind::KeyDown => {
                if let Some(k) = &e.key
                    && !self.keys.contains(k)
                {
                    self.keys.push(k.clone());
                }
            }
            Kind::KeyUp => self.keys.retain(|k| Some(k) != e.key.as_ref()),
            Kind::MouseDown => self.button = Some(e.button),
            Kind::MouseUp => self.button = None,
            _ => {}
        }
        if let Some(p) = e.point() {
            self.last_point = Some(p);
        }
    }
}

/// Release everything held: the mouse button first, then keys in reverse
/// press order. Clears `held`.
pub fn release_all(held: &mut HeldState) -> Vec<OsEvent> {
    let mut out = Vec::new();
    if let Some(b) = held.button.take() {
        let mut e = OsEvent::new(Kind::MouseUp).at(held.last_point);
        e.button = b;
        out.push(e);
    }
    while let Some(k) = held.keys.pop() {
        let mut e = OsEvent::new(Kind::KeyUp);
        e.key = Some(k);
        e.flags = held.flags();
        out.push(e);
    }
    out
}

/// Scroll pixels (positive = down the page) to CGEvent lines (negative = down),
/// the core's [`rustfall_client_core::plan::scroll_lines`] in CGEvent's range.
pub fn scroll_lines(d: i64) -> i32 {
    rustfall_client_core::plan::scroll_lines(d).clamp(i32::MIN as i64, i32::MAX as i64) as i32
}

/// Text in chunks of at most `TYPE_CHUNK` UTF-16 units, never splitting a character.
pub fn chunks(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut chunk = String::new();
    let mut units = 0;
    for ch in text.chars() {
        let u = ch.len_utf16();
        if units + u > TYPE_CHUNK {
            out.push(std::mem::take(&mut chunk));
            units = 0;
        }
        chunk.push(ch);
        units += u;
    }
    if !chunk.is_empty() {
        out.push(chunk);
    }
    out
}

/// One command's planned events to macOS events, given what the agent holds
/// now. `held` is not changed: the poster records what it really posted.
///
/// A lone `key_down` of a key already held (`hold shift` twice) and a lone
/// `key_up` of a key not held plan nothing, like the Swift planner; `key_up
/// all` (`release all`) releases everything.
pub fn to_os(events: &[PlannedEvent], held: &HeldState) -> Result<Vec<OsEvent>, String> {
    let mut sim = held.clone();
    let mut out = Vec::new();
    let mut point = held.last_point;
    let mut clicks: Option<(Button, (f64, f64), i64)> = None;
    let lone = events.len() == 1;
    for e in events {
        let ev = match e {
            PlannedEvent::MouseMove { x, y } => {
                point = Some((*x, *y));
                match sim.button {
                    Some(b) => {
                        let mut ev = OsEvent::new(Kind::MouseDrag).at(point);
                        ev.button = b;
                        ev
                    }
                    None => OsEvent::new(Kind::MouseMove).at(point),
                }
            }
            PlannedEvent::MouseDown { button } => {
                let n = match (clicks, point) {
                    (Some((b, p, n)), Some(q)) if b == *button && p == q => n + 1,
                    _ => 1,
                };
                if let Some(p) = point {
                    clicks = Some((*button, p, n));
                }
                let mut ev = OsEvent::new(Kind::MouseDown).at(point);
                ev.button = *button;
                ev.click_state = n;
                ev
            }
            PlannedEvent::MouseUp { button } => {
                let mut ev = OsEvent::new(Kind::MouseUp).at(point);
                ev.button = *button;
                ev.click_state = clicks
                    .filter(|(b, _, _)| b == button)
                    .map_or(1, |(_, _, n)| n);
                ev
            }
            PlannedEvent::Scroll { dx, dy } => {
                let mut ev = OsEvent::new(Kind::Scroll).at(point);
                ev.dx = scroll_lines(*dx);
                ev.dy = scroll_lines(*dy);
                ev
            }
            PlannedEvent::KeyDown { key } | PlannedEvent::KeyUp { key } => {
                let down = matches!(e, PlannedEvent::KeyDown { .. });
                if !down && key == "all" {
                    out.extend(release_all(&mut sim));
                    continue;
                }
                let k = keys::normalize(key)
                    .ok_or_else(|| format!("bad_command: unknown key {key}"))?;
                let held_now = sim.keys.contains(&k);
                if lone && down == held_now {
                    continue;
                }
                let mut ev = OsEvent::new(if down { Kind::KeyDown } else { Kind::KeyUp });
                ev.key = Some(k);
                // Modifier down: flags include it; modifier up: without it.
                sim.record(&ev);
                ev.flags = sim.flags();
                out.push(ev);
                continue;
            }
            PlannedEvent::Unicode { text } => {
                for c in chunks(text) {
                    let mut ev = OsEvent::new(Kind::Unicode);
                    ev.text = Some(c);
                    ev.flags = sim.flags();
                    out.push(ev);
                }
                continue;
            }
            PlannedEvent::Sleep { ms } => {
                let mut ev = OsEvent::new(Kind::Sleep);
                ev.ms = *ms;
                ev
            }
        };
        let mut ev = ev;
        ev.flags = sim.flags();
        sim.record(&ev);
        out.push(ev);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustfall_client_core::lines::parse;
    use rustfall_client_core::plan::{Mapping, plan_held};

    const MAP: Mapping = Mapping {
        region: [0.0, 0.0, 1512.0, 982.0],
        frame: [1512, 982],
    };

    /// Plan `line` as the session does, with what is held now.
    fn os(line: &str, held: &HeldState) -> Vec<OsEvent> {
        to_os(
            &plan_held(&parse(line).unwrap(), &MAP, &held.names()).unwrap(),
            held,
        )
        .unwrap()
    }

    fn kinds(e: &[OsEvent]) -> Vec<Kind> {
        e.iter().map(|e| e.kind).collect()
    }

    #[test]
    fn click_and_double_carry_points_and_click_states() {
        let held = HeldState::default();
        let c = os("click 10 20", &held);
        assert_eq!(kinds(&c), [Kind::MouseMove, Kind::MouseDown, Kind::MouseUp]);
        assert_eq!(c[1].x, Some(10.5));
        assert_eq!(c[2].point(), Some((10.5, 20.5)));
        let d = os("double 10 20", &held);
        let downs: Vec<i64> = d
            .iter()
            .filter(|e| e.kind == Kind::MouseDown)
            .map(|e| e.click_state)
            .collect();
        assert_eq!(downs, [1, 2]);
        let t = os("click 10 20 right x3", &held);
        assert_eq!(t.last().unwrap().click_state, 3);
        assert_eq!(t.last().unwrap().button, Button::Right);
    }

    #[test]
    fn press_with_a_held_modifier_carries_the_flags() {
        // `hold shift`, then `press cmd+t`: the Swift planner's exact output.
        let mut held = HeldState::default();
        for e in os("hold shift", &held) {
            held.record(&e);
        }
        assert_eq!(held.flags(), 0x0002_0000);
        assert!(os("hold shift", &held).is_empty(), "already held");
        let evs: Vec<String> = os("press cmd+t", &held)
            .iter()
            .map(ToString::to_string)
            .collect();
        assert_eq!(
            evs,
            [
                "key_down(cmd=0x37) flags=0x120000",
                "key_down(t=0x11) flags=0x120000",
                "key_up(t=0x11) flags=0x120000",
                "key_up(cmd=0x37) flags=0x20000",
            ]
        );
        assert!(os("release cmd", &held).is_empty(), "not held");
        let rel = os("release all", &held);
        assert_eq!(rel.len(), 1);
        assert_eq!(rel[0].key.as_deref(), Some("shift"));
    }

    #[test]
    fn aliases_resolve_and_unknown_keys_are_refused() {
        let e = os("press ctrl+enter", &HeldState::default());
        assert_eq!(e[0].key.as_deref(), Some("control"));
        assert_eq!(e[1].key.as_deref(), Some("return"));
        assert!(
            to_os(
                &[PlannedEvent::KeyDown {
                    key: "hyper".into()
                }],
                &HeldState::default()
            )
            .is_err()
        );
    }

    #[test]
    fn a_held_button_makes_moves_drags_and_release_all_lets_go_first() {
        let mut held = HeldState::default();
        let drag = os("drag 10 10 50 50", &held);
        assert_eq!(
            kinds(&drag),
            [
                Kind::MouseMove,
                Kind::MouseDown,
                Kind::MouseDrag,
                Kind::MouseUp
            ]
        );
        assert_eq!(drag[3].point(), Some((50.5, 50.5)));
        held.button = Some(Button::Left);
        held.keys.push("cmd".into());
        assert_eq!(os("move 5 5", &held)[0].kind, Kind::MouseDrag);
        assert_eq!(held.names(), ["cmd", "mouse_left"]);
        let rel = release_all(&mut held);
        assert_eq!(kinds(&rel), [Kind::MouseUp, Kind::KeyUp]);
        assert!(held.is_empty());
    }

    #[test]
    fn typing_chunks_at_twenty_utf16_units() {
        let e = os(
            &format!("type \"{}\"", "a".repeat(45)),
            &HeldState::default(),
        );
        assert_eq!(
            e.iter()
                .map(|e| e.text.as_ref().unwrap().len())
                .collect::<Vec<_>>(),
            [20, 20, 5]
        );
        // Emoji are two UTF-16 units and are never split.
        let e = os(
            &format!("type \"{}\"", "\u{1F600}".repeat(11)),
            &HeldState::default(),
        );
        let units: Vec<usize> = e
            .iter()
            .map(|e| e.text.as_ref().unwrap().encode_utf16().count())
            .collect();
        assert_eq!(units, [20, 2]);
    }

    #[test]
    fn scroll_pixels_become_lines_with_cg_direction() {
        let e = os("scroll 5 5 0 120", &HeldState::default());
        assert_eq!((e[1].dx, e[1].dy), (0, -3));
        assert_eq!(e[1].point(), Some((5.5, 5.5)));
        assert_eq!(os("scroll 5 5 0 -5", &HeldState::default())[1].dy, 1);
        assert_eq!(scroll_lines(i64::MAX), i32::MIN);
    }
}
