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
    /// Decision ("system one") model: auto | openai | local | same.
    pub decider: String,
    /// "Allow Drive mode".
    pub drive_consent: bool,
    pub confirm_risky: bool,
    /// Seconds a confirmation waits before it counts as no.
    pub countdown: u32,
    pub show_buddy: bool,
    /// "Show its work": open a site the way a person would (a new tab, typed
    /// in), not in one instant open. Background and Drive only.
    pub show_work: bool,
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
    /// How human the pointer and typing look: fast | natural | human.
    #[serde(default = "natural")]
    pub input_style: String,
    /// Fast mode: straight moves and quick typing (input_style is kept for
    /// when it is off), and plain clicks on named buttons skip the AI risk
    /// check. On unless turned off.
    #[serde(default = "on")]
    pub fast_mode: bool,
    /// Foreman mode: the model plans the task once, then fast steps run
    /// from what is on screen; the careful agent takes any step they can't.
    #[serde(default = "on")]
    pub foreman: bool,
}

fn natural() -> String {
    "natural".into()
}

fn on() -> bool {
    true
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            mode: "dry-run".into(),
            brain_url: DEFAULT_BRAIN_URL.into(),
            provider: "Demo".into(),
            model: "demo".into(),
            decider: "auto".into(),
            drive_consent: false,
            confirm_risky: true,
            countdown: 3,
            show_buddy: true,
            show_work: true,
            let_model_see_rustfall: false,
            onboarded: false,
            accepted_recipients: None,
            auto_start_brain: true,
            voice_on: true,
            voice_rate: 0.5,
            pointer_tolerance: "standard".into(),
            live_provider: "gemini-live:gemini-4-live".into(),
            input_style: natural(),
            fast_mode: true,
            foreman: true,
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

/// Atomic write (temp file + rename); directory 0700 and file 0600 (history
/// holds prompts and step text).
pub fn write_json<T: Serialize>(p: &Path, v: &T) {
    use std::io::Write;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
    let Ok(bytes) = serde_json::to_vec_pretty(v) else {
        return;
    };
    if let Some(dir) = p.parent() {
        let _ = std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir);
    }
    let tmp = p.with_extension("tmp");
    let written = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp).and_then(|mut f| {
        // A leftover temp file keeps its old mode on open.
        f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        f.write_all(&bytes)
    });
    if written.is_ok() {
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
        assert_eq!((old.provider.as_str(), old.countdown, old.decider.as_str()), ("Gemini", 3, "auto"));
        // A retired key (follow_cursor) is ignored, not an error.
        std::fs::write(dir.join("s.json"), r#"{"provider":"Gemini","follow_cursor":false}"#).unwrap();
        assert_eq!(store.load().provider, "Gemini");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn writes_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let dir = std::env::temp_dir().join(format!("ff-perm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let sub = dir.join("a/b");
        let f = sub.join("h.json");
        write_json(&f, &vec!["secret"]);
        assert_eq!((mode(&sub), mode(&f)), (0o700, 0o600));
        // A loose leftover temp file is tightened, and so is the result.
        let tmp = f.with_extension("tmp");
        std::fs::write(&tmp, "x").unwrap();
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o644)).unwrap();
        write_json(&f, &vec!["again"]);
        assert_eq!(mode(&f), 0o600);
        assert_eq!(read_json::<Vec<String>>(&f).unwrap(), vec!["again"]);
        let _ = std::fs::remove_dir_all(dir);
    }
}
