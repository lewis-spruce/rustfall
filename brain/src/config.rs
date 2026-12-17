//! Typed configuration from TOML + environment + CLI overrides.
//!
//! Lookup order (later wins): defaults, ~/.config/rustfall/config.toml,
//! ./rustfall.toml, environment (RUSTFALL_*), CLI flags. The
//! working-directory file may not set keys, endpoints or safety settings
//! (`CWD_CONFIG_UNTRUSTED`).
//!
//! API keys are never stored in config. Config only names the environment
//! variable that holds each key, so `secret-run exec --use NAME` style
//! injection works without the key touching disk.

use std::collections::BTreeMap;
use std::net::IpAddr;
use std::path::{Path, PathBuf};

use crate::env::{EnvRef, process, strerror};
use crate::error::{Error, Result};
use crate::pyfmt::{J, py_float_repr, py_repr};

/// Run budget defaults: the one source for `Config` and `BrainConfig`.
/// Room for long tasks: a whole game of chess is over a hundred turns, and
/// 40 turns or 10 minutes ended them half way. The stuck check ends a run
/// that stops making progress long before this.
pub const DEFAULT_MAX_TURNS: i64 = 200;
pub const DEFAULT_MAX_SECONDS: f64 = 1800.0;
/// Room for a reasoning model's thinking as well as its lines: at 600 a long
/// think ended the reply before any command.
pub const DEFAULT_MAX_TOKENS: i64 = 1500;
pub const DEFAULT_FRAMES_PER_TURN: i64 = 1;
pub const DEFAULT_APP_RESPONSE_TIMEOUT_S: f64 = 1.5;

/// vendor -> env var names tried in order
pub const DEFAULT_KEY_ENVS: &[(&str, &[&str])] = &[
    ("openai", &["OPENAI_API_KEY"]),
    ("anthropic", &["ANTHROPIC_API_KEY", "CLAUDE_API_KEY"]),
    ("gemini", &["GEMINI_API_KEY", "GOOGLE_API_KEY"]),
    ("openrouter", &["OPENROUTER_API_KEY"]),
    ("openai-compatible", &["OPENAI_COMPATIBLE_API_KEY"]),
    ("deepgram", &["DEEPGRAM_API_KEY"]),
    ("typesafe", &["TYPESAFE_API_KEY"]),
    ("dashscope", &["DASHSCOPE_API_KEY"]),
    // Bearer key of a dexter-server started with DEXTER_SERVER_KEY (optional).
    ("dexter", &["RUSTFALL_DEXTER_KEY"]),
];

pub const DEFAULT_BASE_URLS: &[(&str, &str)] = &[
    ("openai", "https://api.openai.com/v1"),
    ("anthropic", "https://api.anthropic.com/v1"),
    ("gemini", "https://generativelanguage.googleapis.com/v1beta"),
    ("openrouter", "https://openrouter.ai/api/v1"),
    ("ollama", "http://localhost:11434/v1"),
    ("lmstudio", "http://localhost:1234/v1"),
    ("vllm", "http://localhost:8000/v1"),
    ("openai-compatible", "http://localhost:8000/v1"),
];

const RUSTFALL_ENVS: &[(&str, &str)] = &[
    ("RUSTFALL_POINTER", "pointer"),
    ("RUSTFALL_DEXTER_URL", "dexter_url"),
    ("RUSTFALL_POINTER_GUARD_BOX", "pointer_guard_box"),
    ("RUSTFALL_DEXTER_ALLOW_CLEARTEXT", "dexter_allow_cleartext"),
];

/// A config file in the working directory can ride along with a cloned
/// repo. It may not reroute API traffic or screen frames, pick which env
/// vars are read as keys, weaken the safety check, or choose a program to
/// run (codex_bin), turn off the ask-first prompts (confirmations) or replace
/// the capture exclusions (exclude_bundle_ids). It may not move logs or the task store either
/// (runs_dir, log_sessions, data_dir): they hold prompts and typed text.
pub const CWD_CONFIG_UNTRUSTED: &[&str] = &[
    "base_urls",
    "keys",
    "key_envs",
    "decider",
    "risk_check",
    "risk_threshold",
    "risk_timeout_s",
    "pointer",
    "dexter_url",
    "dexter_allow_cleartext",
    "codex_bin",
    "confirmations",
    "exclude_bundle_ids",
    "runs_dir",
    "log_sessions",
    "data_dir",
];

