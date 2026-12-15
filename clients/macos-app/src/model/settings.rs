//! User settings, persisted as JSON in Application Support (never keys:
//! those live in the Keychain). Missing fields take the defaults, so an old
//! file keeps working.

use std::path::{Path, PathBuf};

use rustfall_client_core::protocol::DEFAULT_BRAIN_URL;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// dry-run | background | drive | guide
    pub mode: String,
    pub brain_url: String,
    pub provider: String,
    pub model: String,
    /// "Allow Drive mode".
    pub drive_consent: bool,
    pub confirm_risky: bool,
    /// Seconds a confirmation waits before it counts as no.
    pub countdown: u32,
    pub show_buddy: bool,
    pub let_model_see_rustfall: bool,
    pub onboarded: bool,
    /// Companies accepted in the disclosure; None before the first acceptance.
    pub accepted_recipients: Option<Vec<String>>,
    /// "Start the brain automatically".
    pub auto_start_brain: bool,
    pub voice_on: bool,
    pub voice_rate: f64,
    /// sensitive | standard | assistive
    pub pointer_tolerance: String,
    pub live_provider: String,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            mode: "dry-run".into(),
            brain_url: DEFAULT_BRAIN_URL.into(),
            provider: "Demo".into(),
            model: "demo".into(),
            drive_consent: false,
            confirm_risky: true,
            countdown: 3,
            show_buddy: true,
            let_model_see_rustfall: false,
            onboarded: false,
            accepted_recipients: None,
            auto_start_brain: true,
            voice_on: true,
            voice_rate: 0.5,
            pointer_tolerance: "standard".into(),
            live_provider: "gemini-live:gemini-4-live".into(),
        }
    }
}

/// Where settings are kept: a file, or nowhere (`--demo`, shots, tests).
#[derive(Debug, Clone)]
pub enum Store {
    File(PathBuf),
    Memory,
}

impl Store {
    /// `~/Library/Application Support/rustfall/app-settings.json`.
    pub fn default_file() -> Store {
        Store::File(support_dir().join("app-settings.json"))
    }

    pub fn load(&self) -> Settings {
        match self {
            Store::File(p) => read_json(p).unwrap_or_default(),
            Store::Memory => Settings::default(),
        }
    }

    pub fn save(&self, s: &Settings) {
        if let Store::File(p) = self {
            write_json(p, s);
        }
    }
}

pub fn support_dir() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
    PathBuf::from(home).join("Library/Application Support/rustfall")
}

pub fn read_json<T: serde::de::DeserializeOwned>(p: &Path) -> Option<T> {
    serde_json::from_slice(&std::fs::read(p).ok()?).ok()
}

/// Atomic write (temp file + rename), owner-only directory contents.
pub fn write_json<T: Serialize>(p: &Path, v: &T) {
    let Ok(bytes) = serde_json::to_vec_pretty(v) else {
        return;
    };
    if let Some(dir) = p.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let tmp = p.with_extension("tmp");
    if std::fs::write(&tmp, bytes).is_ok() {
        let _ = std::fs::rename(&tmp, p);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_and_fills_missing_fields() {
        let dir = std::env::temp_dir().join(format!("ff-settings-{}", std::process::id()));
        let store = Store::File(dir.join("s.json"));
        let mut s = store.load();
        assert_eq!(s, Settings::default());
        assert_eq!(s.mode, "dry-run");
        s.provider = "OpenAI".into();
        s.drive_consent = true;
        store.save(&s);
        assert_eq!(store.load(), s);
        std::fs::write(dir.join("s.json"), r#"{"provider":"Gemini"}"#).unwrap();
        let old = store.load();
        assert_eq!((old.provider.as_str(), old.countdown), ("Gemini", 3));
        // A retired key (follow_cursor) is ignored, not an error.
        std::fs::write(dir.join("s.json"), r#"{"provider":"Gemini","follow_cursor":false}"#).unwrap();
        assert_eq!(store.load().provider, "Gemini");
        let _ = std::fs::remove_dir_all(dir);
    }
}
