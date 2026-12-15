//! Which brain to start, with which provider and keys, and what to tell the
//! user when it fails. Pure: ported from `FreefallCore/BrainLaunch.swift`.
//! The process itself is [`crate::brain_process`].
//!
//! Today the app starts the Python brain that `brain.json` points at
//! (`python -m freefall.cli serve ...`). `brain.json` may also name a native
//! brain binary (`"brain": "/path/to/freefall"`), which is started as
//! `freefall serve --host H --port P --provider SPEC`, and an app bundle that
//! ships one at `Contents/MacOS/freefall` uses it when nothing else is found.

use std::collections::{BTreeMap, HashMap};
use std::hash::{BuildHasher, Hash, Hasher};
use std::path::Path;
use std::sync::OnceLock;

use freefall_client_core::protocol::Mode;
use serde::{Deserialize, Serialize};

/// A provider the app offers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Provider {
    /// Shown in the UI and stored in the settings.
    pub name: &'static str,
    /// The brain's spec prefix.
    pub vendor: &'static str,
    /// Keychain account = env var name.
    pub key_account: Option<&'static str>,
    pub default_model: &'static str,
    pub key_hint: &'static str,
}

impl Provider {
    /// Replays a fixed script without looking at the screen: dry run only.
    pub fn scripted(&self) -> bool {
        self.vendor == "fake"
    }
}

pub const CHATGPT_PROVIDER_NAME: &str = "ChatGPT plan";

pub const PROVIDERS: [Provider; 7] = [
    Provider {
        name: "OpenRouter",
        vendor: "openrouter",
        key_account: Some("OPENROUTER_API_KEY"),
        default_model: "google/gemini-3.1-flash-lite",
        key_hint: "One key for many models: openrouter.ai/keys",
    },
    Provider {
        name: "OpenAI",
        vendor: "openai",
        key_account: Some("OPENAI_API_KEY"),
        default_model: "gpt-6-luna",
        key_hint: "platform.openai.com/api-keys",
    },
    Provider {
        name: "Anthropic",
        vendor: "anthropic",
        key_account: Some("ANTHROPIC_API_KEY"),
        default_model: "claude-haiku-5-5",
        key_hint: "console.anthropic.com/settings/keys",
    },
    Provider {
        name: "Gemini",
        vendor: "gemini",
        key_account: Some("GEMINI_API_KEY"),
        default_model: "gemini-3.1-flash-lite",
        key_hint: "aistudio.google.com/apikey",
    },
    Provider {
        name: "Local",
        vendor: "ollama",
        key_account: None,
        default_model: "qwen2.5vl:7b",
        key_hint: "Runs on this Mac with Ollama, no key needed",
    },
    Provider {
        name: CHATGPT_PROVIDER_NAME,
        vendor: "chatgpt",
        key_account: None,
        default_model: "default",
        key_hint: "Uses your own Codex CLI (codex login), no API key",
    },
    Provider {
        name: "Demo",
        vendor: "fake",
        key_account: None,
        default_model: "demo",
        key_hint: "A scripted model for a first look: no key, no network",
    },
];

/// The provider by name (any case); the first one when unknown.
pub fn provider(name: &str) -> Provider {
    PROVIDERS
        .iter()
        .copied()
        .find(|p| p.name.eq_ignore_ascii_case(name))
        .unwrap_or(PROVIDERS[0])
}

/// Every Keychain account the app can store.
pub fn key_accounts() -> Vec<&'static str> {
    PROVIDERS.iter().filter_map(|p| p.key_account).collect()
}

/// The mode a session really gets: the Demo model is always a dry run (its
/// script would click blindly), and Drive without consent falls back to
/// Background. (Guide is not a client mode yet; see the report.)
pub fn effective_mode(requested: Mode, provider_name: &str, drive_consent: bool) -> Mode {
    if provider(provider_name).scripted() {
        return Mode::DryRun;
    }
    if requested == Mode::Drive && !drive_consent {
        return Mode::Background;
    }
    requested
}