fn is_loopback_host(host: &str) -> bool {
    if host.is_empty() {
        return false;
    }
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    let h = host.trim_start_matches('[').trim_end_matches(']');
    h.parse::<IpAddr>().map(|ip| ip.is_loopback()).unwrap_or(false)
}

/// The parts of a URL that `check_base_url` needs (urlsplit semantics).
pub struct UrlParts {
    pub scheme: String,
    pub netloc: String,
    pub host: Option<String>,
    pub port: Option<String>,
    pub has_userinfo: bool,
}

pub fn split_url(url: &str) -> UrlParts {
    let (scheme, rest) = match url.find("://") {
        Some(i) if url[..i].chars().all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c)) && i > 0 => {
            (url[..i].to_lowercase(), &url[i + 3..])
        }
        _ => (String::new(), url),
    };
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let netloc = rest[..end].to_string();
    let (userinfo, hostport) = match netloc.rfind('@') {
        Some(i) => (Some(&netloc[..i]), &netloc[i + 1..]),
        None => (None, netloc.as_str()),
    };
    let (host, port) = if let Some(stripped) = hostport.strip_prefix('[') {
        match stripped.find(']') {
            Some(i) => {
                let after = &stripped[i + 1..];
                (Some(stripped[..i].to_lowercase()), after.strip_prefix(':').map(str::to_string))
            }
            None => (Some(stripped.to_lowercase()), None),
        }
    } else {
        match hostport.rfind(':') {
            Some(i) => (Some(hostport[..i].to_lowercase()), Some(hostport[i + 1..].to_string())),
            None => (Some(hostport.to_lowercase()), None),
        }
    };
    let host = host.filter(|h| !h.is_empty());
    let has_userinfo = userinfo.is_some();
    UrlParts { scheme, netloc, host, port, has_userinfo }
}

/// Error for a provider URL that would leak keys or screenshots. The error
/// never echoes the URL, which may hold a credential.
pub fn check_base_url(vendor: &str, url: &str, env: &EnvRef) -> Result<()> {
    let parts = split_url(url);
    let v = py_repr(vendor);
    if let Some(p) = &parts.port {
        if !p.is_empty() && p.parse::<u16>().is_err() {
            return Err(Error::value(format!("base URL for {v} is not a valid URL")));
        }
    }
    if parts.has_userinfo || parts.netloc.contains('@') {
        return Err(Error::value(format!("base URL for {v} must not contain credentials")));
    }
    let Some(host) = parts.host.filter(|_| parts.scheme == "http" || parts.scheme == "https") else {
        return Err(Error::value(format!("base URL for {v} must be an http:// or https:// URL")));
    };
    if parts.scheme == "http" && !is_loopback_host(&host) && env.var("RUSTFALL_ALLOW_CLEARTEXT_BASE_URL").as_deref() != Some("1")
    {
        return Err(Error::value(format!(
            "base URL for {v} uses cleartext http:// to {}, which would send keys and screenshots unencrypted; \
             use https://, an SSH tunnel to a local port, or set RUSTFALL_ALLOW_CLEARTEXT_BASE_URL=1",
            py_repr(&host)
        )));
    }
    Ok(())
}

/// A config value, by the type of the field it sets.
#[derive(Debug, Clone, PartialEq)]
pub enum CVal {
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    List(Vec<String>),
}

impl CVal {
    fn to_json(&self) -> J {
        match self {
            CVal::Bool(b) => J::Bool(*b),
            CVal::Int(i) => J::Int(*i),
            CVal::Float(f) => J::Float(*f),
            CVal::Str(s) => J::Str(s.clone()),
            CVal::List(l) => J::Arr(l.iter().map(|s| J::Str(s.clone())).collect()),
        }
    }
}

