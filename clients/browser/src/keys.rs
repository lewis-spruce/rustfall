//! Key names from command lines (`press cmd+shift+t`) to DevTools key events,
//! with macOS meaning: `cmd` is the command key, `delete` is Backspace.

/// DevTools modifier bits.
pub const ALT: u32 = 1;
pub const CTRL: u32 = 2;
pub const META: u32 = 4;
pub const SHIFT: u32 = 8;

const ALIASES: &[(&str, &str)] = &[
    ("command", "cmd"),
    ("meta", "cmd"),
    ("super", "cmd"),
    ("win", "cmd"),
    ("⌘", "cmd"),
    ("rightcmd", "cmd"),
    ("alt", "option"),
    ("opt", "option"),
    ("⌥", "option"),
    ("rightoption", "option"),
    ("ctrl", "control"),
    ("ctl", "control"),
    ("⌃", "control"),
    ("rightcontrol", "control"),
    ("⇧", "shift"),
    ("rightshift", "shift"),
    ("enter", "return"),
    ("ret", "return"),
    ("↩", "return"),
    ("esc", "escape"),
    ("backspace", "delete"),
    ("bksp", "delete"),
    ("del", "forwarddelete"),
    ("pgup", "pageup"),
    ("pgdn", "pagedown"),
    ("page_up", "pageup"),
    ("page_down", "pagedown"),
    ("arrowleft", "left"),
    ("arrowright", "right"),
    ("arrowup", "up"),
    ("arrowdown", "down"),
    ("spacebar", "space"),
    ("minus", "-"),
    ("equal", "="),
    ("equals", "="),
    ("comma", ","),
    ("period", "."),
    ("slash", "/"),
    ("backslash", "\\"),
    ("semicolon", ";"),
    ("quote", "'"),
    ("backtick", "`"),
    ("grave", "`"),
    ("plus", "+"),
];

/// A key name as the client's command lines spell it, normalized.
pub fn normalize(name: &str) -> String {
    let k = name.trim().to_lowercase();
    ALIASES.iter().find(|(a, _)| *a == k).map(|(_, n)| n.to_string()).unwrap_or(k)
}

/// The modifier bit of a (normalized) key, if it is a modifier.
pub fn modifier(key: &str) -> Option<u32> {
    Some(match key {
        "cmd" => META,
        "shift" => SHIFT,
        "option" => ALT,
        "control" => CTRL,
        _ => return None,
    })
}

/// One key as DevTools wants it.
#[derive(Debug, Clone, PartialEq)]
pub struct KeyDef {
    pub key: String,
    pub code: String,
    pub key_code: u32,
    /// What typing it inserts, with no modifier but shift held.
    pub text: Option<String>,
}

fn def(key: &str, code: &str, key_code: u32, text: Option<&str>) -> KeyDef {
    KeyDef { key: key.into(), code: code.into(), key_code, text: text.map(str::to_string) }
}

const PUNCT: &[(char, char, &str, u32)] = &[
    ('-', '_', "Minus", 189),
    ('=', '+', "Equal", 187),
    ('[', '{', "BracketLeft", 219),
    (']', '}', "BracketRight", 221),
    ('\\', '|', "Backslash", 220),
    (';', ':', "Semicolon", 186),
    ('\'', '"', "Quote", 222),
    (',', '<', "Comma", 188),
    ('.', '>', "Period", 190),
    ('/', '?', "Slash", 191),
    ('`', '~', "Backquote", 192),
];
const SHIFTED_DIGITS: &str = ")!@#$%^&*(";

/// The DevTools key for a normalized name. `shift` picks the shifted
/// character of a letter, digit or punctuation key.
pub fn key_def(name: &str, shift: bool) -> Option<KeyDef> {
    Some(match name {
        "cmd" => def("Meta", "MetaLeft", 91, None),
        "shift" => def("Shift", "ShiftLeft", 16, None),
        "option" => def("Alt", "AltLeft", 18, None),
        "control" => def("Control", "ControlLeft", 17, None),
        "fn" => def("Fn", "Fn", 0, None),
        "return" => def("Enter", "Enter", 13, Some("\r")),
        "tab" => def("Tab", "Tab", 9, None),
        "space" => def(" ", "Space", 32, Some(" ")),
        "delete" => def("Backspace", "Backspace", 8, None),
        "forwarddelete" => def("Delete", "Delete", 46, None),
        "escape" => def("Escape", "Escape", 27, None),
        "left" => def("ArrowLeft", "ArrowLeft", 37, None),
        "up" => def("ArrowUp", "ArrowUp", 38, None),
        "right" => def("ArrowRight", "ArrowRight", 39, None),
        "down" => def("ArrowDown", "ArrowDown", 40, None),
        "home" => def("Home", "Home", 36, None),
        "end" => def("End", "End", 35, None),
        "pageup" => def("PageUp", "PageUp", 33, None),
        "pagedown" => def("PageDown", "PageDown", 34, None),
        "capslock" => def("CapsLock", "CapsLock", 20, None),
        f if f.len() > 1 && f.starts_with('f') && f[1..].parse::<u32>().is_ok_and(|n| (1..=12).contains(&n)) => {
            let n: u32 = f[1..].parse().ok()?;
            def(&format!("F{n}"), &format!("F{n}"), 111 + n, None)
        }
        _ => {
            let mut chars = name.chars();
            let c = chars.next()?;
            if chars.next().is_some() {
                return None;
            }
            if c.is_ascii_lowercase() {
                let k = if shift { c.to_ascii_uppercase() } else { c }.to_string();
                return Some(def(&k, &format!("Key{}", c.to_ascii_uppercase()), c.to_ascii_uppercase() as u32, Some(&k)));
            }
            if c.is_ascii_digit() {
                let k = if shift { SHIFTED_DIGITS.chars().nth(c as usize - '0' as usize)? } else { c }.to_string();
                return Some(def(&k, &format!("Digit{c}"), c as u32, Some(&k)));
            }
            if c == '+' {
                return Some(def("+", "Equal", 187, Some("+")));
            }
            let (plain, shifted, code, kc) = PUNCT.iter().find(|(p, s, _, _)| *p == c || *s == c)?;
            let k = if shift || c == *shifted { *shifted } else { *plain }.to_string();
            def(&k, code, *kc, Some(&k))
        }
    })
}