/// The accounts handed to the brain the app starts: the selected provider's
/// key, the Live model's key, and the OpenAI key (speech-to-text and the
/// safety checker). Other saved keys stay in the Keychain.
pub fn brain_key_accounts(provider_name: &str, live_provider: &str) -> Vec<&'static str> {
    let live_vendor = live_provider.split(':').next().unwrap_or("").to_lowercase();
    let live_key = match live_vendor.as_str() {
        "gemini-live" | "gemini" => Some("GEMINI_API_KEY"),
        "openai-realtime" | "realtime" | "openai" => Some("OPENAI_API_KEY"),
        _ => None,
    };
    let mut out = Vec::new();
    for a in [
        provider(provider_name).key_account,
        live_key,
        Some("OPENAI_API_KEY"),
    ]
    .into_iter()
    .flatten()
    {
        if !out.contains(&a) {
            out.push(a);
        }
    }
    out
}

/// Environment for the brain the app starts: the app's own, plus the
/// Keychain keys (child only; never arguments, files or the WebSocket), plus
/// the key names so the brain can say where a key came from, plus the
/// exit-with-app switch (the brain quits when its stdin closes).
pub fn child_environment(
    base: &HashMap<String, String>,
    keys: &HashMap<String, String>,
) -> HashMap<String, String> {
    let mut env = base.clone();
    let mut names: Vec<&String> = keys
        .iter()
        .filter(|(_, v)| !v.is_empty())
        .map(|(k, _)| k)
        .collect();
    names.sort();
    for k in &names {
        env.insert((*k).clone(), keys[*k].clone());
    }
    env.insert(
        "FREEFALL_APP_KEYS".into(),
        names
            .iter()
            .map(|s| s.as_str())
            .collect::<Vec<_>>()
            .join(","),
    );
    env.insert("FREEFALL_EXIT_WITH_APP".into(), "1".into());
    env.insert("PYTHONUNBUFFERED".into(), "1".into());
    env
}

/// In-memory fingerprint of the keys a brain was started with, so a changed
/// key restarts it. Seeded per process; never persisted.
pub fn fingerprint(keys: &HashMap<String, String>) -> u64 {
    static SEED: OnceLock<std::collections::hash_map::RandomState> = OnceLock::new();
    let mut h = SEED.get_or_init(Default::default).build_hasher();
    let sorted: BTreeMap<&String, &String> = keys.iter().filter(|(_, v)| !v.is_empty()).collect();
    for (k, v) in sorted {
        k.hash(&mut h);
        v.hash(&mut h);
    }
    h.finish()
}

/// Plain words when the app talks to a brain it did not start.
pub fn external_brain_note(brain_url: &str, provider_name: &str, key_saved: bool) -> String {
    let p = provider(provider_name);
    let mut note = format!("Using the brain already running at {brain_url}.");
    if let (Some(account), true) = (p.key_account, key_saved) {
        note += &format!(
            " Your {} key is saved in Freefall, but this brain was started outside the app and uses its own environment ({account}).",
            p.name
        );
    }
    note
}

fn token_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || "._~+/=-".contains(c)
}

fn key_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-'
}

fn word_start(s: &str, i: usize) -> bool {
    s[..i]
        .chars()
        .next_back()
        .is_none_or(|c| !(c.is_alphanumeric() || c == '_'))
}