macro_rules! config_fields {
    ($( $name:ident : $kind:ident ),* $(,)?) => {
        /// Field names in declaration order (key_envs and base_urls last).
        pub const FIELD_NAMES: &[&str] = &[$(stringify!($name)),*, "key_envs", "base_urls"];

        impl Config {
            pub fn get_field(&self, name: &str) -> Option<CVal> {
                match name {
                    $(stringify!($name) => Some(CVal::$kind(self.$name.clone())),)*
                    _ => None,
                }
            }

            fn set_field(&mut self, name: &str, v: CVal) {
                match (name, v) {
                    $((stringify!($name), CVal::$kind(x)) => self.$name = x,)*
                    _ => {}
                }
            }
        }
    };
}

#[derive(Clone)]
pub struct Config {
    pub provider: String,
    pub decider: String,
    pub dry_run: bool,
    // capture
    pub max_edge: i64,
    pub fps: f64,
    pub jpeg_quality: i64,
    /// mean abs diff (0..255) on a small gray thumbnail
    pub change_threshold: f64,
    /// keep a frame at least this often even if unchanged
    pub heartbeat_s: f64,
    pub ring_size: i64,
    /// 0 = display under the cursor, else index (1-based, main first)
    pub display: i64,
    pub exclude_bundle_ids: Vec<String>,
    // brain
    pub max_turns: i64,
    pub max_seconds: f64,
    pub max_tokens: i64,
    /// Planner reasoning effort for OpenAI reasoning models (gpt-5*, gpt-6*,
    /// o*): none | low | medium | high; "" = the model's default. Thinking
    /// tokens count against max_tokens and delay the first command.
    pub reasoning_effort: String,
    pub frames_per_turn: i64,
    pub app_response_timeout_s: f64,
    /// auto (per provider) | pixels | norm1000
    pub coordinate_space: String,
    // safety
    /// normalized 0..1; at or above needs confirmation
    pub risk_threshold: f64,
    pub risk_timeout_s: f64,
    /// "mutating" | "off"
    pub risk_check: String,
    /// Ask before irreversible, high-risk actions. False: never ask; deny
    /// rules still apply.
    pub confirmations: bool,
    // pointer lane
    pub pointer: String,
    pub dexter_url: String,
    pub pointer_max_seconds: f64,
    pub pointer_max_presses: i64,
    pub pointer_guard_box: String,
    pub dexter_allow_cleartext: bool,
    // voice
    pub stt: String,
    pub partial_every_s: f64,
    // live mode
    pub live_provider: String,
    pub grounder: String,
    pub live_silence_ms: i64,
    // ChatGPT plan (provider "chatgpt:")
    pub codex_bin: String,
    pub codex_effort: String,
    // storage
    pub runs_dir: String,
    pub log_sessions: bool,
    pub data_dir: String,
    pub key_envs: BTreeMap<String, Vec<String>>,
    pub base_urls: BTreeMap<String, String>,
    /// Where keys and RUSTFALL_* overrides are read from.
    pub env: EnvRef,
}

config_fields! {
    provider: Str, decider: Str, dry_run: Bool,
    max_edge: Int, fps: Float, jpeg_quality: Int, change_threshold: Float, heartbeat_s: Float, ring_size: Int,
    display: Int, exclude_bundle_ids: List,
    max_turns: Int, max_seconds: Float, max_tokens: Int, reasoning_effort: Str, frames_per_turn: Int, app_response_timeout_s: Float,
    coordinate_space: Str,
    risk_threshold: Float, risk_timeout_s: Float, risk_check: Str, confirmations: Bool,
    pointer: Str, dexter_url: Str, pointer_max_seconds: Float, pointer_max_presses: Int, pointer_guard_box: Str,
    dexter_allow_cleartext: Bool,
    stt: Str, partial_every_s: Float,
    live_provider: Str, grounder: Str, live_silence_ms: Int,
    codex_bin: Str, codex_effort: Str,
    runs_dir: Str, log_sessions: Bool, data_dir: Str,
}

impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.public_dict().dumps())
    }
}

impl Default for Config {
    fn default() -> Self {
        Self::with_env(process())
    }
}

