//! Planned input events to DevTools input, as a pure state machine.
//!
//! [`InputState::map`] turns one [`PlannedEvent`] into [`Action`]s: DevTools
//! calls (`Input.dispatchMouseEvent`, `Input.dispatchKeyEvent`,
//! `Input.insertText`) plus the few things a browser window does itself.
//! Headless Chromium has no window chrome, so the harness plays it:
//!
//! - cmd+l and cmd+t open a fake address bar drawn over the page. Typing
//!   goes into it, Return loads what it holds (a web address, a loopback URL
//!   or a search), Esc or a click on the page closes it.
//! - cmd+r reloads, cmd+[ and cmd+] go back and forward; cmd+w, cmd+q,
//!   cmd+n and cmd+m do nothing (there is one tab and it stays).
//! - Other combos are key events with the modifiers held; macOS text
//!   editing combos (cmd+a, option+delete, ...) also carry Chromium's
//!   editing commands, as a Mac's menu bar would run them.
//!
//! Typed text goes a key at a time (keyDown with text, keyUp), so pages
//! that listen for keys see typing; characters with no US key are inserted.

use std::time::{Duration, Instant};

use rustfall_client_core::lines::Button;
use rustfall_client_core::plan::PlannedEvent;
use serde_json::{Value, json};

use crate::keys::{self, KeyDef, META};

/// What the backend does for one event.
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    Cdp {
        method: &'static str,
        params: Value,
    },
    Sleep(u64),
    /// Load a URL in the page and wait for it.
    Navigate(String),
    Reload,
    Back,
    Forward,
    /// Show the address bar holding this text (selected or not), or hide it.
    Omnibox(Option<(String, bool)>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Omnibox {
    pub text: String,
    /// The whole text is selected: typing replaces it.
    pub selected: bool,
}

/// What the keyboard and mouse hold, and where the pointer is.
#[derive(Debug, Default)]
pub struct InputState {
    pub pos: (f64, f64),
    pub buttons: Vec<Button>,
    pub mods: u32,
    /// Keys held, as the session named them, in press order.
    pub keys: Vec<String>,
    /// Keys whose press the harness handled itself: their release is not sent.
    swallowed: Vec<String>,
    last_press: Option<(Instant, (f64, f64), u32)>,
    click_count: u32,
    pub omnibox: Option<Omnibox>,
    /// The page's URL, for the address bar to start from.
    pub url: String,
}

fn button_name(b: Button) -> &'static str {
    match b {
        Button::Left => "left",
        Button::Right => "right",
        Button::Middle => "middle",
    }
}

fn button_bit(b: Button) -> u32 {
    match b {
        Button::Left => 1,
        Button::Right => 2,
        Button::Middle => 4,
    }
}

/// Held-input names as `computer.input.nack.released` spells them.
pub fn held_name(b: Button) -> &'static str {
    match b {
        Button::Left => "mouse_left",
        Button::Right => "mouse_right",
        Button::Middle => "mouse_middle",
    }
}

const DOUBLE_CLICK: Duration = Duration::from_millis(500);

impl InputState {
    fn bits(&self) -> u32 {
        self.buttons.iter().map(|b| button_bit(*b)).sum()
    }

    fn mouse(&self, kind: &str, extra: Value) -> Action {
        let mut p = json!({ "type": kind, "x": self.pos.0, "y": self.pos.1, "modifiers": self.mods, "buttons": self.bits() });
        if let (Value::Object(p), Value::Object(e)) = (&mut p, extra) {
            p.extend(e);
        }
        Action::Cdp { method: "Input.dispatchMouseEvent", params: p }
    }