/// Scrub key values and common token shapes from text shown in the UI:
/// the given secrets (8+ chars), `Bearer`/`Basic` credentials, `sk-...` and
/// `AIza...` keys, and `key=`/`token=` query values.
pub fn redact(text: &str, secrets: &[&str]) -> String {
    let mut t = text.to_string();
    for s in secrets.iter().filter(|s| s.chars().count() >= 8) {
        t = t.replace(s, "[redacted]");
    }
    let mut out = String::with_capacity(t.len());
    let lower = t.to_ascii_lowercase();
    let mut i = 0;
    while i < t.len() {
        let rest = &t[i..];
        let lrest = &lower[i..];
        let at_word = word_start(&t, i);
        // Bearer / Basic <token of 6+>
        if at_word
            && let Some(scheme) = ["bearer", "basic"]
                .into_iter()
                .find(|w| lrest.starts_with(w))
        {
            let after = &rest[scheme.len()..];
            let ws = after.len() - after.trim_start().len();
            let tok = after[ws..]
                .chars()
                .take_while(|c| token_char(*c))
                .map(char::len_utf8)
                .sum::<usize>();
            if ws > 0 && tok >= 6 {
                out.push_str(&rest[..scheme.len()]);
                out.push_str(" [redacted]");
                i += scheme.len() + ws + tok;
                continue;
            }
        }
        // sk-<8+>, AIza<30+>
        if at_word {
            let hit = [("sk-", 8usize), ("aiza", 30)]
                .into_iter()
                .find_map(|(prefix, min)| {
                    let n = lrest
                        .strip_prefix(prefix)
                        .map(|r| r.chars().take_while(|c| key_char(*c)).count())?;
                    (n >= min).then_some(prefix.len() + n)
                });
            if let Some(len) = hit {
                out.push_str("[redacted]");
                i += len;
                continue;
            }
        }
        // ?key= &api_key= &access-token= &token=
        if rest.starts_with('?') || rest.starts_with('&') {
            let names = [
                "key=",
                "apikey=",
                "api_key=",
                "api-key=",
                "access_token=",
                "access-token=",
                "token=",
            ];
            if let Some(name) = names.into_iter().find(|n| lrest[1..].starts_with(n)) {
                let head = 1 + name.len();
                let n = rest[head..]
                    .chars()
                    .take_while(|c| !(*c == '&' || c.is_whitespace() || *c == '"' || *c == '\''))
                    .map(char::len_utf8)
                    .sum::<usize>();
                if n > 0 {
                    out.push_str(&rest[..head]);
                    out.push_str("[redacted]");
                    i += head + n;
                    continue;
                }
            }
        }
        let c = rest.chars().next().unwrap();
        out.push(c);
        i += c.len_utf8();
    }
    out
}

/// "OpenRouter" + "google/gemini-3.1-flash-lite" -> "openrouter:google/gemini-3.1-flash-lite".
pub fn spec(provider_name: &str, model: &str) -> String {
    let p = provider(provider_name);
    let m = model.trim();
    format!(
        "{}:{}",
        p.vendor,
        if m.is_empty() { p.default_model } else { m }
    )
}

struct UrlParts<'a> {
    scheme: &'a str,
    host: &'a str,
    port: Option<&'a str>,
    fragment: bool,
}

fn split_url(s: &str) -> Option<UrlParts<'_>> {
    let (scheme, rest) = s.split_once("://")?;
    let fragment = rest.contains('#');
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let authority = authority.rsplit_once('@').map_or(authority, |(_, a)| a);
    let (host, port) = if let Some(v6) = authority.strip_prefix('[') {
        let (h, tail) = v6.split_once(']')?;
        (h, tail.strip_prefix(':'))
    } else {
        match authority.rsplit_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (authority, None),
        }
    };
    Some(UrlParts {
        scheme,
        host,
        port,
        fragment,
    })
}

/// The brain URL from settings when it is an absolute ws:// or wss:// URL.
pub fn session_url(value: &str) -> Option<String> {
    let t = value.trim();
    let u = split_url(t)?;
    if !["ws", "wss"].contains(&u.scheme.to_ascii_lowercase().as_str())
        || u.host.is_empty()
        || u.fragment
    {
        return None;
    }
    if let Some(p) = u.port
        && !matches!(p.parse::<u32>(), Ok(1..=65535))
    {
        return None;
    }
    Some(t.to_string())
}

