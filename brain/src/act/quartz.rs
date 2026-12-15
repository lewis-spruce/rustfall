//! Live input injection with Quartz CGEvent. Only used with --live.
//!
//! Every event we post carries OUR_TAG in kCGEventSourceUserData so the
//! listen-only tap in `interrupt` can tell agent input from user input.
//! Characters are resolved on the active keyboard layout (never posted to
//! probe), so ISO and non-US punctuation types the right key.

use std::collections::HashMap;

use crate::act::events::OsEvent;
use crate::error::{Error, Result};

/// "rustfall" marker in kCGEventSourceUserData
pub const OUR_TAG: i64 = 0x05C7_D1FE;
pub const FLAG_SHIFT: u64 = 0x0002_0000;
pub const FLAG_OPTION: u64 = 0x0008_0000;

/// The character a key code types with layer flags on the active layout.
pub trait KeyProbe {
    fn probe_char(&self, code: u16, flags: u64) -> String;
}

/// Character -> (key code, layer flags) on the active layout, rebuilt when a
/// fingerprint of the layout changes.
#[derive(Debug, Default)]
pub struct LayoutTable {
    fingerprint: Option<Vec<String>>,
    table: HashMap<String, (u16, u64)>,
}

impl LayoutTable {
    fn build(probe: &dyn KeyProbe) -> HashMap<String, (u16, u64)> {
        let layers = [0, FLAG_SHIFT, FLAG_OPTION, FLAG_SHIFT | FLAG_OPTION];
        // Main keyboard keys only, across the plain, Shift and Option layers.
        let codes: Vec<u16> = (0..51).chain([93, 94]).collect();
        let mut table = HashMap::new();
        for flags in layers {
            for &code in &codes {
                let ch = probe.probe_char(code, flags);
                let mut it = ch.chars();
                if let (Some(c), None) = (it.next(), it.next()) {
                    if c as u32 >= 0x20 && !table.contains_key(&ch) {
                        table.insert(ch, (code, flags));
                    }
                }
            }
        }
        table
    }

    /// (key code, layer flags) that type `key`. Never substitutes ANSI
    /// positions when the layout cannot produce the character.
    pub fn stroke(&mut self, probe: &dyn KeyProbe, key: &str) -> Result<(u16, u64)> {
        let fp: Vec<String> = [0u16, 6, 10, 12, 24, 29, 30, 33, 43, 50].iter().map(|c| probe.probe_char(*c, 0)).collect();
        if self.fingerprint.as_ref() != Some(&fp) || self.table.is_empty() {
            self.table = Self::build(probe);
            self.fingerprint = Some(fp);
        }
        self.table.get(key).copied().ok_or_else(|| Error::value("unavailable key in active layout"))
    }
}

/// Key code and flags each held key went down with, so it goes up the same
/// way even if the layout changed while it was held.
#[derive(Debug, Default)]
pub struct KeyTracker {
    pub down: HashMap<String, (u16, u64)>,
    pub layout: LayoutTable,
}

impl KeyTracker {
    /// (code, flags to post, down) for a key event.
    pub fn resolve(&mut self, e: &OsEvent, probe: &dyn KeyProbe) -> Result<(u16, u64, bool)> {
        let down = e.kind == "key_down";
        let key = e.key.clone().unwrap_or_default();
        let (code, extra) = match self.down.get(&key) {
            Some(v) => *v,
            None if key.chars().count() == 1 => self.layout.stroke(probe, &key)?,
            None => (e.keycode.unwrap_or(0), 0),
        };
        if down {
            self.down.insert(key, (code, extra));
        } else {
            self.down.remove(&key);
        }
        Ok((code, e.flags | extra, down))
    }
}

#[cfg(target_os = "macos")]
pub use crate::act::macos::quartz::QuartzBackend;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::act::events::{HeldState, plan_events};
    use crate::act::keys::{key_code, modifier_flag};
    use crate::commands::{LineOpts, parse_line};
    use std::cell::RefCell;

    struct Map(RefCell<HashMap<(u16, u64), String>>);
    impl KeyProbe for Map {
        fn probe_char(&self, code: u16, flags: u64) -> String {
            self.0.borrow().get(&(code, flags)).cloned().unwrap_or_default()
        }
    }

    fn plan(line: &str) -> Vec<OsEvent> {
        let c = parse_line(line, LineOpts::default()).unwrap().command().unwrap().clone();
        let m = crate::act::mapping::Mapping::new(1280, 831, 0.0, 0.0, 1512.0, 982.0);
        plan_events(&c, Some(&m), &mut HeldState::default()).unwrap()
    }

    #[test]
    fn layout_key_up_uses_original_code() {
        struct Fixed(RefCell<(u16, u64)>);
        impl KeyProbe for Fixed {
            fn probe_char(&self, _: u16, _: u64) -> String {
                String::new()
            }
        }
        let mut t = KeyTracker::default();
        t.layout.table.insert("a".into(), (12, 0x20000));
        t.layout.fingerprint = Some(vec![String::new(); 10]);
        let probe = Fixed(RefCell::new((0, 0)));
        let evs = plan("press a");
        assert_eq!(t.resolve(&evs[0], &probe).unwrap(), (12, 0x20000, true));
        t.layout.table.insert("a".into(), (0, 0));
        assert_eq!(t.resolve(&evs[1], &probe).unwrap(), (12, 0x20000, false));
        let _ = probe.0.borrow();
    }

    #[test]
    fn layout_shifted_and_option_punctuation() {
        // Italian ISO layout stub: no real keyboard, nothing is posted.
        let (shift, option) = (FLAG_SHIFT, FLAG_OPTION);
        let mut m = HashMap::new();
        for (k, v) in [
            ((0, 0), "a"),
            ((6, 0), "z"),
            ((10, 0), "\\"),
            ((12, 0), "q"),
            ((24, 0), "ì"),
            ((29, 0), "0"),
            ((30, 0), "+"),
            ((33, 0), "è"),
            ((43, 0), ","),
            ((50, 0), "<"),
            ((29, shift), "="),
            ((43, shift), ";"),
            ((10, option), "`"),
            ((30, option), "]"),
            ((33, option), "["),
        ] {
            m.insert(k, v.to_string());
        }
        let probe = Map(RefCell::new(m));
        let mut t = KeyTracker::default();
        assert_eq!(t.layout.stroke(&probe, "+").unwrap(), (30, 0));
        assert_eq!(t.layout.stroke(&probe, "=").unwrap(), (29, shift));
        assert_eq!(t.layout.stroke(&probe, "[").unwrap(), (33, option));
        assert_eq!(t.layout.stroke(&probe, "`").unwrap(), (10, option));
        assert!(t.layout.stroke(&probe, "~").unwrap_err().message.contains("unavailable key"));
        let sent: Vec<(u16, bool, u64)> = plan("press cmd+=")
            .iter()
            .map(|e| {
                let (c, f, d) = t.resolve(e, &probe).unwrap();
                (c, d, f)
            })
            .collect();
        let cmd = modifier_flag("cmd").unwrap();
        assert_eq!(
            sent,
            vec![
                (key_code("cmd").unwrap(), true, cmd),
                (29, true, cmd | shift),
                (29, false, cmd | shift),
                (key_code("cmd").unwrap(), false, 0),
            ]
        );
        // The table is rebuilt when the active layout changes.
        probe.0.borrow_mut().insert((30, 0), "]".into());
        assert_eq!(t.layout.stroke(&probe, "]").unwrap(), (30, 0));
    }
}