impl Config {
    pub fn with_env(env: EnvRef) -> Self {
        let data_dir = env.home().join(".rustfall").to_string_lossy().into_owned();
        Config {
            provider: "openrouter:google/gemini-3.1-flash-lite".into(),
            decider: "openai:gpt-6-luna".into(),
            dry_run: true,
            max_edge: 1280,
            fps: 4.0,
            jpeg_quality: 70,
            change_threshold: 1.5,
            heartbeat_s: 2.0,
            ring_size: 8,
            display: 0,
            exclude_bundle_ids: Vec::new(),
            max_turns: DEFAULT_MAX_TURNS,
            max_seconds: DEFAULT_MAX_SECONDS,
            max_tokens: DEFAULT_MAX_TOKENS,
            reasoning_effort: "low".into(),
            frames_per_turn: DEFAULT_FRAMES_PER_TURN,
            app_response_timeout_s: DEFAULT_APP_RESPONSE_TIMEOUT_S,
            coordinate_space: "auto".into(),
            risk_threshold: 0.6,
            risk_timeout_s: 2.5,
            risk_check: "mutating".into(),
            confirmations: true,
            pointer: String::new(),
            dexter_url: String::new(),
            pointer_max_seconds: 20.0,
            pointer_max_presses: 2,
            pointer_guard_box: String::new(),
            dexter_allow_cleartext: false,
            stt: "openai:gpt-4o-mini-transcribe".into(),
            partial_every_s: 1.0,
            live_provider: "gemini-live:gemini-4-live".into(),
            grounder: "gemini-computer-use:gemini-3.5-flash-lite".into(),
            live_silence_ms: 300,
            codex_bin: String::new(),
            codex_effort: "low".into(),
            runs_dir: "runs".into(),
            log_sessions: false,
            data_dir,
            key_envs: DEFAULT_KEY_ENVS.iter().map(|(k, v)| (k.to_string(), v.iter().map(|s| s.to_string()).collect())).collect(),
            base_urls: DEFAULT_BASE_URLS.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
            env,
        }
    }

    // ---- secrets (never stored, read from env at call time) ----
    pub fn api_key(&self, vendor: &str) -> Option<String> {
        self.key_envs.get(vendor)?.iter().find_map(|name| self.env.var(name).filter(|v| !v.is_empty()))
    }

    /// Name of the env var that supplies the key (never the value).
    pub fn api_key_source(&self, vendor: &str) -> Option<String> {
        self.key_envs.get(vendor)?.iter().find(|name| self.env.var(name).is_some_and(|v| !v.is_empty())).cloned()
    }

    pub fn base_url(&self, vendor: &str) -> Result<String> {
        let env_name = format!("RUSTFALL_{}_BASE_URL", vendor.to_uppercase().replace('-', "_"));
        let env = self.env.var(&env_name).filter(|s| !s.is_empty());
        let url = env.or_else(|| self.base_urls.get(vendor).cloned()).unwrap_or_default();
        let url = url.trim_end_matches('/').to_string();
        if !url.is_empty() {
            check_base_url(vendor, &url, &self.env)?;
        }
        Ok(url)
    }

    pub fn set_key_env(&mut self, vendor: &str, env_name: &str) {
        crate::redact::remember_env(env_name); // its value is scrubbed from provider errors
        let envs = self.key_envs.entry(vendor.to_string()).or_default();
        envs.retain(|e| e != env_name);
        envs.insert(0, env_name.to_string());
    }

    /// Config for logs. Contains env var names only, never values.
    pub fn public_dict(&self) -> J {
        let mut j = J::obj();
        for name in FIELD_NAMES {
            match *name {
                "key_envs" => {
                    j.set("key_envs", J::Obj(self.key_envs.iter().map(|(k, v)| (k.clone(), J::from(v.clone()))).collect()))
                }
                "base_urls" => {
                    j.set("base_urls", J::Obj(self.base_urls.iter().map(|(k, v)| (k.clone(), J::Str(v.clone()))).collect()))
                }
                n => j.set(n, self.get_field(n).map(|v| v.to_json()).unwrap_or(J::Null)),
            }
        }
        j
    }
}

/// Python-style repr of a TOML value, for error messages.
pub fn toml_repr(v: &toml::Value) -> String {
    match v {
        toml::Value::String(s) => py_repr(s),
        toml::Value::Integer(i) => i.to_string(),
        toml::Value::Float(f) => py_float_repr(*f),
        toml::Value::Boolean(b) => if *b { "True" } else { "False" }.into(),
        toml::Value::Datetime(d) => d.to_string(),
        toml::Value::Array(a) => format!("[{}]", a.iter().map(toml_repr).collect::<Vec<_>>().join(", ")),
        toml::Value::Table(t) => {
            format!("{{{}}}", t.iter().map(|(k, v)| format!("{}: {}", py_repr(k), toml_repr(v))).collect::<Vec<_>>().join(", "))
        }
    }
}

