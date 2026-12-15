//! Key names to macOS virtual key codes (ANSI positions) and CGEventFlags.
//! Pure: ported from `FreefallCore/Keys.swift` (which mirrors
//! Freefall `freefall/act/keys.py`). Character keys are resolved through the user's
//! keyboard layout at post time ([`crate::keyboard_layout`]); the codes here
//! are the ANSI fallback and the fixed codes of named keys.

/// Virtual key codes of the ANSI layout and of named keys.
pub const CODES: &[(&str, u16)] = &[
    // letters
    ("a", 0),
    ("s", 1),
    ("d", 2),
    ("f", 3),
    ("h", 4),
    ("g", 5),
    ("z", 6),
    ("x", 7),
    ("c", 8),
    ("v", 9),
    ("b", 11),
    ("q", 12),
    ("w", 13),
    ("e", 14),
    ("r", 15),
    ("y", 16),
    ("t", 17),
    ("o", 31),
    ("u", 32),
    ("i", 34),
    ("p", 35),
    ("l", 37),
    ("j", 38),
    ("k", 40),
    ("n", 45),
    ("m", 46),
    // digits
    ("1", 18),
    ("2", 19),
    ("3", 20),
    ("4", 21),
    ("6", 22),
    ("5", 23),
    ("9", 25),
    ("7", 26),
    ("8", 28),
    ("0", 29),
    // punctuation
    ("=", 24),
    ("+", 24),
    ("-", 27),
    ("]", 30),
    ("[", 33),
    ("'", 39),
    (";", 41),
    ("\\", 42),
    (",", 43),
    ("/", 44),
    (".", 47),
    ("`", 50),
    // named keys
    ("return", 36),
    ("tab", 48),
    ("space", 49),
    ("delete", 51),
    ("escape", 53),
    ("forwarddelete", 117),
    ("home", 115),
    ("end", 119),
    ("pageup", 116),
    ("pagedown", 121),
    ("left", 123),
    ("right", 124),
    ("down", 125),
    ("up", 126),
    ("help", 114),
    ("capslock", 57),
    ("f1", 122),
    ("f2", 120),
    ("f3", 99),
    ("f4", 118),
    ("f5", 96),
    ("f6", 97),
    ("f7", 98),
    ("f8", 100),
    ("f9", 101),
    ("f10", 109),
    ("f11", 103),
    ("f12", 111),
    ("volumeup", 72),
    ("volumedown", 73),
    ("mute", 74),
    // modifiers
    ("cmd", 55),
    ("shift", 56),
    ("option", 58),
    ("control", 59),
    ("fn", 63),
    ("rightcmd", 54),
    ("rightshift", 60),
    ("rightoption", 61),
    ("rightcontrol", 62),
];

pub const ALIASES: &[(&str, &str)] = &[
    ("command", "cmd"),
    ("meta", "cmd"),
    ("super", "cmd"),
    ("win", "cmd"),
    ("⌘", "cmd"),
    ("alt", "option"),
    ("opt", "option"),
    ("⌥", "option"),
    ("ctrl", "control"),
    ("ctl", "control"),
    ("⌃", "control"),
    ("⇧", "shift"),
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

pub const FLAG_SHIFT: u64 = 0x0002_0000;
pub const FLAG_CONTROL: u64 = 0x0004_0000;
pub const FLAG_OPTION: u64 = 0x0008_0000;
pub const FLAG_CMD: u64 = 0x0010_0000;
pub const FLAG_FN: u64 = 0x0080_0000;

/// CGEventFlags raw values of the modifier keys.
pub const MODIFIER_FLAGS: &[(&str, u64)] = &[
    ("shift", FLAG_SHIFT),
    ("control", FLAG_CONTROL),
    ("option", FLAG_OPTION),
    ("cmd", FLAG_CMD),
    ("fn", FLAG_FN),
    ("rightshift", FLAG_SHIFT),
    ("rightcontrol", FLAG_CONTROL),
    ("rightoption", FLAG_OPTION),
    ("rightcmd", FLAG_CMD),
];

pub const ESCAPE_KEY_CODE: u16 = 53;

pub fn code(key: &str) -> Option<u16> {
    CODES.iter().find(|(k, _)| *k == key).map(|(_, c)| *c)
}

pub fn modifier_flag(key: &str) -> Option<u64> {
    MODIFIER_FLAGS
        .iter()
        .find(|(k, _)| *k == key)
        .map(|(_, f)| *f)
}

pub fn is_modifier(key: &str) -> bool {
    modifier_flag(key).is_some()
}

/// A key name (any case, aliases allowed) to its canonical name, or None.
pub fn normalize(name: &str) -> Option<String> {
    let k = name.trim().to_lowercase();
    if k.is_empty() {
        return None;
    }
    if k.chars().count() == 1 && code(&k).is_some() {
        return Some(k);
    }
    let a = ALIASES
        .iter()
        .find(|(from, _)| *from == k)
        .map(|(_, to)| to.to_string())
        .unwrap_or(k);
    code(&a).map(|_| a)
}

/// "cmd+shift+t" -> ["cmd", "shift", "t"]; None if any key is unknown.
pub fn parse_combo(combo: &str) -> Option<Vec<String>> {
    let text = combo.trim();
    if text == "+" {
        return None;
    }
    let squeezed: String = text.chars().filter(|c| *c != ' ').collect();
    let mut parts: Vec<String> = squeezed.split('+').map(str::to_string).collect();
    if parts.len() >= 2 && parts.last().is_some_and(String::is_empty) && text.ends_with("++") {
        parts.truncate(parts.len() - 2);
        parts.push("+".into());
    }
    let mut keys = Vec::new();
    for p in parts {
        if p.is_empty() {
            return None;
        }
        keys.push(normalize(&p)?);
    }
    (!keys.is_empty()).then_some(keys)
}

pub fn flags<'a>(keys: impl IntoIterator<Item = &'a str>) -> u64 {
    keys.into_iter()
        .fold(0, |acc, k| acc | modifier_flag(k).unwrap_or(0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_names_and_aliases() {
        assert_eq!(normalize("Enter").as_deref(), Some("return"));
        assert_eq!(normalize("ctrl").as_deref(), Some("control"));
        assert_eq!(normalize("⌘").as_deref(), Some("cmd"));
        assert_eq!(normalize("A").as_deref(), Some("a"));
        assert_eq!(normalize("hyper"), None);
        assert_eq!(normalize("  "), None);
        assert_eq!(code("t"), Some(0x11));
        assert_eq!(code("cmd"), Some(0x37));
    }

    #[test]
    fn parses_combos_including_plus() {
        assert_eq!(parse_combo("cmd+shift+t").unwrap(), ["cmd", "shift", "t"]);
        assert_eq!(parse_combo("cmd++").unwrap(), ["cmd", "+"]);
        assert_eq!(parse_combo("cmd + space").unwrap(), ["cmd", "space"]);
        assert_eq!(parse_combo("+"), None);
        assert_eq!(parse_combo("cmd+nope"), None);
        assert_eq!(parse_combo("a++b"), None);
        assert_eq!(flags(["cmd", "shift", "t"]), 0x0012_0000);
        assert!(is_modifier("rightoption") && !is_modifier("a"));
    }
}