/// Host and port when the brain URL points at this Mac (the only case the app starts a brain).
pub fn local_endpoint(url: &str) -> Option<(String, u16)> {
    let u = split_url(url)?;
    let host = u.host.to_ascii_lowercase();
    if !["127.0.0.1", "localhost", "::1"].contains(&host.as_str()) {
        return None;
    }
    let port = match u.port {
        Some(p) => p.parse().ok()?,
        None => 8765,
    };
    Some((
        if host == "localhost" {
            "127.0.0.1".into()
        } else {
            host
        },
        port,
    ))
}

/// Where `make app` / `scripts/install.sh` recorded the brain (`brain.json`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Install {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub python: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root: Option<String>,
    /// A native brain binary (`freefall serve`), preferred when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub brain: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Command {
    pub executable: String,
    pub arguments: Vec<String>,
}

pub const NOT_INSTALLED_MESSAGE: &str =
    "Freefall could not find its brain. In the Freefall folder, run: make app";

/// The repo root when the app runs from `<root>/app/build/Freefall.app`.
pub fn root_next_to(bundle_path: &str) -> String {
    let p = Path::new(bundle_path);
    p.parent()
        .and_then(Path::parent)
        .and_then(Path::parent)
        .map(|r| r.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Pick the command: the native brain `brain.json` names, then the recorded
/// venv Python, then the venv next to the app, then `uv run` in the repo,
/// then a native brain inside the app bundle. `exists` is injected for tests.
pub fn command(
    install: Option<&Install>,
    bundle_path: &str,
    uv_candidates: &[String],
    host: &str,
    port: u16,
    provider_spec: &str,
    exists: &dyn Fn(&str) -> bool,
) -> Result<Command, String> {
    let serve_args = |prefix: &[&str]| -> Vec<String> {
        prefix
            .iter()
            .map(|s| s.to_string())
            .chain(
                [
                    "serve",
                    "--host",
                    host,
                    "--port",
                    &port.to_string(),
                    "--provider",
                    provider_spec,
                ]
                .map(String::from),
            )
            .collect()
    };
    if let Some(bin) = install
        .and_then(|i| i.brain.as_deref())
        .filter(|b| exists(b))
    {
        return Ok(Command {
            executable: bin.into(),
            arguments: serve_args(&[]),
        });
    }
    let near = root_next_to(bundle_path);
    let roots: Vec<String> = [install.and_then(|i| i.root.clone()), Some(near)]
        .into_iter()
        .flatten()
        .filter(|r| exists(&format!("{r}/pyproject.toml")))
        .collect();
    let pythons = install
        .and_then(|i| i.python.clone())
        .into_iter()
        .chain(roots.iter().map(|r| format!("{r}/.venv/bin/python")));
    for py in pythons {
        if exists(&py) {
            return Ok(Command {
                executable: py,
                arguments: serve_args(&["-m", "freefall.cli"]),
            });
        }
    }
    if let (Some(root), Some(uv)) = (roots.first(), uv_candidates.iter().find(|u| exists(u))) {
        return Ok(Command {
            executable: uv.clone(),
            arguments: serve_args(&[
                "run",
                "--quiet",
                "--project",
                root,
                "python",
                "-m",
                "freefall.cli",
            ]),
        });
    }
    let bundled = format!("{bundle_path}/Contents/MacOS/freefall");
    if exists(&bundled) {
        return Ok(Command {
            executable: bundled,
            arguments: serve_args(&[]),
        });
    }
    Err(NOT_INSTALLED_MESSAGE.into())
}

/// The tail of the brain's log as one plain sentence.
pub fn explain(log_tail: &str, port: u16) -> String {
    let t = log_tail;
    if t.contains("No module named") || t.contains("ModuleNotFoundError") {
        return "The brain's Python setup is incomplete. In the Freefall folder, run: make app"
            .into();
    }
    if t.contains("already in use")
        || t.contains("Address already in use")
        || t.contains("Errno 48")
    {
        return format!(
            "Port {port} is taken by another program. Quit it, or change the brain URL in Settings."
        );
    }
    if t.contains("must be private") {
        return "The folder ~/.freefall is shared with other users. Run: chmod 700 ~/.freefall"
            .into();
    }
    if t.contains("requires a different Python") || t.contains("SyntaxError") {
        return "The brain needs Python 3.11 or newer. Run: make app".into();
    }
    if let Some(last) = t.lines().map(str::trim).rfind(|l| !l.is_empty()) {
        return format!(
            "The brain stopped: {}",
            last.chars().take(160).collect::<String>()
        );
    }
    "The brain did not start. See ~/Library/Logs/Freefall/brain.log".into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn provider_spec_uses_model_or_default() {
        assert_eq!(
            spec("OpenRouter", "google/gemini-3.1-flash-lite"),
            "openrouter:google/gemini-3.1-flash-lite"
        );
        assert_eq!(spec("Anthropic", "  "), "anthropic:claude-haiku-5-5");
        assert_eq!(spec("Local", "llava"), "ollama:llava");
        assert_eq!(spec("Demo", ""), "fake:demo");
        assert_eq!(spec("openai", "gpt-6-luna"), "openai:gpt-6-luna");
        assert_eq!(
            key_accounts(),
            [
                "OPENROUTER_API_KEY",
                "OPENAI_API_KEY",
                "ANTHROPIC_API_KEY",
                "GEMINI_API_KEY"
            ]
        );
        assert_eq!(provider("Demo").key_account, None);
    }

    #[test]
    fn brain_gets_the_selected_providers_key_not_every_key() {
        assert_eq!(
            brain_key_accounts("OpenRouter", "gemini-live:gemini-4-live"),
            ["OPENROUTER_API_KEY", "GEMINI_API_KEY", "OPENAI_API_KEY"]
        );
        assert_eq!(
            brain_key_accounts("Anthropic", "openai-realtime:gpt-realtime"),
            ["ANTHROPIC_API_KEY", "OPENAI_API_KEY"]
        );
        assert_eq!(
            brain_key_accounts("Demo", "gemini-live:x"),
            ["GEMINI_API_KEY", "OPENAI_API_KEY"]
        );
        assert!(!brain_key_accounts("OpenAI", "openai:x").contains(&"OPENROUTER_API_KEY"));
    }

    #[test]
    fn child_environment_carries_keys_and_only_their_names() {
        let fake = format!("sk-or-v1-{}", "x".repeat(16));
        let env = child_environment(
            &map(&[("PATH", "/usr/bin"), ("OPENAI_API_KEY", "inherited")]),
            &map(&[("OPENROUTER_API_KEY", &fake), ("OPENAI_API_KEY", "")]),
        );
        assert_eq!(env["OPENROUTER_API_KEY"], fake);
        assert_eq!(
            env["OPENAI_API_KEY"], "inherited",
            "an empty Keychain value never blanks the environment"
        );
        assert_eq!(env["FREEFALL_APP_KEYS"], "OPENROUTER_API_KEY");
        assert_eq!(
            (
                env["FREEFALL_EXIT_WITH_APP"].as_str(),
                env["PYTHONUNBUFFERED"].as_str(),
                env["PATH"].as_str()
            ),
            ("1", "1", "/usr/bin")
        );
        assert_eq!(
            child_environment(&HashMap::new(), &HashMap::new())["FREEFALL_APP_KEYS"],
            ""
        );
    }

    #[test]
    fn key_fingerprint_changes_with_the_key() {
        let a = fingerprint(&map(&[("OPENROUTER_API_KEY", "one")]));
        assert_eq!(
            a,
            fingerprint(&map(&[
                ("OPENROUTER_API_KEY", "one"),
                ("OPENAI_API_KEY", "")
            ]))
        );
        assert_ne!(a, fingerprint(&map(&[("OPENROUTER_API_KEY", "two")])));
        assert_ne!(a, fingerprint(&HashMap::new()));
    }

    #[test]
    fn external_brain_note_says_keys_stay_in_the_app() {
        let n = external_brain_note("ws://127.0.0.1:8765/v1/session", "OpenRouter", true);
        assert!(
            n.contains("already running")
                && n.contains("started outside the app")
                && n.contains("OPENROUTER_API_KEY")
        );
        assert!(!external_brain_note("u", "OpenRouter", false).contains("outside the app"));
        assert!(!external_brain_note("u", "Demo", true).contains("key"));
    }

    #[test]
    fn redact_scrubs_keys_and_token_shapes() {
        let key = "plain-synthetic-value-42";
        let t = redact(
            &format!("bad {key} Bearer abcdef123456 sk-or-v1-abcdef123 ?key=AIzaXYZ&alt=sse"),
            &[key, "short"],
        );
        assert!(
            !t.contains(key)
                && !t.contains("abcdef123456")
                && !t.contains("sk-or")
                && !t.contains("AIzaXYZ"),
            "{t}"
        );
        assert!(
            t.contains("Bearer [redacted]") && t.contains("alt=sse") && t.starts_with("bad "),
            "{t}"
        );
        let g = format!("x AIza{} y", "A".repeat(32));
        assert_eq!(redact(&g, &[]), "x [redacted] y");
        assert_eq!(
            redact("task-sk-1 and sk-short", &[]),
            "task-sk-1 and sk-short"
        );
        assert_eq!(redact("basic idea", &[]), "basic idea");
    }

    #[test]
    fn demo_model_always_gets_a_dry_run() {
        for requested in [Mode::DryRun, Mode::Background, Mode::Drive] {
            for consent in [false, true] {
                assert_eq!(effective_mode(requested, "Demo", consent), Mode::DryRun);
            }
        }
        assert!(provider("Demo").scripted());
        assert_eq!(
            PROVIDERS
                .iter()
                .filter(|p| p.scripted())
                .map(|p| p.name)
                .collect::<Vec<_>>(),
            ["Demo"]
        );
        assert_eq!(effective_mode(Mode::Drive, "OpenAI", true), Mode::Drive);
        assert_eq!(
            effective_mode(Mode::Drive, "OpenAI", false),
            Mode::Background
        );
        assert_eq!(
            effective_mode(Mode::Background, "Local", false),
            Mode::Background
        );
        assert_eq!(effective_mode(Mode::DryRun, "Gemini", true), Mode::DryRun);
    }

    #[test]
    fn only_local_urls_are_started_and_brain_urls_are_checked() {
        assert_eq!(
            local_endpoint("ws://127.0.0.1:8765/v1/session"),
            Some(("127.0.0.1".into(), 8765))
        );
        assert_eq!(
            local_endpoint("ws://localhost:9000/v1/session"),
            Some(("127.0.0.1".into(), 9000))
        );
        assert_eq!(local_endpoint("ws://localhost/v1/session").unwrap().1, 8765);
        assert_eq!(
            local_endpoint("ws://[::1]:8800/v1/session"),
            Some(("::1".into(), 8800))
        );
        assert_eq!(local_endpoint("wss://brain.example.com/v1/session"), None);
        assert_eq!(local_endpoint("not a url"), None);
        for bad in [
            "",
            "local-brain",
            "http://localhost:8765/v1/session",
            "ws:/v1/session",
            "ws://localhost:99999",
        ] {
            assert_eq!(session_url(bad), None, "{bad}");
        }
        for good in [
            "ws://127.0.0.1:8765/v1/session",
            "wss://brain.example/v1/session",
        ] {
            assert_eq!(session_url(&format!(" {good} \n")).as_deref(), Some(good));
        }
    }

    const APP: &str = "/src/freefall/app/build/Freefall.app";

    fn cmd(install: Option<Install>, files: &[&str]) -> Result<Command, String> {
        let uv = [
            "/u/.local/bin/uv".to_string(),
            "/opt/homebrew/bin/uv".to_string(),
        ];
        command(
            install.as_ref(),
            APP,
            &uv,
            "127.0.0.1",
            8765,
            "fake:demo",
            &|p| files.contains(&p),
        )
    }

    #[test]
    fn prefers_recorded_venv_then_venv_next_to_the_app() {
        assert_eq!(root_next_to(APP), "/src/freefall");
        let recorded = cmd(
            Some(Install {
                python: Some("/x/.venv/bin/python".into()),
                root: Some("/x".into()),
                brain: None,
            }),
            &["/x/.venv/bin/python", "/x/pyproject.toml"],
        )
        .unwrap();
        assert_eq!(recorded.executable, "/x/.venv/bin/python");
        assert_eq!(
            recorded.arguments,
            [
                "-m",
                "freefall.cli",
                "serve",
                "--host",
                "127.0.0.1",
                "--port",
                "8765",
                "--provider",
                "fake:demo"
            ]
        );
        let near = cmd(
            None,
            &[
                "/src/freefall/pyproject.toml",
                "/src/freefall/.venv/bin/python",
            ],
        )
        .unwrap();
        assert_eq!(near.executable, "/src/freefall/.venv/bin/python");
    }

    #[test]
    fn falls_back_to_uv_then_explains() {
        let uv = cmd(
            None,
            &["/src/freefall/pyproject.toml", "/opt/homebrew/bin/uv"],
        )
        .unwrap();
        assert_eq!(uv.executable, "/opt/homebrew/bin/uv");
        assert_eq!(
            &uv.arguments[..5],
            ["run", "--quiet", "--project", "/src/freefall", "python"]
        );
        assert_eq!(
            cmd(None, &["/opt/homebrew/bin/uv"]),
            Err(NOT_INSTALLED_MESSAGE.into())
        );
        assert_eq!(
            cmd(
                Some(Install {
                    python: Some("/gone/python".into()),
                    ..Default::default()
                }),
                &[]
            ),
            Err(NOT_INSTALLED_MESSAGE.into())
        );
    }

    #[test]
    fn a_native_brain_is_launched_as_freefall_serve() {
        let native = Install {
            brain: Some("/opt/freefall/bin/freefall".into()),
            python: Some("/x/.venv/bin/python".into()),
            root: None,
        };
        let c = cmd(
            Some(native.clone()),
            &["/opt/freefall/bin/freefall", "/x/.venv/bin/python"],
        )
        .unwrap();
        assert_eq!(c.executable, "/opt/freefall/bin/freefall");
        assert_eq!(
            c.arguments,
            [
                "serve",
                "--host",
                "127.0.0.1",
                "--port",
                "8765",
                "--provider",
                "fake:demo"
            ]
        );
        // Named but missing: the Python brain as before.
        assert_eq!(
            cmd(Some(native), &["/x/.venv/bin/python"])
                .unwrap()
                .executable,
            "/x/.venv/bin/python"
        );
        // Nothing recorded, a bundle that ships one.
        let bundled = format!("{APP}/Contents/MacOS/freefall");
        assert_eq!(cmd(None, &[&bundled]).unwrap().executable, bundled);
        let json: Install = serde_json::from_str(r#"{"python":"/p","root":"/r"}"#).unwrap();
        assert_eq!(
            json,
            Install {
                python: Some("/p".into()),
                root: Some("/r".into()),
                brain: None
            }
        );
    }

    #[test]
    fn explains_common_failures_in_plain_words() {
        assert!(
            explain("ModuleNotFoundError: No module named 'websockets'", 8765).contains("make app")
        );
        assert!(
            explain("error: port 8765 is already in use.", 8765).starts_with("Port 8765 is taken")
        );
        assert!(
            explain("PermissionError: ~/.freefall must be private (0700)", 1).contains("chmod 700")
        );
        assert_eq!(
            explain("boom\nValueError: bad provider\n\n", 1),
            "The brain stopped: ValueError: bad provider"
        );
        assert!(explain("", 1).contains("brain.log"));
    }
}