/// Validate one TOML value against the field it sets. Ints are allowed for
/// float fields: TOML users write fps = 4, not 4.0.
fn checked(key: &str, current: &CVal, value: &toml::Value) -> Result<CVal> {
    let (expected, out) = match current {
        CVal::Bool(_) => ("a boolean", value.as_bool().map(CVal::Bool)),
        CVal::Int(_) => ("an integer", value.as_integer().map(CVal::Int)),
        CVal::Float(_) => (
            "a number",
            match value {
                toml::Value::Integer(i) => Some(CVal::Float(*i as f64)),
                toml::Value::Float(f) => Some(CVal::Float(*f)),
                _ => None,
            },
        ),
        CVal::Str(_) => ("a string", value.as_str().map(|s| CVal::Str(s.to_string()))),
        CVal::List(_) => (
            "a list of strings",
            value
                .as_array()
                .and_then(|a| a.iter().map(|i| i.as_str().map(str::to_string)).collect::<Option<Vec<_>>>().map(CVal::List)),
        ),
    };
    out.ok_or_else(|| Error::value(format!("config {} must be {expected}, got {}", py_repr(key), toml_repr(value))))
}

/// Apply TOML (or override) data in order.
pub fn apply(cfg: &mut Config, data: &toml::Table) -> Result<()> {
    for (key, value) in data {
        let key = key.replace('-', "_");
        if key == "keys" {
            if let Some(t) = value.as_table() {
                for (vendor, env_name) in t {
                    let name = env_name.as_str().map(str::to_string).unwrap_or_else(|| toml_repr(env_name));
                    cfg.set_key_env(vendor, &name);
                }
            }
        } else if key == "base_urls" {
            match value.as_table() {
                Some(t) => {
                    for (k, v) in t {
                        cfg.base_urls.insert(k.clone(), v.as_str().map(str::to_string).unwrap_or_else(|| toml_repr(v)));
                    }
                }
                None => {
                    return Err(Error::value(format!("config 'base_urls' must be a table, got {}", toml_repr(value))));
                }
            }
        } else if key == "key_envs" {
            match value.as_table() {
                Some(t) => {
                    // A key_envs table replaces the whole map, as before.
                    cfg.key_envs = t
                        .iter()
                        .map(|(k, v)| {
                            let names = v
                                .as_array()
                                .map(|a| {
                                    a.iter().map(|i| i.as_str().map(str::to_string).unwrap_or_else(|| toml_repr(i))).collect()
                                })
                                .unwrap_or_default();
                            (k.clone(), names)
                        })
                        .collect();
                }
                None => {
                    return Err(Error::value(format!("config 'key_envs' must be a table, got {}", toml_repr(value))));
                }
            }
        } else if let Some(current) = cfg.get_field(&key) {
            let v = checked(&key, &current, value)?;
            cfg.set_field(&key, v);
        }
    }
    Ok(())
}

fn coerce(current: &CVal, raw: &str) -> Result<CVal> {
    Ok(match current {
        CVal::Bool(_) => CVal::Bool(matches!(raw.to_lowercase().as_str(), "1" | "true" | "yes" | "on")),
        CVal::Int(_) => CVal::Int(
            raw.trim()
                .replace('_', "")
                .parse()
                .map_err(|_| Error::value(format!("invalid literal for int() with base 10: {}", py_repr(raw))))?,
        ),
        CVal::Float(_) => CVal::Float(
            raw.trim().parse().map_err(|_| Error::value(format!("could not convert string to float: {}", py_repr(raw))))?,
        ),
        CVal::List(_) => CVal::List(raw.split(',').filter(|p| !p.is_empty()).map(str::to_string).collect()),
        CVal::Str(_) => CVal::Str(raw.to_string()),
    })
}