    fn key(&self, kind: &str, d: &KeyDef, mods: u32, text: bool, commands: &[&str]) -> Action {
        let mut p = json!({
            "type": kind, "key": d.key, "code": d.code, "modifiers": mods,
            "windowsVirtualKeyCode": d.key_code,
        });
        if text && let Some(t) = &d.text {
            p["text"] = json!(t);
            p["unmodifiedText"] = json!(t);
        }
        if !commands.is_empty() {
            p["commands"] = json!(commands);
        }
        if d.code.ends_with("Left") && keys::modifier(&keys::normalize(&d.key)).is_some() || d.key == "Meta" {
            p["location"] = json!(1);
        }
        Action::Cdp { method: "Input.dispatchKeyEvent", params: p }
    }

    /// Press and release one key with the modifiers held now.
    fn tap(&self, d: &KeyDef, mods: u32) -> Vec<Action> {
        let text = mods & (keys::META | keys::CTRL | keys::ALT) == 0;
        vec![
            self.key(if text && d.text.is_some() { "keyDown" } else { "rawKeyDown" }, d, mods, text, &[]),
            self.key("keyUp", d, mods, false, &[]),
        ]
    }

    fn omnibox_shown(&self) -> Action {
        Action::Omnibox(self.omnibox.as_ref().map(|o| (o.text.clone(), o.selected)))
    }

    /// The DevTools actions for one event.
    pub fn map(&mut self, e: &PlannedEvent, now: Instant) -> Vec<Action> {
        match e {
            PlannedEvent::Sleep { ms } => vec![Action::Sleep(*ms)],
            PlannedEvent::MouseMove { x, y } => {
                let (x0, y0) = self.pos;
                // A drag moves in steps, so pages that track the pointer see it travel.
                let steps = if self.buttons.is_empty() { 1 } else { 8 };
                (1..=steps)
                    .map(|i| {
                        let f = i as f64 / steps as f64;
                        self.pos = (x0 + (x - x0) * f, y0 + (y - y0) * f);
                        self.mouse("mouseMoved", json!({}))
                    })
                    .collect()
            }
            PlannedEvent::MouseDown { button } => {
                let mut out = Vec::new();
                if self.omnibox.take().is_some() {
                    out.push(Action::Omnibox(None));
                }
                let near = |p: (f64, f64)| (p.0 - self.pos.0).abs() < 5.0 && (p.1 - self.pos.1).abs() < 5.0;
                self.click_count = match self.last_press {
                    Some((t, p, n)) if now.duration_since(t) < DOUBLE_CLICK && near(p) => n + 1,
                    _ => 1,
                };
                self.last_press = Some((now, self.pos, self.click_count));
                if !self.buttons.contains(button) {
                    self.buttons.push(*button);
                }
                out.push(self.mouse("mousePressed", json!({ "button": button_name(*button), "clickCount": self.click_count })));
                out
            }
            PlannedEvent::MouseUp { button } => {
                self.buttons.retain(|b| b != button);
                vec![
                    self.mouse("mouseReleased", json!({ "button": button_name(*button), "clickCount": self.click_count.max(1) })),
                ]
            }
            PlannedEvent::Scroll { dx, dy } => {
                vec![self.mouse("mouseWheel", json!({ "deltaX": *dx as f64, "deltaY": *dy as f64 }))]
            }
            PlannedEvent::KeyDown { key } => self.key_down(key),
            PlannedEvent::KeyUp { key } => self.key_up(key),
            PlannedEvent::Unicode { text } => self.type_text(text),
        }
    }

