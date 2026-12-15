//! Command -> list of OS input events. Pure, so dry-run and tests see exactly
//! what live mode would post.

use crate::act::keys::{flags_for, is_modifier, key_code};
use crate::act::mapping::Mapping;
use crate::commands::{Args, Command};
use crate::error::{Error, Result};
use crate::pyfmt::{char_len, py_repr, take_chars};

#[derive(Debug, Clone, PartialEq)]
pub struct OsEvent {
    /// mouse_move | mouse_down | mouse_up | mouse_drag | key_down | key_up |
    /// scroll | unicode | sleep
    pub kind: &'static str,
    pub x: Option<f64>,
    pub y: Option<f64>,
    pub button: String,
    pub click_state: i64,
    pub keycode: Option<u16>,
    pub key: Option<String>,
    pub flags: u64,
    pub text: Option<String>,
    pub dx: i64,
    pub dy: i64,
    pub ms: i64,
}

impl OsEvent {
    pub fn new(kind: &'static str) -> Self {
        OsEvent {
            kind,
            x: None,
            y: None,
            button: "left".into(),
            click_state: 1,
            keycode: None,
            key: None,
            flags: 0,
            text: None,
            dx: 0,
            dy: 0,
            ms: 0,
        }
    }
    fn at(kind: &'static str, x: f64, y: f64, flags: u64) -> Self {
        OsEvent { x: Some(x), y: Some(y), flags, ..OsEvent::new(kind) }
    }
    fn button(mut self, b: &str) -> Self {
        self.button = b.to_string();
        self
    }
    fn key_event(kind: &'static str, key: &str, flags: u64) -> Self {
        OsEvent { keycode: key_code(key), key: Some(key.to_string()), flags, ..OsEvent::new(kind) }
    }
    pub fn sleep(ms: i64) -> Self {
        OsEvent { ms, ..OsEvent::new("sleep") }
    }

