//! Characters to key codes on the user's keyboard layout. Ported from
//! `KeyboardLayout.swift`.
//!
//! Virtual key codes are positions, not letters: on AZERTY code 0 is "q", so
//! `press cmd+a` must not send code 0 blindly (that would be cmd+q). Single
//! character keys are therefore resolved through the current layout, with
//! the Shift/Option layer they need; named keys keep their fixed codes.
//!
//! Carbon's TIS calls must run on the main thread. The table is built there
//! ([`warm_up`], which refuses to run on any other thread) and read from any
//! thread. Call [`warm_up`] again when the input source changes (the app
//! observes `kTISNotifySelectedKeyboardInputSourceChanged`).

use std::collections::HashMap;
use std::sync::Mutex;

use crate::keys;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyStroke {
    pub code: u16,
    /// CGEventFlags of the layer that types it (Shift, Option).
    pub flags: u64,
}

/// Carbon modifier bits for UCKeyTranslate (shiftKey >> 8, optionKey >> 8).
pub const UC_SHIFT: u32 = 0x02;
pub const UC_OPTION: u32 = 0x08;

/// Build the character table by probing every key on four layers. Main keys
/// (0...50, 93, 94) on every layer come before keypad and extended codes, so
/// a keypad key never shadows shifted punctuation (KeypadEquals vs Shift+0).
pub fn build_table(probe: &dyn Fn(u16, u32) -> Option<String>) -> HashMap<String, KeyStroke> {
    let layers = [
        (0, 0),
        (UC_SHIFT, keys::FLAG_SHIFT),
        (UC_OPTION, keys::FLAG_OPTION),
        (UC_SHIFT | UC_OPTION, keys::FLAG_SHIFT | keys::FLAG_OPTION),
    ];
    let main: Vec<u16> = (0..=50).chain([93, 94]).collect();
    let aux: Vec<u16> = (65..128).collect();
    let mut out = HashMap::new();
    for codes in [&main, &aux] {
        for (uc, flags) in layers {
            for &code in codes.iter() {
                let Some(s) = probe(code, uc).map(|s| s.to_lowercase()) else {
                    continue;
                };
                let mut chars = s.chars();
                let (Some(c), None) = (chars.next(), chars.next()) else {
                    continue;
                };
                if (c as u32) < 0x20 || out.contains_key(&s) {
                    continue;
                }
                out.insert(s, KeyStroke { code, flags });
            }
        }
    }
    out
}

struct Layout {
    id: String,
    table: HashMap<String, KeyStroke>,
}

static LAYOUT: Mutex<Option<Layout>> = Mutex::new(None);

/// Install a table (the app after a layout change, and tests).
pub fn install(id: &str, table: HashMap<String, KeyStroke>) {
    *LAYOUT.lock().unwrap_or_else(|e| e.into_inner()) = Some(Layout {
        id: id.into(),
        table,
    });
}

/// The input source id the table was built from ("" before [`warm_up`]).
pub fn current_layout_id() -> String {
    LAYOUT
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .map(|l| l.id.clone())
        .unwrap_or_default()
}

pub fn is_warm() -> bool {
    LAYOUT.lock().unwrap_or_else(|e| e.into_inner()).is_some()
}

/// The stroke that types `ch` on the current layout. Before [`warm_up`],
/// the ANSI position.
pub fn stroke(ch: &str) -> Option<KeyStroke> {
    let lower = ch.to_lowercase();
    match LAYOUT.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        Some(l) => l.table.get(&lower).copied(),
        None => keys::code(&lower).map(|code| KeyStroke { code, flags: 0 }),
    }
}

/// A canonical key name to its stroke: one character through the layout,
/// named keys (return, arrows, F-keys, modifiers) by their fixed code.
pub fn resolve(key: &str) -> Option<KeyStroke> {
    if key.chars().count() == 1 {
        return stroke(key);
    }
    keys::code(key).map(|code| KeyStroke { code, flags: 0 })
}

#[cfg(target_os = "macos")]
mod mac {
    use std::ffi::c_void;

    use objc2_core_foundation::{CFData, CFString};

    use super::*;

    #[link(name = "Carbon", kind = "framework")]
    unsafe extern "C" {
        fn TISCopyCurrentKeyboardLayoutInputSource() -> *mut c_void;
        fn TISCopyCurrentASCIICapableKeyboardLayoutInputSource() -> *mut c_void;
        fn TISGetInputSourceProperty(source: *mut c_void, key: *const c_void) -> *const c_void;
        static kTISPropertyUnicodeKeyLayoutData: *const c_void;
        static kTISPropertyInputSourceID: *const c_void;
        fn UCKeyTranslate(
            layout: *const c_void,
            code: u16,
            action: u16,
            modifiers: u32,
            kbd_type: u32,
            options: u32,
            dead: *mut u32,
            max: usize,
            actual: *mut usize,
            chars: *mut u16,
        ) -> i32;
        fn LMGetKbdType() -> u8;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFRelease(cf: *const c_void);
    }

    const KUC_KEY_ACTION_DOWN: u16 = 0;
    const KUC_NO_DEAD_KEYS_MASK: u32 = 1;