    fn key_down(&mut self, name: &str) -> Vec<Action> {
        let k = keys::normalize(name);
        self.keys.push(name.to_string());
        if let Some(bit) = keys::modifier(&k) {
            self.mods |= bit;
            return keys::key_def(&k, false).map(|d| vec![self.key("rawKeyDown", &d, self.mods, false, &[])]).unwrap_or_default();
        }
        if self.omnibox.is_some() {
            self.swallowed.push(name.to_string());
            return self.omnibox_key(&k);
        }
        let cmd_only = self.mods & META != 0 && self.mods & (keys::CTRL | keys::ALT) == 0;
        if cmd_only {
            let handled = match k.as_str() {
                "l" | "t" => {
                    self.omnibox = Some(Omnibox { text: self.url.clone(), selected: true });
                    Some(vec![self.omnibox_shown()])
                }
                "r" => Some(vec![Action::Reload]),
                "[" => Some(vec![Action::Back]),
                "]" => Some(vec![Action::Forward]),
                "w" | "q" | "n" | "m" | "h" => Some(vec![]),
                _ => None,
            };
            if let Some(actions) = handled {
                self.swallowed.push(name.to_string());
                return actions;
            }
        }
        let Some(d) = keys::key_def(&k, self.mods & keys::SHIFT != 0) else { return vec![] };
        let text = self.mods & (keys::META | keys::CTRL | keys::ALT) == 0 && d.text.is_some();
        let commands = keys::mac_commands(self.mods, &k);
        vec![self.key(if text { "keyDown" } else { "rawKeyDown" }, &d, self.mods, text, commands)]
    }

    fn key_up(&mut self, name: &str) -> Vec<Action> {
        let k = keys::normalize(name);
        if let Some(i) = self.keys.iter().rposition(|h| keys::normalize(h) == k) {
            self.keys.remove(i);
        }
        if let Some(i) = self.swallowed.iter().rposition(|h| keys::normalize(h) == k) {
            self.swallowed.remove(i);
            return vec![];
        }
        let mods_before = self.mods;
        if let Some(bit) = keys::modifier(&k) {
            self.mods &= !bit;
        }
        keys::key_def(&k, mods_before & keys::SHIFT != 0)
            .map(|d| vec![self.key("keyUp", &d, self.mods, false, &[])])
            .unwrap_or_default()
    }

    fn omnibox_key(&mut self, k: &str) -> Vec<Action> {
        let cmd = self.mods & META != 0;
        let Some(o) = self.omnibox.as_mut() else { return vec![] };
        match k {
            "return" => {
                let url = crate::web::omnibox(&o.text);
                self.omnibox = None;
                let mut out = vec![Action::Omnibox(None)];
                out.extend(url.map(Action::Navigate));
                return out;
            }
            "escape" => {
                self.omnibox = None;
                return vec![Action::Omnibox(None)];
            }
            "delete" if cmd || o.selected => {
                o.text.clear();
                o.selected = false;
            }
            "delete" => {
                o.text.pop();
            }
            "a" if cmd => o.selected = true,
            "left" | "right" | "home" | "end" => o.selected = false,
            _ => return vec![],
        }
        vec![self.omnibox_shown()]
    }

    fn type_text(&mut self, text: &str) -> Vec<Action> {
        if self.omnibox.is_some() {
            let mut out = Vec::new();
            for c in text.chars() {
                if c == '\n' || c == '\r' {
                    out.extend(self.omnibox_key("return"));
                    if self.omnibox.is_none() {
                        return out;
                    }
                    continue;
                }
                if let Some(o) = self.omnibox.as_mut() {
                    if o.selected {
                        o.text.clear();
                        o.selected = false;
                    }
                    o.text.push(c);
                }
            }
            out.push(self.omnibox_shown());
            return out;
        }
        let mut out = Vec::new();
        let mut pending = String::new();
        let flush = |pending: &mut String, out: &mut Vec<Action>| {
            if !pending.is_empty() {
                out.push(Action::Cdp { method: "Input.insertText", params: json!({ "text": std::mem::take(pending) }) });
            }
        };
        let modified = self.mods & (keys::META | keys::CTRL | keys::ALT) != 0;
        for c in text.chars() {
            let key = if c == '\n' || c == '\r' {
                keys::key_def("return", false).map(|d| (d, false))
            } else if modified {
                None
            } else {
                keys::char_key(c)
            };
            match key {
                Some((d, shift)) => {
                    flush(&mut pending, &mut out);
                    let mods = if shift { self.mods | keys::SHIFT } else { self.mods };
                    out.extend(self.tap(&d, mods));
                }
                None => pending.push(c),
            }
        }
        flush(&mut pending, &mut out);
        out
    }