    pub fn describe(&self) -> String {
        match self.kind {
            "mouse_move" | "mouse_down" | "mouse_up" | "mouse_drag" => {
                let extra = if self.kind != "mouse_move" { format!(" {}", self.button) } else { String::new() };
                let cs = if matches!(self.kind, "mouse_down" | "mouse_up") && self.click_state > 1 {
                    format!(" n={}", self.click_state)
                } else {
                    String::new()
                };
                let fl = if self.flags != 0 { format!(" flags=0x{:x}", self.flags) } else { String::new() };
                let where_ = match (self.x, self.y) {
                    (Some(x), Some(y)) => format!("{x:.1},{y:.1}"),
                    _ => "cursor".into(),
                };
                format!("{}({where_}){extra}{cs}{fl}", self.kind)
            }
            "key_down" | "key_up" => {
                let fl = if self.flags != 0 { format!(" flags=0x{:x}", self.flags) } else { String::new() };
                format!("{}({}=0x{:02x}){fl}", self.kind, self.key.as_deref().unwrap_or("None"), self.keycode.unwrap_or(0))
            }
            "scroll" => {
                format!("scroll({:.1},{:.1} dx={} dy={})", self.x.unwrap_or(0.0), self.y.unwrap_or(0.0), self.dx, self.dy)
            }
            "unicode" => {
                let t = self.text.as_deref().unwrap_or("");
                let more = if char_len(t) > 40 { "..." } else { "" };
                format!("unicode({}{more})", py_repr(take_chars(t, 40)))
            }
            "sleep" => format!("sleep({}ms)", self.ms),
            other => other.to_string(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct HeldState {
    /// in press order
    pub keys: Vec<String>,
    pub button: Option<String>,
}

impl HeldState {
    pub fn modifiers(&self) -> Vec<&str> {
        self.keys.iter().map(String::as_str).filter(|k| is_modifier(k)).collect()
    }

    pub fn flags(&self) -> u64 {
        flags_for(self.modifiers())
    }

    pub fn describe(&self) -> String {
        let mut parts: Vec<String> = self.keys.clone();
        if let Some(b) = &self.button {
            parts.push(format!("mouse:{b}"));
        }
        if parts.is_empty() { "none".into() } else { parts.join(", ") }
    }
}

/// Pixels per scroll "line" in the screenshot space the model sees.
pub const SCROLL_PX_PER_LINE: i64 = 40;
/// CGEventKeyboardSetUnicodeString handles up to 20 UTF-16 units
pub const TYPE_CHUNK: usize = 20;

/// Split text into pieces of at most `max` UTF-16 units, never inside a
/// character (an emoji outside the BMP is 2 units).
pub fn utf16_chunks(text: &str, max: usize) -> Vec<String> {
    let mut out = Vec::new();
    let (mut cur, mut units) = (String::new(), 0);
    for c in text.chars() {
        let n = c.len_utf16();
        if units + n > max && !cur.is_empty() {
            out.push(std::mem::take(&mut cur));
            units = 0;
        }
        cur.push(c);
        units += n;
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn wheel_lines(d: i64) -> i64 {
    if d == 0 {
        return 0;
    }
    let mut lines = -crate::pyfmt::py_round_int(d as f64 / SCROLL_PX_PER_LINE as f64);
    if lines == 0 {
        lines = if d > 0 { -1 } else { 1 };
    }
    lines
}

/// Translate one command. Mutates `held` for hold/release.
pub fn plan_events(cmd: &Command, mapping: Option<&Mapping>, held: &mut HeldState) -> Result<Vec<OsEvent>> {
    let f = held.flags();
    let v = cmd.verb.as_str();
    let need_map = || mapping.ok_or_else(|| Error::value("pointer command without a frame mapping"));
    match (v, &cmd.args) {
        ("move", Args::Xy { x, y }) => {
            let (x, y) = need_map()?.to_global(*x as f64, *y as f64);
            if let Some(b) = &held.button {
                // moving with a held button is a drag
                return Ok(vec![OsEvent::at("mouse_drag", x, y, f).button(b)]);
            }
            Ok(vec![OsEvent::at("mouse_move", x, y, f)])
        }
        ("click", Args::Click { .. }) | ("double", Args::Xy { .. }) => {
            let (px, py, button, count) = match &cmd.args {
                Args::Click { x, y, button, count } => (*x, *y, button.clone(), *count),
                Args::Xy { x, y } => (*x, *y, "left".to_string(), 2),
                _ => unreachable!(),
            };
            let (x, y) = need_map()?.to_global(px as f64, py as f64);
            let mut evs = vec![OsEvent::at("mouse_move", x, y, f)];
            for n in 1..=count {
                evs.push(OsEvent { click_state: n, ..OsEvent::at("mouse_down", x, y, f).button(&button) });
                evs.push(OsEvent { click_state: n, ..OsEvent::at("mouse_up", x, y, f).button(&button) });
            }
            Ok(evs)
        }
        ("drag", Args::Line { x1, y1, x2, y2 }) => {
            let m = need_map()?;
            let (x1, y1) = m.to_global(*x1 as f64, *y1 as f64);
            let (x2, y2) = m.to_global(*x2 as f64, *y2 as f64);
            let mut evs = vec![OsEvent::at("mouse_move", x1, y1, f), OsEvent::at("mouse_down", x1, y1, f), OsEvent::sleep(50)];
            let steps = 8.0;
            for i in 1..=8 {
                let i = i as f64;
                evs.push(OsEvent::at("mouse_drag", x1 + (x2 - x1) * i / steps, y1 + (y2 - y1) * i / steps, f));
                evs.push(OsEvent::sleep(12));
            }
            evs.push(OsEvent::at("mouse_up", x2, y2, f));
            Ok(evs)
        }
        ("scroll", Args::Scroll { x, y, dx, dy }) => {
            let (gx, gy) = need_map()?.to_global(*x as f64, *y as f64);
            // Model gives pixel deltas in screenshot space (positive dy =
            // scroll down). CGEvent line units: negative = down.
            let lines_y = wheel_lines(*dy);
            let lines_x = wheel_lines(*dx);
            Ok(vec![
                OsEvent::at("mouse_move", gx, gy, f),
                OsEvent { dx: lines_x, dy: lines_y, ..OsEvent::at("scroll", gx, gy, f) },
            ])
        }
        ("type", Args::Text { text }) => Ok(utf16_chunks(text, TYPE_CHUNK)
            .into_iter()
            .map(|c| OsEvent { text: Some(c), flags: f, ..OsEvent::new("unicode") })
            .collect()),
        ("press", Args::Keys { keys }) => {
            let mods: Vec<&str> = keys.iter().map(String::as_str).filter(|k| is_modifier(k)).collect();
            let mains: Vec<&str> = keys.iter().map(String::as_str).filter(|k| !is_modifier(k)).collect();
            let flags = f | flags_for(mods.iter().copied());
            let mut evs = Vec::new();
            let mut acc = f;
            for m in &mods {
                acc |= flags_for([*m]);
                evs.push(OsEvent::key_event("key_down", m, acc));
            }
            for k in &mains {
                evs.push(OsEvent::key_event("key_down", k, flags));
                evs.push(OsEvent::key_event("key_up", k, flags));
            }
            for m in mods.iter().rev() {
                acc &= !flags_for([*m]) | f;
                evs.push(OsEvent::key_event("key_up", m, acc));
            }
            Ok(evs)
        }
        ("hold", Args::Key { key, button, .. }) if key == "mouse" => {
            if held.button.is_some() {
                return Ok(vec![]);
            }
            let b = button.clone().unwrap_or_else(|| "left".into());
            held.button = Some(b.clone());
            Ok(vec![OsEvent { flags: f, ..OsEvent::new("mouse_down").button(&b) }])
        }
        ("release", Args::Key { key, .. }) if key == "mouse" => {
            let Some(b) = held.button.take() else { return Ok(vec![]) };
            Ok(vec![OsEvent { flags: f, ..OsEvent::new("mouse_up").button(&b) }])
        }
        ("hold", Args::Key { key, .. }) => {
            if held.keys.contains(key) {
                return Ok(vec![]);
            }
            held.keys.push(key.clone());
            Ok(vec![OsEvent::key_event("key_down", key, held.flags())])
        }
        ("release", Args::Key { key, .. }) => {
            if key == "all" {
                return Ok(release_all(held));
            }
            let Some(pos) = held.keys.iter().position(|k| k == key) else { return Ok(vec![]) };
            held.keys.remove(pos);
            Ok(vec![OsEvent::key_event("key_up", key, held.flags())])
        }
        ("wait", Args::Wait { ms }) => Ok(vec![OsEvent::sleep(*ms)]),
        ("move" | "click" | "double" | "scroll" | "drag", _) => Err(Error::value("pointer command without a frame mapping")),
        _ => Ok(vec![]), // say, done, note, task, inspect: no OS input
    }
}

pub fn release_all(held: &mut HeldState) -> Vec<OsEvent> {
    let mut evs = Vec::new();
    if let Some(b) = held.button.take() {
        evs.push(OsEvent::new("mouse_up").button(&b));
    }
    while let Some(k) = held.keys.pop() {
        let flags = held.flags();
        evs.push(OsEvent::key_event("key_up", &k, flags));
    }
    evs
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Chunks are counted in UTF-16 units (the CGEvent limit), not chars.
    #[test]
    fn type_chunks_count_utf16_units() {
        let ascii = "a".repeat(45);
        assert_eq!(utf16_chunks(&ascii, TYPE_CHUNK).iter().map(|c| c.len()).collect::<Vec<_>>(), [20, 20, 5]);
        let emoji = "😀".repeat(15); // 2 units each
        let chunks = utf16_chunks(&emoji, TYPE_CHUNK);
        assert_eq!(chunks.iter().map(|c| c.encode_utf16().count()).collect::<Vec<_>>(), [20, 10]);
        assert_eq!(chunks.concat(), emoji);
        let odd = format!("{}😀", "a".repeat(19)); // the pair would straddle the limit
        assert_eq!(utf16_chunks(&odd, TYPE_CHUNK), ["a".repeat(19), "😀".to_string()]);
        assert!(utf16_chunks("", TYPE_CHUNK).is_empty());
    }
}