/// The key for one typed character, when it is on a US keyboard: the key and
/// whether shift is held for it. Other characters are inserted as text.
pub fn char_key(c: char) -> Option<(KeyDef, bool)> {
    if c.is_ascii_uppercase() {
        return Some((key_def(&c.to_ascii_lowercase().to_string(), true)?, true));
    }
    if c == ' ' {
        return Some((key_def("space", false)?, false));
    }
    if let Some(i) = SHIFTED_DIGITS.find(c) {
        return Some((key_def(&i.to_string(), true)?, true));
    }
    if let Some((p, _, _, _)) = PUNCT.iter().find(|(_, s, _, _)| *s == c) {
        return Some((key_def(&p.to_string(), true)?, true));
    }
    if c.is_ascii_graphic() && c != '+' {
        return Some((key_def(&c.to_string(), false)?, false));
    }
    if c == '+' {
        return Some((key_def("=", true)?, true));
    }
    None
}

/// macOS text editing a key combo does, as Chromium's editing command
/// names: headless Chromium has no menu bar to turn cmd+a into select-all.
pub fn mac_commands(mods: u32, key: &str) -> &'static [&'static str] {
    let shift = mods & SHIFT != 0;
    let cmd = mods & META != 0;
    let alt = mods & ALT != 0;
    let ctrl = mods & CTRL != 0;
    match (cmd, alt, ctrl, key) {
        (true, false, false, "a") if !shift => &["selectAll"],
        (true, false, false, "c") if !shift => &["copy"],
        (true, false, false, "x") if !shift => &["cut"],
        (true, false, false, "v") if !shift => &["paste"],
        (true, false, false, "z") if !shift => &["undo"],
        (true, false, false, "z") => &["redo"],
        (true, false, false, "delete") => &["deleteToBeginningOfLine"],
        (false, true, false, "delete") => &["deleteWordBackward"],
        (false, true, false, "forwarddelete") => &["deleteWordForward"],
        (true, false, false, "left") if shift => &["moveToBeginningOfLineAndModifySelection"],
        (true, false, false, "left") => &["moveToBeginningOfLine"],
        (true, false, false, "right") if shift => &["moveToEndOfLineAndModifySelection"],
        (true, false, false, "right") => &["moveToEndOfLine"],
        (true, false, false, "up") if shift => &["moveToBeginningOfDocumentAndModifySelection"],
        (true, false, false, "up") => &["moveToBeginningOfDocument"],
        (true, false, false, "down") if shift => &["moveToEndOfDocumentAndModifySelection"],
        (true, false, false, "down") => &["moveToEndOfDocument"],
        (false, true, false, "left") if shift => &["moveWordLeftAndModifySelection"],
        (false, true, false, "left") => &["moveWordLeft"],
        (false, true, false, "right") if shift => &["moveWordRightAndModifySelection"],
        (false, true, false, "right") => &["moveWordRight"],
        (false, false, true, "a") => &["moveToBeginningOfLine"],
        (false, false, true, "e") => &["moveToEndOfLine"],
        _ => &[],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_normalize_to_mac_keys() {
        assert_eq!(normalize("Enter"), "return");
        assert_eq!(normalize("ctrl"), "control");
        assert_eq!(normalize("Backspace"), "delete");
        assert_eq!(normalize("command"), "cmd");
        assert_eq!(normalize("T"), "t");
        assert_eq!(modifier("cmd"), Some(META));
        assert_eq!(modifier("t"), None);
    }

    #[test]
    fn keys_carry_codes_and_text() {
        assert_eq!(key_def("return", false).unwrap(), def("Enter", "Enter", 13, Some("\r")));
        assert_eq!(key_def("delete", false).unwrap().key, "Backspace");
        assert_eq!(key_def("a", true).unwrap(), def("A", "KeyA", 65, Some("A")));
        assert_eq!(key_def("1", true).unwrap().key, "!");
        assert_eq!(key_def("f5", false).unwrap().key_code, 116);
        assert_eq!(key_def("/", false).unwrap().code, "Slash");
        assert!(key_def("nonsense", false).is_none());
    }

    #[test]
    fn typed_characters_find_their_keys() {
        assert_eq!(char_key('Q').map(|(k, s)| (k.code, s)), Some(("KeyQ".into(), true)));
        assert_eq!(char_key('?').map(|(k, s)| (k.key, s)), Some(("?".into(), true)));
        assert_eq!(char_key('@').map(|(k, s)| (k.code, s)), Some(("Digit2".into(), true)));
        assert_eq!(char_key(' ').map(|(k, _)| k.code), Some("Space".into()));
        assert!(char_key('é').is_none());
    }

    #[test]
    fn mac_editing_combos_become_commands() {
        assert_eq!(mac_commands(META, "a"), ["selectAll"]);
        assert_eq!(mac_commands(META | SHIFT, "z"), ["redo"]);
        assert_eq!(mac_commands(ALT, "delete"), ["deleteWordBackward"]);
        assert!(mac_commands(0, "a").is_empty());
    }
}
