//! Key names -> macOS virtual key codes (ANSI layout) and modifier flags.
//! Pure data, so the parser and tests can use it anywhere.

pub const KEY_CODES: &[(&str, u16)] = &[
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
    ("rightwin", "rightcmd"),
    ("rightalt", "rightoption"),
    ("rightctrl", "rightcontrol"),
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

pub const MODIFIER_FLAGS: &[(&str, u64)] = &[
    ("shift", 0x0002_0000),
    ("control", 0x0004_0000),
    ("option", 0x0008_0000),
    ("cmd", 0x0010_0000),
    ("fn", 0x0080_0000),
    ("rightshift", 0x0002_0000),
    ("rightcontrol", 0x0004_0000),
    ("rightoption", 0x0008_0000),
    ("rightcmd", 0x0010_0000),
];

pub fn key_code(name: &str) -> Option<u16> {
    KEY_CODES.iter().find(|(k, _)| *k == name).map(|(_, c)| *c)
}

pub fn modifier_flag(name: &str) -> Option<u64> {
    MODIFIER_FLAGS.iter().find(|(k, _)| *k == name).map(|(_, f)| *f)
}

pub fn is_modifier(name: &str) -> bool {
    modifier_flag(name).is_some()
}

/// The canonical key name, or None if unknown.
pub fn normalize_key(name: &str) -> Option<String> {
    let k = name.trim().to_lowercase();
    if k.is_empty() {
        return None;
    }
    if k.chars().count() == 1 && key_code(&k).is_some() {
        return Some(k);
    }
    // Keep the internal Quartz names stable across platforms. On Windows the
    // literal Delete key is forward delete, while Backspace remains 0x08.
    if cfg!(windows) && k == "delete" {
        return Some("forwarddelete".into());
    }
    let k = ALIASES.iter().find(|(a, _)| *a == k).map(|(_, v)| v.to_string()).unwrap_or(k);
    key_code(&k).map(|_| k)
}

/// "cmd+shift+t" -> ["cmd", "shift", "t"]; None if any key is unknown.
pub fn parse_combo(combo: &str) -> Option<Vec<String>> {
    let text = combo.trim();
    if text == "+" {
        return None;
    }
    let squashed = text.replace(' ', "");
    let mut parts: Vec<String> = squashed.split('+').map(str::to_string).collect();
    // "cmd++" means cmd and "+"; treat an empty trailing part as "+"
    if parts.last().is_some_and(|p| p.is_empty()) && text.ends_with("++") {
        parts.truncate(parts.len().saturating_sub(2));
        parts.push("+".into());
    }
    let mut keys = Vec::new();
    for p in &parts {
        if p.is_empty() {
            return None;
        }
        keys.push(normalize_key(p)?);
    }
    if keys.is_empty() { None } else { Some(keys) }
}

pub fn flags_for<'a>(keys: impl IntoIterator<Item = &'a str>) -> u64 {
    keys.into_iter().fold(0, |f, k| f | modifier_flag(k).unwrap_or(0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_combo_plus() {
        assert_eq!(parse_combo("+"), None);
        assert_eq!(parse_combo("plus"), Some(vec!["+".to_string()]));
        assert_eq!(parse_combo("cmd++"), Some(vec!["cmd".to_string(), "+".to_string()]));
        assert_eq!(parse_combo("cmd+plus"), Some(vec!["cmd".to_string(), "+".to_string()]));
    }

    #[test]
    fn parse_combo_aliases() {
        assert_eq!(
            parse_combo("ctrl+alt+del"),
            Some(vec!["control".to_string(), "option".to_string(), "forwarddelete".to_string()])
        );
        assert_eq!(parse_combo("cmd+nope"), None);
    }
}