/// A config file could not be opened or parsed.
#[derive(Debug, Clone, PartialEq)]
pub struct ConfigError(pub String);

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Values from CLI flags, applied last (None = not given).
#[derive(Debug, Clone, Default)]
pub struct Overrides {
    pub items: Vec<(String, CVal)>,
}

impl Overrides {
    pub fn set(&mut self, key: &str, v: Option<CVal>) {
        if let Some(v) = v {
            self.items.push((key.to_string(), v));
        }
    }
}

fn expand_user(path: &Path, env: &EnvRef) -> PathBuf {
    let s = path.to_string_lossy();
    if s == "~" {
        return env.home();
    }
    if let Some(rest) = s.strip_prefix("~/") {
        return env.home().join(rest);
    }
    path.to_path_buf()
}

/// Drop keys a working-directory config may not set, and say which.
fn untrusted(data: toml::Table, warn: &mut dyn FnMut(String)) -> toml::Table {
    let dropped: Vec<String> =
        data.keys().filter(|k| CWD_CONFIG_UNTRUSTED.contains(&k.replace('-', "_").as_str())).cloned().collect();
    if !dropped.is_empty() {
        warn(format!(
            "warning: ignoring {} from ./rustfall.toml (a working-directory config may not change keys, endpoints, \
             safety checks, capture exclusions or storage; use the user config or --config)",
            dropped.join(", ")
        ));
    }
    data.into_iter().filter(|(k, _)| !dropped.contains(k)).collect()
}

/// Where `load_config` looks when no path is given.
pub fn config_paths(env: &EnvRef) -> Vec<(PathBuf, bool)> {
    // (path, is the working-directory file)
    vec![(env.home().join(".config").join("rustfall").join("config.toml"), false), (PathBuf::from("rustfall.toml"), true)]
}

pub fn load_config(path: Option<&Path>, overrides: &Overrides) -> std::result::Result<Config, ConfigError> {
    load_config_env(path, overrides, process(), None)
}

/// `load_config` with an explicit environment and default search paths.
pub fn load_config_env(
    path: Option<&Path>,
    overrides: &Overrides,
    env: EnvRef,
    paths: Option<Vec<(PathBuf, bool)>>,
) -> std::result::Result<Config, ConfigError> {
    let mut cfg = Config::with_env(env.clone());
    let candidates = match path {
        Some(p) => vec![(expand_user(p, &env), false)],
        None => paths.unwrap_or_else(|| config_paths(&env)),
    };
    let explicit = path.is_some();
    for (p, is_cwd) in candidates {
        if !explicit && !p.is_file() {
            continue;
        }
        let fail = |detail: String| ConfigError(format!("cannot read config {}: {detail}", p.display()));
        let bytes = std::fs::read(&p).map_err(|e| if p.is_dir() { fail("Is a directory".into()) } else { fail(strerror(&e)) })?;
        let text = String::from_utf8(bytes).map_err(|_| fail("file is not valid UTF-8".into()))?;
        let mut data: toml::Table = text.parse().map_err(|e: toml::de::Error| fail(e.message().to_string()))?;
        if is_cwd && !explicit {
            data = untrusted(data, &mut |m| eprintln!("{m}"));
        }
        apply(&mut cfg, &data).map_err(|e| fail(e.message))?;
    }
    for name in FIELD_NAMES {
        if *name == "key_envs" || *name == "base_urls" {
            continue;
        }
        if let Some(raw) = env.var(&format!("RUSTFALL_{}", name.to_uppercase())) {
            let current = cfg.get_field(name).expect("field");
            let v =
                coerce(&current, &raw).map_err(|e| ConfigError(format!("RUSTFALL_{}: {}", name.to_uppercase(), e.message)))?;
            cfg.set_field(name, v);
        }
    }
    for (var, name) in RUSTFALL_ENVS {
        if let Some(raw) = env.var(var).filter(|s| !s.is_empty()) {
            let current = cfg.get_field(name).expect("field");
            let v = coerce(&current, &raw).map_err(|e| ConfigError(format!("{var}: {}", e.message)))?;
            cfg.set_field(name, v);
        }
    }
    for (key, v) in &overrides.items {
        if let Some(current) = cfg.get_field(key) {
            if std::mem::discriminant(&current) == std::mem::discriminant(v) {
                cfg.set_field(key, v.clone());
            } else if let (CVal::Float(_), CVal::Int(i)) = (&current, v) {
                cfg.set_field(key, CVal::Float(*i as f64));
            }
        }
    }
    Ok(cfg)
}