    /// The table of one input source (a TISInputSourceRef).
    unsafe fn table(source: *mut c_void, kbd_type: u32) -> HashMap<String, KeyStroke> {
        // SAFETY (whole fn): `source` is a live TISInputSourceRef; the layout
        // data is a CFData owned by it for the duration of this call.
        unsafe {
            let data = TISGetInputSourceProperty(source, kTISPropertyUnicodeKeyLayoutData);
            let Some(data) = (data as *const CFData).as_ref() else {
                return HashMap::new();
            };
            let layout = data.byte_ptr() as *const c_void;
            build_table(&|code, uc| {
                let mut dead = 0u32;
                let mut chars = [0u16; 4];
                let mut len = 0usize;
                let err = UCKeyTranslate(
                    layout,
                    code,
                    KUC_KEY_ACTION_DOWN,
                    uc,
                    kbd_type,
                    KUC_NO_DEAD_KEYS_MASK,
                    &mut dead,
                    4,
                    &mut len,
                    chars.as_mut_ptr(),
                );
                (err == 0 && len == 1).then(|| String::from_utf16_lossy(&chars[..1]))
            })
        }
    }

    pub fn on_main_thread() -> bool {
        // SAFETY: no arguments.
        unsafe { libc::pthread_main_np() == 1 }
    }

    /// Build the table from the current layout. Main thread only: Carbon's
    /// TIS calls assert there. Non-Latin layouts get the ASCII-capable
    /// layout's keys merged in, so Latin shortcuts (`cmd+c`) still resolve.
    pub fn warm_up() -> Result<String, String> {
        if !on_main_thread() {
            return Err("the keyboard layout is read on the main thread only".into());
        }
        // SAFETY: TIS copies are released below; properties are borrowed from them.
        unsafe {
            let kbd = LMGetKbdType() as u32;
            let src = TISCopyCurrentKeyboardLayoutInputSource();
            if src.is_null() {
                install("", HashMap::new());
                return Ok(String::new());
            }
            let id = (TISGetInputSourceProperty(src, kTISPropertyInputSourceID) as *const CFString)
                .as_ref()
                .map(|s| s.to_string())
                .unwrap_or_default();
            let mut next = table(src, kbd);
            CFRelease(src);
            let ascii = TISCopyCurrentASCIICapableKeyboardLayoutInputSource();
            if !ascii.is_null() {
                for (k, v) in table(ascii, kbd) {
                    next.entry(k).or_insert(v);
                }
                CFRelease(ascii);
            }
            install(&id, next);
            Ok(id)
        }
    }
}

#[cfg(target_os = "macos")]
pub use mac::{on_main_thread, warm_up};

#[cfg(test)]
mod tests {
    use super::*;

    /// A tiny fake layout: AZERTY's a/q swap, Shift+0 types "=", and a keypad
    /// "=" that must not win over it.
    fn azerty(code: u16, uc: u32) -> Option<String> {
        match (code, uc) {
            (0, 0) => Some("q".into()),
            (12, 0) => Some("a".into()),
            (29, 0) => Some("à".into()),
            (29, UC_SHIFT) => Some("0".into()),
            (44, UC_SHIFT) => Some("=".into()),
            (81, 0) => Some("=".into()),
            (36, 0) => Some("\r".into()),
            (5, UC_OPTION) => Some("ﬁ".into()),
            _ => None,
        }
    }

    #[test]
    fn layout_table_follows_the_layout_and_prefers_main_keys() {
        let t = build_table(&azerty);
        assert_eq!(t["a"], KeyStroke { code: 12, flags: 0 });
        assert_eq!(t["q"], KeyStroke { code: 0, flags: 0 });
        assert_eq!(
            t["0"],
            KeyStroke {
                code: 29,
                flags: keys::FLAG_SHIFT
            }
        );
        assert_eq!(
            t["="],
            KeyStroke {
                code: 44,
                flags: keys::FLAG_SHIFT
            },
            "main key layer beats the keypad"
        );
        assert!(
            !t.contains_key("\r"),
            "control characters are not typed keys"
        );
        assert_eq!(t["ﬁ"].flags, keys::FLAG_OPTION);
    }

    #[test]
    fn named_keys_keep_fixed_codes_and_characters_use_the_table() {
        install("test.azerty", build_table(&azerty));
        assert_eq!(resolve("a"), Some(KeyStroke { code: 12, flags: 0 }));
        assert_eq!(resolve("A"), Some(KeyStroke { code: 12, flags: 0 }));
        assert_eq!(resolve("return"), Some(KeyStroke { code: 36, flags: 0 }));
        assert_eq!(
            resolve("f12"),
            Some(KeyStroke {
                code: 111,
                flags: 0
            })
        );
        assert_eq!(resolve("z"), None, "no key types it on this layout");
        assert_eq!(current_layout_id(), "test.azerty");
        assert!(is_warm());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn warm_up_refuses_off_the_main_thread() {
        // cargo test threads are never the main thread.
        assert!(!on_main_thread());
        assert!(warm_up().is_err());
    }
}