    /// Events that let go of everything held, buttons first.
    pub fn release_all(&mut self) -> (Vec<Action>, Vec<String>) {
        let mut out = Vec::new();
        let mut names = Vec::new();
        for b in self.buttons.clone() {
            names.push(held_name(b).to_string());
            out.extend(self.map(&PlannedEvent::MouseUp { button: b }, Instant::now()));
        }
        for k in self.keys.clone().iter().rev() {
            names.push(k.clone());
            out.extend(self.key_up(k));
        }
        (out, names)
    }

    pub fn held(&self) -> Vec<String> {
        self.keys.iter().cloned().chain(self.buttons.iter().map(|b| held_name(*b).to_string())).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use PlannedEvent::*;

    fn run(s: &mut InputState, events: &[PlannedEvent]) -> Vec<Action> {
        let now = Instant::now();
        events.iter().flat_map(|e| s.map(e, now)).collect()
    }

    fn summary(actions: &[Action]) -> Vec<String> {
        actions
            .iter()
            .map(|a| match a {
                Action::Cdp { method, params } => match *method {
                    "Input.dispatchMouseEvent" => format!(
                        "mouse {} {},{} b{} n{}",
                        params["type"].as_str().unwrap(),
                        params["x"],
                        params["y"],
                        params["buttons"],
                        params.get("clickCount").map(|c| c.to_string()).unwrap_or_default()
                    ),
                    "Input.dispatchKeyEvent" => format!(
                        "key {} {} m{}{}{}",
                        params["type"].as_str().unwrap(),
                        params["key"].as_str().unwrap(),
                        params["modifiers"],
                        params.get("text").map(|t| format!(" text={t}")).unwrap_or_default(),
                        params.get("commands").map(|c| format!(" cmds={c}")).unwrap_or_default()
                    ),
                    "Input.insertText" => format!("insert {}", params["text"]),
                    m => m.to_string(),
                },
                other => format!("{other:?}"),
            })
            .collect()
    }

    #[test]
    fn a_click_moves_then_presses_and_a_second_is_a_double() {
        let mut s = InputState::default();
        let click = [MouseMove { x: 10.0, y: 20.0 }, MouseDown { button: Button::Left }, MouseUp { button: Button::Left }];
        assert_eq!(
            summary(&run(&mut s, &click)),
            ["mouse mouseMoved 10.0,20.0 b0 n", "mouse mousePressed 10.0,20.0 b1 n1", "mouse mouseReleased 10.0,20.0 b0 n1"]
        );
        let again = summary(&run(&mut s, &click[1..]));
        assert_eq!(again, ["mouse mousePressed 10.0,20.0 b1 n2", "mouse mouseReleased 10.0,20.0 b0 n2"]);
        assert!(s.held().is_empty());
    }

    #[test]
    fn a_drag_travels_with_the_button_held() {
        let mut s = InputState::default();
        let a = run(&mut s, &[MouseMove { x: 0.0, y: 0.0 }, MouseDown { button: Button::Left }, MouseMove { x: 80.0, y: 0.0 }]);
        let moves: Vec<_> = summary(&a).into_iter().filter(|l| l.contains("mouseMoved") && l.contains("b1")).collect();
        assert_eq!(moves.len(), 8);
        assert_eq!(moves.last().unwrap(), "mouse mouseMoved 80.0,0.0 b1 n");
        assert_eq!(s.held(), ["mouse_left"]);
        let (up, names) = s.release_all();
        assert_eq!((summary(&up), names), (vec!["mouse mouseReleased 80.0,0.0 b0 n1".to_string()], vec!["mouse_left".into()]));
    }

    #[test]
    fn scrolling_keeps_the_grammar_sign() {
        let mut s = InputState::default();
        let a = run(&mut s, &[MouseMove { x: 5.0, y: 5.0 }, Scroll { dx: 0, dy: 120 }]);
        let Action::Cdp { params, .. } = &a[1] else { panic!() };
        assert_eq!((params["type"].as_str(), params["deltaY"].as_f64()), (Some("mouseWheel"), Some(120.0)));
    }

    #[test]
    fn combos_hold_modifiers_and_mac_editing_runs_commands() {
        let mut s = InputState::default();
        let a = run(
            &mut s,
            &[KeyDown { key: "cmd".into() }, KeyDown { key: "a".into() }, KeyUp { key: "a".into() }, KeyUp { key: "cmd".into() }],
        );
        assert_eq!(
            summary(&a),
            ["key rawKeyDown Meta m4", "key rawKeyDown a m4 cmds=[\"selectAll\"]", "key keyUp a m4", "key keyUp Meta m0"]
        );
        // Windows key codes only: sent as the Mac native code, Escape (27)
        // wedged every later mouse event in Chromium on macOS.
        assert!(a.iter().all(|x| matches!(x, Action::Cdp { params, .. } if params.get("nativeVirtualKeyCode").is_none())));
        let enter = run(&mut s, &[KeyDown { key: "enter".into() }, KeyUp { key: "enter".into() }]);
        assert_eq!(summary(&enter), ["key keyDown Enter m0 text=\"\\r\"", "key keyUp Enter m0"]);
        let shift_tab = run(&mut s, &[KeyDown { key: "shift".into() }, KeyDown { key: "tab".into() }]);
        assert_eq!(summary(&shift_tab)[1], "key rawKeyDown Tab m8");
        assert_eq!(s.held(), ["shift", "tab"]);
        let (_, released) = s.release_all();
        assert_eq!(released, ["tab", "shift"]);
        assert_eq!(s.mods, 0);
    }

    #[test]
    fn typing_is_keys_with_text_and_odd_characters_are_inserted() {
        let mut s = InputState::default();
        let a = run(&mut s, &[Unicode { text: "Hi é\n".into() }]);
        assert_eq!(
            summary(&a),
            [
                "key keyDown H m8 text=\"H\"",
                "key keyUp H m8",
                "key keyDown i m0 text=\"i\"",
                "key keyUp i m0",
                "key keyDown   m0 text=\" \"",
                "key keyUp   m0",
                "insert \"é\"",
                "key keyDown Enter m0 text=\"\\r\"",
                "key keyUp Enter m0",
            ]
        );
    }

    #[test]
    fn cmd_l_opens_the_address_bar_and_return_navigates() {
        let mut s = InputState { url: "http://127.0.0.1:9/chat/".into(), ..Default::default() };
        let open = run(
            &mut s,
            &[KeyDown { key: "cmd".into() }, KeyDown { key: "l".into() }, KeyUp { key: "l".into() }, KeyUp { key: "cmd".into() }],
        );
        assert!(open.contains(&Action::Omnibox(Some(("http://127.0.0.1:9/chat/".into(), true)))));
        assert!(!summary(&open).iter().any(|l| l.contains("key rawKeyDown l")), "the page never sees cmd+l");
        let typed = run(&mut s, &[Unicode { text: "lichess.org".into() }]);
        assert_eq!(typed.last(), Some(&Action::Omnibox(Some(("lichess.org".into(), false)))));
        let go = run(&mut s, &[KeyDown { key: "return".into() }, KeyUp { key: "return".into() }]);
        assert_eq!(go, [Action::Omnibox(None), Action::Navigate("https://lichess.org".into())]);
        assert!(s.omnibox.is_none() && s.held().is_empty());
        // Typed text ending in a newline navigates too; cmd+r reloads.
        run(
            &mut s,
            &[KeyDown { key: "cmd".into() }, KeyDown { key: "t".into() }, KeyUp { key: "t".into() }, KeyUp { key: "cmd".into() }],
        );
        let go = run(&mut s, &[Unicode { text: "example.com\n".into() }]);
        assert!(go.contains(&Action::Navigate("https://example.com".into())));
        let reload = run(&mut s, &[KeyDown { key: "cmd".into() }, KeyDown { key: "r".into() }]);
        assert_eq!(reload.last(), Some(&Action::Reload));
    }
}