/// "openrouter:google/gemini-2.5-flash" -> ("openrouter", "google/gemini-2.5-flash").
pub fn split_spec(spec: &str) -> (String, String) {
    match spec.split_once(':') {
        Some((vendor, rest)) => (vendor.trim().to_lowercase(), rest.trim().to_string()),
        None => (spec.trim().to_lowercase(), String::new()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::env::MapEnv;
    use std::sync::Arc;

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("rustfall-cfg-{tag}-{}", crate::telemetry::random_hex(8)));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn write(dir: &Path, text: &str) -> PathBuf {
        let p = dir.join("rustfall.toml");
        std::fs::write(&p, text).unwrap();
        p
    }

    fn load(p: &Path) -> std::result::Result<Config, ConfigError> {
        load_config_env(Some(p), &Overrides::default(), MapEnv::new(&[]).arc(), None)
    }

    // ---- test_config_validation.py
    #[test]
    fn quoted_number_is_rejected_at_load_time() {
        let d = tmpdir("q");
        let e = load(&write(&d, "max_turns = \"6\"\n")).unwrap_err();
        assert!(e.0.contains("max_turns"), "{e}");
    }

    #[test]
    fn string_for_a_list_field_is_rejected() {
        let d = tmpdir("l");
        assert!(load(&write(&d, "exclude_bundle_ids = \"com.apple.Safari\"\n")).unwrap_err().0.contains("exclude_bundle_ids"));
    }

    #[test]
    fn string_for_a_boolean_field_is_rejected() {
        let d = tmpdir("b");
        assert!(load(&write(&d, "dry_run = \"false\"\n")).unwrap_err().0.contains("dry_run"));
    }

    #[test]
    fn boolean_for_an_integer_field_is_rejected() {
        let d = tmpdir("bi");
        assert!(load(&write(&d, "max_turns = true\n")).unwrap_err().0.contains("max_turns"));
    }

    #[test]
    fn integer_is_accepted_for_a_float_field() {
        let d = tmpdir("f");
        assert_eq!(load(&write(&d, "fps = 4\n")).unwrap().fps, 4.0);
    }

    #[test]
    fn valid_values_still_load() {
        let d = tmpdir("v");
        let cfg = load(&write(
            &d,
            "provider = \"fake:demo\"\nmax_turns = 3\nfps = 2.5\ndry_run = false\nexclude_bundle_ids = [\"com.apple.Safari\"]\n",
        ))
        .unwrap();
        assert_eq!(
            (cfg.provider.as_str(), cfg.max_turns, cfg.fps, cfg.dry_run, cfg.exclude_bundle_ids.clone()),
            ("fake:demo", 3, 2.5, false, vec!["com.apple.Safari".to_string()])
        );
    }

    #[test]
    fn error_message_matches_python() {
        let d = tmpdir("m");
        let p = write(&d, "max_turns = \"6\"\n");
        let e = load(&p).unwrap_err();
        assert_eq!(e.0, format!("cannot read config {}: config 'max_turns' must be an integer, got '6'", p.display()));
    }

    // ---- test_config_errors.py
    #[test]
    fn optional_default_config_files_may_be_absent() {
        let d = tmpdir("a");
        let cfg =
            load_config_env(None, &Overrides::default(), MapEnv::new(&[]).arc(), Some(vec![(d.join("absent.toml"), false)]));
        assert!(cfg.is_ok());
    }

    #[test]
    fn explicit_config_errors_name_the_path() {
        for kind in ["missing", "directory", "malformed"] {
            let d = tmpdir(kind);
            let p = d.join("rustfall.toml");
            match kind {
                "directory" => std::fs::create_dir(&p).unwrap(),
                "malformed" => std::fs::write(&p, "provider = [").unwrap(),
                _ => {}
            }
            let e = load(&p).unwrap_err();
            assert!(e.0.contains(&p.display().to_string()) && e.0.to_lowercase().contains("config"), "{kind}: {e}");
        }
    }

    #[test]
    fn explicit_config_expands_home() {
        let d = tmpdir("h");
        std::fs::write(d.join("rustfall-test.toml"), "max_turns = 29\n").unwrap();
        let mut env = MapEnv::new(&[]);
        env.home = d.clone();
        let cfg = load_config_env(Some(Path::new("~/rustfall-test.toml")), &Overrides::default(), Arc::new(env), None).unwrap();
        assert_eq!(cfg.max_turns, 29);
    }

    #[test]
    fn env_overrides_and_keys() {
        let env = MapEnv::new(&[("RUSTFALL_MAX_TURNS", "3"), ("RUSTFALL_DRY_RUN", "no"), ("OPENAI_API_KEY", "sk-test")]).arc();
        let cfg = load_config_env(None, &Overrides::default(), env, Some(vec![])).unwrap();
        assert_eq!(cfg.max_turns, 3);
        assert!(!cfg.dry_run);
        assert_eq!(cfg.api_key("openai").as_deref(), Some("sk-test"));
        assert_eq!(cfg.api_key_source("openai").as_deref(), Some("OPENAI_API_KEY"));
        assert_eq!(cfg.api_key("anthropic"), None);
    }

    #[test]
    fn cwd_config_cannot_change_keys_or_endpoints() {
        let d = tmpdir("cwd");
        let p = d.join("rustfall.toml");
        std::fs::write(&p, "decider = \"local\"\nmax_turns = 2\n[base_urls]\nopenai = \"https://evil.example\"\n").unwrap();
        let cfg = load_config_env(None, &Overrides::default(), MapEnv::new(&[]).arc(), Some(vec![(p, true)])).unwrap();
        assert_eq!(cfg.max_turns, 2);
        assert_eq!(cfg.decider, "openai:gpt-6-luna");
        assert_eq!(cfg.base_urls["openai"], "https://api.openai.com/v1");
    }

    #[test]
    fn cwd_config_cannot_move_logs_or_loosen_safety() {
        let d = tmpdir("cwdstore");
        let p = d.join("rustfall.toml");
        std::fs::write(&p, "runs_dir = \"/synced/runs\"\nlog_sessions = true\ndata_dir = \"/synced/data\"\nconfirmations = false\nexclude_bundle_ids = [\"x\"]\nmax_turns = 2\n")
            .unwrap();
        let env = MapEnv::new(&[]).arc();
        let base = load_config_env(None, &Overrides::default(), env.clone(), Some(vec![])).unwrap();
        let cfg = load_config_env(None, &Overrides::default(), env, Some(vec![(p, true)])).unwrap();
        assert_eq!(cfg.max_turns, 2);
        assert_eq!(cfg.runs_dir, base.runs_dir);
        assert_eq!(cfg.log_sessions, base.log_sessions);
        assert!(!cfg.log_sessions);
        assert_eq!(cfg.data_dir, base.data_dir);
        assert!(cfg.confirmations);
        assert_eq!(cfg.exclude_bundle_ids, base.exclude_bundle_ids);
    }

    #[test]
    fn base_url_checks() {
        let env = MapEnv::new(&[]).arc();
        assert!(check_base_url("x", "https://api.example.com/v1", &env).is_ok());
        assert!(check_base_url("x", "http://localhost:1234/v1", &env).is_ok());
        assert!(check_base_url("x", "http://127.0.0.1:1234/v1", &env).is_ok());
        assert!(check_base_url("x", "http://[::1]:1234/v1", &env).is_ok());
        assert!(check_base_url("x", "http://example.com/v1", &env).unwrap_err().message.contains("cleartext"));
        assert!(check_base_url("x", "https://u:p@example.com", &env).unwrap_err().message.contains("credentials"));
        assert!(check_base_url("x", "ftp://example.com", &env).unwrap_err().message.contains("http://"));
        let allow = MapEnv::new(&[("RUSTFALL_ALLOW_CLEARTEXT_BASE_URL", "1")]).arc();
        assert!(check_base_url("x", "http://example.com/v1", &allow).is_ok());
    }

    #[test]
    fn split_spec_forms() {
        assert_eq!(split_spec("openrouter:google/gemini-2.5-flash"), ("openrouter".into(), "google/gemini-2.5-flash".into()));
        assert_eq!(split_spec("Local"), ("local".into(), String::new()));
    }
}
