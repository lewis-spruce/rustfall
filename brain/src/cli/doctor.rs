//! `rustfall doctor`: permissions, displays, keys, local servers, fixes.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::StreamExt;

use super::{DoctorArgs, FlagOverrides, Io, config_from_args, key_vendor, vendor_has_key};
use crate::config::{Config, ConfigError, split_spec};
use crate::providers::base::StreamRequest;
use crate::providers::http::{HttpRequest, ReqwestTransport, Transport};
use crate::pyfmt::{py_g, py_repr, take_chars};
use crate::types::Message;

pub const DEFAULT_PING_MODELS: [(&str, &str); 4] = [
    ("openai", "openai:gpt-6-luna"),
    ("anthropic", "anthropic:claude-haiku-5-5"),
    ("gemini", "gemini:gemini-3.1-flash-lite"),
    ("openrouter", "openrouter:google/gemini-3.1-flash-lite"),
];

pub const KEY_ENV_FOR: [(&str, &str); 4] = [
    ("openai", "OPENAI_API_KEY"),
    ("anthropic", "ANTHROPIC_API_KEY"),
    ("gemini", "GEMINI_API_KEY"),
    ("openrouter", "OPENROUTER_API_KEY"),
];

/// rustfall.app provider names in Settings -> brain vendor.
pub const APP_ID: &str = "io.github.lewis-spruce.rustfall";
pub const APP_PROVIDERS: [(&str, &str); 6] = [
    ("openrouter", "openrouter"),
    ("openai", "openai"),
    ("anthropic", "anthropic"),
    ("gemini", "gemini"),
    ("local", "ollama"),
    ("demo", "fake"),
];

fn lookup<'a>(table: &[(&'a str, &'a str)], key: &str) -> Option<&'a str> {
    table.iter().find(|(k, _)| *k == key).map(|(_, v)| *v)
}

fn key_env_for_app(provider: &str) -> Option<&'static str> {
    lookup(&KEY_ENV_FOR, lookup(&APP_PROVIDERS, &provider.to_lowercase()).unwrap_or(""))
}

pub type Perm = (String, String, String);

fn perm(name: &str, status: &str, why: &str) -> Perm {
    (name.into(), status.into(), why.into())
}

#[cfg(target_os = "macos")]
pub fn perm_checks() -> Vec<Perm> {
    use crate::act::macos as m;
    let ok = |b: bool| if b { "ok" } else { "MISSING" };
    let mut rows = vec![
        perm("Screen Recording", ok(m::screen_capture_allowed()), "capture"),
        perm("Input Monitoring", ok(m::listen_allowed()), "user-input interrupt, Esc x2"),
        perm("Post events", ok(m::post_allowed()), "--live injection"),
        perm("Accessibility", ok(crate::act::ax::is_trusted()), "AX inspect, --live injection"),
    ];
    let mic = match m::microphone_status() {
        Some(0) => "not asked yet".to_string(),
        Some(1) => "restricted".into(),
        Some(2) => "DENIED".into(),
        Some(3) => "ok".into(),
        Some(n) => n.to_string(),
        None => "unknown (AVFoundation unavailable)".into(),
    };
    rows.push(perm("Microphone", &mic, "--voice"));
    rows
}

#[cfg(windows)]
pub fn perm_checks() -> Vec<Perm> {
    vec![
        perm("Screen capture", "ok", "capture (no permission prompt on Windows)"),
        perm("Input injection", "limited", "--live (not ported to the Rust brain yet)"),
        perm("Microphone", "not checked", "--voice (not ported to the Rust brain yet)"),
    ]
}

#[cfg(not(any(target_os = "macos", windows)))]
pub fn perm_checks() -> Vec<Perm> {
    vec![perm("Quartz", "ERROR not macOS", "")]
}

pub fn is_loopback(url: &str) -> bool {
    let host = crate::config::split_url(url).host.unwrap_or_default().trim().to_lowercase();
    let host = host.trim_start_matches('[').trim_end_matches(']').to_string();
    if host == "localhost" || host == "::1" || host.ends_with(".localhost") {
        return true;
    }
    host.parse::<std::net::IpAddr>().map(|ip| ip.is_loopback()).unwrap_or(false)
}

pub fn local_server_status(status: u16, body: &[u8], url: &str) -> String {
    if status != 200 {
        return format!("HTTP {status} ({url})");
    }
    let Ok(payload) = serde_json::from_slice::<serde_json::Value>(body) else {
        return format!("unexpected response ({url})");
    };
    let Some(data) = payload.as_object().and_then(|o| o.get("data")) else {
        return format!("unexpected response ({url})");
    };
    match data {
        serde_json::Value::Null => format!("reachable at {url} (0 models)"),
        serde_json::Value::Array(a) => format!("reachable at {url} ({} models)", a.len()),
        _ => format!("unexpected response ({url})"),
    }
}

pub async fn local_servers(cfg: &Config, local: Arc<dyn Transport>, remote: Arc<dyn Transport>) -> Vec<(String, String)> {
    let mut out = vec![];
    for vendor in ["ollama", "lmstudio", "vllm"] {
        let url = match cfg.base_url(vendor) {
            Ok(u) => u,
            Err(e) => {
                out.push((vendor.to_string(), format!("misconfigured: {}", e.message)));
                continue;
            }
        };
        // Loopback servers skip HTTP(S)_PROXY: a proxy cannot reach this Mac's localhost.
        let t = if is_loopback(&url) { &local } else { &remote };
        let req = HttpRequest {
            method: "GET",
            url: format!("{url}/models"),
            headers: vec![],
            body: vec![],
            timeout: Some(Duration::from_millis(500)),
        };
        let status = match tokio::time::timeout(Duration::from_millis(600), async {
            let r = t.send(req).await?;
            let status = r.status;
            Ok::<_, crate::error::Error>((status, r.bytes().await?))
        })
        .await
        {
            Ok(Ok((status, body))) => local_server_status(status, &body, &url),
            _ => format!("not running ({url})"),
        };
        out.push((vendor.to_string(), status));
    }
    out
}

pub fn app_keychain_service(cfg: &Config) -> String {
    cfg.env.var("RUSTFALL_KEYCHAIN_SERVICE").filter(|s| !s.is_empty()).unwrap_or_else(|| APP_ID.to_string())
}

/// (exit code, stdout) of a quiet command, or None.
pub type RunQuiet<'a> = &'a dyn Fn(&[&str]) -> Option<(i32, String)>;

pub fn run_quiet(argv: &[&str]) -> Option<(i32, String)> {
    let mut c = std::process::Command::new(argv[0]);
    c.args(&argv[1..]).stdin(std::process::Stdio::null()).stderr(std::process::Stdio::null());
    let o = c.output().ok()?;
    Some((o.status.code().unwrap_or(-1), String::from_utf8_lossy(&o.stdout).into_owned()))
}

/// (provider picked in rustfall.app, is its key saved in the Keychain). The
/// Keychain query reads attributes only (no -g/-w): never the key itself.
pub fn app_selection(cfg: &Config, run: RunQuiet) -> (Option<String>, Option<bool>) {
    let r = run(&["/usr/bin/defaults", "read", APP_ID, "provider"]);
    let name = match r {
        Some((0, out)) if !out.trim().is_empty() => out.trim().to_string(),
        _ => return (None, None),
    };
    let Some(account) = key_env_for_app(&name) else { return (Some(name), None) };
    let service = app_keychain_service(cfg);
    let k = run(&["/usr/bin/security", "find-generic-password", "-s", &service, "-a", account]);
    (Some(name), k.map(|(code, _)| code == 0))
}

/// The selected model, and whether its key is available. Never a key value.
pub fn selected_key_report(cfg: &Config, app_provider: Option<&str>, app_key_saved: Option<bool>) -> Vec<String> {
    let mut lines = vec![];
    match key_vendor(&cfg.provider) {
        None => lines.push(format!("Selected model: {} (needs no key)", cfg.provider)),
        Some(kv) => {
            let envs = cfg.key_envs.get(&kv).cloned().unwrap_or_default();
            let env = if envs.is_empty() { format!("a {kv} key") } else { envs.join(" or ") };
            let tail = match cfg.api_key_source(&kv) {
                Some(src) => format!("available here (from ${src})."),
                None => "NOT set in this terminal.".into(),
            };
            lines.push(format!("Selected model: {}. Its key {env} is {tail}", cfg.provider));
        }
    }
    if let Some(app) = app_provider.filter(|s| !s.is_empty()) {
        match (key_env_for_app(app), app_key_saved) {
            (None, _) => lines.push(format!("rustfall.app uses {app}, which needs no key.")),
            (Some(account), Some(true)) => lines.push(format!(
                "rustfall.app uses {app}. Its key {account} is saved in the Keychain and goes only to the brain the app \
                 starts. A brain you start here reads this terminal instead."
            )),
            (Some(account), Some(false)) => lines.push(format!(
                "rustfall.app uses {app}, but no {account} is saved in the app yet. Paste it in rustfall > Settings > Models."
            )),
            (Some(account), None) => lines.push(format!("rustfall.app uses {app}; could not check the Keychain for {account}.")),
        }
    }
    lines
}

const PERM_PANES: [(&str, &str, &str, &str); 4] = [
    (
        "Screen Recording",
        "Privacy_ScreenCapture",
        "Screen & System Audio Recording",
        "rustfall cannot see the screen, so the model gets no frames.",
    ),
    ("Accessibility", "Privacy_Accessibility", "Accessibility", "rustfall cannot press buttons or type in live mode."),
    ("Input Monitoring", "Privacy_ListenEvent", "Input Monitoring", "Esc twice (the stop key) and stop-on-touch do not work."),
    ("Post events", "Privacy_Accessibility", "Accessibility", "live mode cannot post clicks or keys."),
];

/// Plain name of the app that owns this terminal's permissions.
pub fn host_app(cfg: &Config) -> String {
    let term = cfg.env.var("TERM_PROGRAM").unwrap_or_default();
    match term.as_str() {
        "Apple_Terminal" => "Terminal".into(),
        "iTerm.app" => "iTerm".into(),
        "vscode" => "Visual Studio Code (or Cursor)".into(),
        "WezTerm" => "WezTerm".into(),
        "ghostty" => "Ghostty".into(),
        "WarpTerminal" => "Warp".into(),
        "" => "your terminal app".into(),
        t => t.into(),
    }
}

/// Plain-word fixes for what `doctor` found. Empty = nothing to fix.
pub fn doctor_fixes(
    perms: &[Perm],
    key_vendors: &HashSet<String>,
    local_up: &HashSet<String>,
    cfg: &Config,
    host: &str,
) -> Vec<String> {
    let mut fixes = vec![];
    for (name, status, _) in perms {
        if name == "Microphone" {
            if status == "DENIED" {
                fixes.push(format!(
                    "Microphone is blocked for {host}. Only needed for --voice. Turn it on in System Settings > Privacy & \
                     Security > Microphone, then restart the app."
                ));
            }
            continue;
        }
        let Some((_, pane, label, effect)) = PERM_PANES.iter().find(|p| p.0 == name) else { continue };
        if status == "ok" {
            continue;
        }
        fixes.push(format!(
            "{name} is off, so {effect} Open System Settings > Privacy & Security > {label}, turn on {host}, then quit and \
             reopen it. Shortcut: open 'x-apple.systempreferences:com.apple.preference.security?{pane}'"
        ));
    }
    let (vendor, _) = split_spec(&cfg.provider);
    let usable = !key_vendors.is_empty() || !local_up.is_empty();
    if !usable && cfg!(windows) {
        fixes.push(
            "No model is reachable. Set $env:OPENROUTER_API_KEY in PowerShell or start Ollama. For an offline demo run \
             rustfall run --provider fake:demo --text hi"
                .into(),
        );
    } else if !usable {
        fixes.push(
            "No model is reachable: no API key in the environment and no local server running. Pick one: export \
             OPENROUTER_API_KEY=... (one key, many models), start Ollama (ollama serve), or use your ChatGPT plan: install \
             the Codex CLI, run codex login, then --provider chatgpt:. Using the app instead? Paste the key in \
             rustfall.app > Settings > Models; the app hands it only to the brain it starts, not to this terminal. To try \
             it with no model at all: rustfall run --provider fake:demo --text hi"
                .into(),
        );
    } else if !vendor_has_key(cfg, &cfg.provider) {
        let env = lookup(&KEY_ENV_FOR, &vendor).map(str::to_string).unwrap_or_else(|| format!("the {vendor} key"));
        let alt = DEFAULT_PING_MODELS.iter().find(|(v, _)| key_vendors.contains(*v)).map(|(_, s)| *s);
        let hint = alt.map(|a| format!(", or use a model you have a key for: --provider {a}")).unwrap_or_default();
        fixes.push(format!(
            "The configured model {} needs {env}, which is not set. Set {env} in your environment{hint}.",
            cfg.provider
        ));
    }
    fixes
}

/// Things that work but could be better. Not problems.
pub fn doctor_notes(cfg: &Config) -> Vec<String> {
    let mut notes = vec![];
    if !vendor_has_key(cfg, &cfg.decider) {
        notes.push(format!(
            "The safety checker {} has no key, so rustfall uses the offline 'local' checker. That works; set \
             OPENAI_API_KEY for a smarter one.",
            cfg.decider
        ));
    }
    notes
}

/// (status line, fix) for the pointer lane. Sends no frames.
pub fn pointer_check(cfg: &Config) -> (String, Option<String>) {
    let probe = |url: &str, key: Option<String>| -> crate::error::Result<String> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| crate::point::pointer_error(format!("cannot start the probe ({e})")))?;
        rt.block_on(crate::point::dexter::probe(url, key, 3.0, None))
    };
    pointer_check_with(cfg, &probe)
}

/// `pointer_check` with an injectable probe (url, key) -> status line.
pub fn pointer_check_with(
    cfg: &Config,
    probe: &dyn Fn(&str, Option<String>) -> crate::error::Result<String>,
) -> (String, Option<String>) {
    let p = cfg.pointer.trim().to_lowercase();
    if p.is_empty() || p == "off" || p == "none" {
        return ("off (optional: RUSTFALL_POINTER=dexter and RUSTFALL_DEXTER_URL=ws://host:port/ws)".into(), None);
    }
    let url = match crate::point::pointer_url(&cfg.pointer, cfg) {
        Ok(u) => u,
        Err(e) => return (format!("MISCONFIGURED: {e}"), Some(format!("The pointer lane is on but {e}."))),
    };
    let status = match probe(&url, cfg.api_key("dexter")) {
        Ok(s) => s,
        Err(e) => {
            return (
                format!("NOT REACHABLE: {e}"),
                Some(format!(
                    "The pointer lane is on but no dexter-server answers at {url}. Start one (on a Mac: dexter-server \
                     serve --host 127.0.0.1 --port 8770 --device mlx), fix RUSTFALL_DEXTER_URL, or unset RUSTFALL_POINTER."
                )),
            );
        }
    };
    let mut line = format!("{url} ok, {status}");
    if crate::point::cleartext_remote(&url) {
        line += " (WARNING: ws:// to another host sends app frames unencrypted; use wss:// or an SSH tunnel)";
    }
    (line + ". Frames flow only from a client with a target app.", None)
}

/// (status line, fix) for "Use my ChatGPT plan". Runs only `codex login
/// status` and reports its category: never a token, never the CLI's output.
pub fn chatgpt_plan_check(cfg: &Config) -> (String, Option<String>) {
    use crate::providers::chatgpt;
    chatgpt_plan_check_with(cfg, &|c: &Config| chatgpt::find_codex(&c.codex_bin, c.env.as_ref()), &|codex: &str| {
        chatgpt::login_status(codex, &chatgpt::run_cli)
    })
}

pub fn chatgpt_plan_check_with(
    cfg: &Config,
    find: &dyn Fn(&Config) -> Option<String>,
    status: &dyn Fn(&str) -> &'static str,
) -> (String, Option<String>) {
    use crate::providers::chatgpt;
    let selected = matches!(split_spec(&cfg.provider).0.as_str(), "chatgpt" | "codex");
    let Some(codex) = find(cfg) else {
        return (
            "Codex CLI not found (optional: lets rustfall use your ChatGPT plan, provider chatgpt:)".into(),
            selected.then(|| chatgpt::INSTALL_HINT.to_string()),
        );
    };
    let state = status(&codex);
    let words = match state {
        "chatgpt" => "signed in with ChatGPT",
        "api-key" => "signed in with an API key (not a ChatGPT plan)",
        "signed-out" => "not signed in",
        _ => "sign-in state unknown",
    };
    let line =
        format!("Codex CLI at {codex}, {words}{}", if selected { "; selected" } else { "; use it with --provider chatgpt:" });
    let fix = (selected && matches!(state, "signed-out" | "unknown"))
        .then(|| format!("The ChatGPT plan is selected but the Codex CLI is {words}. {}", chatgpt::SIGN_IN_HINT));
    (line, fix)
}

fn port_open(host: &str, port: u16) -> bool {
    let addr: std::net::SocketAddr = match format!("{host}:{port}").parse() {
        Ok(a) => a,
        Err(_) => return false,
    };
    std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(300)).is_ok()
}

pub(crate) async fn ping(spec: &str, cfg: &Config) -> String {
    let p = match crate::providers::get_provider(spec, cfg) {
        Ok(p) => p,
        Err(e) => return format!("FAIL {}: {}", e.kind, take_chars(&e.message, 160)),
    };
    let t0 = Instant::now();
    let mut first: Option<f64> = None;
    let mut text = String::new();
    let mut s = p.stream(StreamRequest::new(vec![Message::user("Reply with the single word: ok")]).max_tokens(20));
    while let Some(chunk) = s.next().await {
        match chunk {
            Ok(c) => {
                first.get_or_insert_with(|| t0.elapsed().as_secs_f64() * 1000.0);
                text.push_str(&c);
            }
            Err(e) => return format!("FAIL {}: {}", e.kind, take_chars(&e.message, 160)),
        }
    }
    let total = t0.elapsed().as_secs_f64() * 1000.0;
    format!("ok  first token {:.0} ms, total {total:.0} ms, reply {}", first.unwrap_or(0.0), py_repr(take_chars(text.trim(), 20)))
}

pub fn cmd_doctor(args: &DoctorArgs, io: &mut Io) -> Result<i32, ConfigError> {
    let cfg = config_from_args(
        &args.common,
        FlagOverrides { provider: None, decider: None, max_turns: None, fps: None, stt: None, runs_dir: None },
    )?;
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("runtime");
    let out = &mut *io.out;
    let _ = writeln!(out, "rustfall {} doctor\n", crate::VERSION);
    let _ = writeln!(out, "Permissions (granted to the app that runs this terminal):");
    let perms = perm_checks();
    for (name, status, why) in &perms {
        let _ = writeln!(out, "  {name:<17} {status:<14} {why}");
    }
    match crate::capture::displays::list_displays() {
        Ok(displays) => {
            let _ = writeln!(out, "\nDisplays:");
            let unit = if cfg!(windows) { "px" } else { "pt" };
            for d in displays {
                let main = if d.is_main { " main" } else { "" };
                let _ = writeln!(
                    out,
                    "  id {}{main}: origin ({:.0},{:.0}) {:.0}x{:.0} {unit} @{}x",
                    d.display_id,
                    d.x,
                    d.y,
                    d.width_pt,
                    d.height_pt,
                    py_g(d.scale)
                );
            }
            match crate::capture::displays::cursor_position() {
                Ok((cx, cy)) => {
                    let _ = writeln!(out, "  cursor at ({cx:.0},{cy:.0})");
                }
                Err(e) => {
                    let _ = writeln!(out, "\nDisplays: error {}", e.message);
                }
            }
        }
        Err(e) => {
            let _ = writeln!(out, "\nDisplays: error {}", e.message);
        }
    }
    let _ = writeln!(out, "\nProvider keys (env var names only, values never printed):");
    for vendor in ["openai", "anthropic", "gemini", "openrouter", "openai-compatible", "typesafe", "deepgram"] {
        let status = match cfg.api_key_source(vendor) {
            Some(src) => format!("found in ${src}"),
            None => format!("missing ({})", cfg.key_envs.get(vendor).cloned().unwrap_or_default().join(" | ")),
        };
        let _ = writeln!(out, "  {vendor:<18} {status}");
    }
    let _ = writeln!(out, "\nLocal OpenAI-compatible servers:");
    let local: Vec<(String, String)> = match (ReqwestTransport::no_proxy(Duration::from_millis(500)), ReqwestTransport::new()) {
        (Ok(l), Ok(r)) => rt.block_on(local_servers(&cfg, Arc::new(l), Arc::new(r))),
        _ => vec![],
    };
    for (vendor, status) in &local {
        let _ = writeln!(out, "  {vendor:<18} {status}");
    }
    let _ = writeln!(out, "\nConfigured: provider={} decider={} stt={}", cfg.provider, cfg.decider, cfg.stt);
    let (app_provider, app_saved) = if cfg!(windows) { (None, None) } else { app_selection(&cfg, &run_quiet) };
    for line in selected_key_report(&cfg, app_provider.as_deref(), app_saved) {
        let _ = writeln!(out, "{line}");
    }
    let how =
        if cfg!(windows) { "start with rustfall serve" } else { "rustfall.app starts one by itself; by hand: rustfall serve" };
    let brain = if port_open("127.0.0.1", 8765) { "running".to_string() } else { format!("not running ({how})") };
    let _ = writeln!(out, "Brain on 127.0.0.1:8765: {brain}");
    if args.ping {
        let _ = writeln!(out, "\nPing (tiny text request, a fraction of a cent each):");
        let specs: Vec<String> = if args.ping_spec.is_empty() {
            DEFAULT_PING_MODELS.iter().filter(|(v, _)| cfg.api_key(v).is_some()).map(|(_, s)| s.to_string()).collect()
        } else {
            args.ping_spec.clone()
        };
        for spec in specs {
            let r = rt.block_on(ping(&spec, &cfg));
            let _ = writeln!(out, "  {spec:<40} {r}");
        }
        rt.block_on(crate::providers::chatgpt::close_all()); // stop any Codex app-server a ping started
    }
    let (point_line, point_fix) = pointer_check(&cfg);
    let _ = writeln!(out, "Pointer lane: {point_line}");
    let (plan_line, plan_fix) = chatgpt_plan_check(&cfg);
    let _ = writeln!(out, "ChatGPT plan: {plan_line}");
    let keys: HashSet<String> =
        KEY_ENV_FOR.iter().filter(|(v, _)| cfg.api_key(v).is_some()).map(|(v, _)| v.to_string()).collect();
    let mut up: HashSet<String> = local.iter().filter(|(_, s)| s.starts_with("reachable")).map(|(v, _)| v.clone()).collect();
    if plan_line.contains("signed in with ChatGPT") {
        up.insert("chatgpt".into()); // the user's ChatGPT plan is a usable model with no key
    }
    let mut fixes = doctor_fixes(&perms, &keys, &up, &cfg, &host_app(&cfg));
    fixes.extend(point_fix);
    fixes.extend(plan_fix);
    for note in doctor_notes(&cfg) {
        let _ = writeln!(out, "\nNote: {note}");
    }
    if fixes.is_empty() {
        let _ = writeln!(out, "\nAll good. Try a safe dry run: rustfall run --text \"open the Downloads folder\"");
    } else {
        let _ = writeln!(out, "\nTo fix ({}):", fixes.len());
        for (i, fix) in fixes.iter().enumerate() {
            let _ = writeln!(out, "  {}. {fix}", i + 1);
        }
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::env::MapEnv;
    use std::cell::RefCell;

    fn cfg(pairs: &[(&str, &str)]) -> Config {
        Config::with_env(MapEnv::new(pairs).arc())
    }

    fn all_ok() -> Vec<Perm> {
        ["Screen Recording", "Input Monitoring", "Post events", "Accessibility", "Microphone"]
            .iter()
            .map(|n| perm(n, "ok", ""))
            .collect()
    }

    fn set(v: &[&str]) -> HashSet<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn doctor_all_good() {
        let c = cfg(&[("OPENROUTER_API_KEY", "x"), ("OPENAI_API_KEY", "x")]);
        assert!(doctor_fixes(&all_ok(), &set(&["openrouter", "openai"]), &set(&[]), &c, "your terminal app").is_empty());
        assert!(doctor_notes(&c).is_empty());
    }

    #[test]
    fn doctor_explains_missing_permissions_and_keys() {
        let c = cfg(&[]);
        let perms =
            vec![perm("Screen Recording", "MISSING", ""), perm("Accessibility", "ok", ""), perm("Microphone", "DENIED", "")];
        let fixes = doctor_fixes(&perms, &set(&[]), &set(&[]), &c, "Terminal");
        let text = fixes.join("\n");
        assert_eq!(fixes.len(), 3);
        assert!(text.contains("Screen Recording is off") && text.contains("turn on Terminal"));
        assert!(text.contains("Privacy_ScreenCapture"));
        assert!(text.contains("Microphone is blocked for Terminal"));
        assert!(text.contains("No model is reachable") && text.contains("fake:demo"));
        assert!(!fixes.iter().any(|f| f.contains("MISSING")));
        assert!(doctor_notes(&c)[0].contains("offline 'local' checker"));
    }

    #[test]
    fn doctor_points_to_a_model_you_have_a_key_for() {
        let mut c = cfg(&[("GEMINI_API_KEY", "x")]);
        c.provider = "anthropic:claude-haiku-5-5".into();
        let fixes = doctor_fixes(&all_ok(), &set(&["gemini"]), &set(&[]), &c, "x");
        assert!(fixes.iter().any(|f| f.contains("needs ANTHROPIC_API_KEY") && f.contains("--provider gemini:")));
    }

    #[test]
    fn doctor_local_server_counts_as_a_model() {
        let mut c = cfg(&[]);
        c.provider = "ollama:llama3".into();
        c.decider = "local".into();
        assert!(doctor_fixes(&all_ok(), &set(&[]), &set(&["ollama"]), &c, "x").is_empty());
    }

    struct FakeRun {
        provider: Option<&'static str>,
        saved: bool,
        calls: RefCell<Vec<Vec<String>>>,
    }

    impl FakeRun {
        fn call(&self, argv: &[&str]) -> Option<(i32, String)> {
            self.calls.borrow_mut().push(argv.iter().map(|s| s.to_string()).collect());
            if argv[0] == "/usr/bin/defaults" {
                return Some(match self.provider {
                    Some(p) => (0, format!("{p}\n")),
                    None => (1, String::new()),
                });
            }
            Some((if self.saved { 0 } else { 44 }, String::new()))
        }
    }

    fn fake(provider: Option<&'static str>, saved: bool) -> FakeRun {
        FakeRun { provider, saved, calls: RefCell::new(vec![]) }
    }

    #[test]
    fn doctor_names_the_selected_model_and_its_key() {
        let fake_key = format!("sk-or-v1-{}", "x".repeat(24));
        let mut c = cfg(&[("RUSTFALL_KEYCHAIN_SERVICE", "io.github.lewis-spruce.rustfall.test")]);
        c.provider = "openrouter:x/y".into();
        let r = fake(Some("OpenRouter"), true);
        let app = app_selection(&c, &|a: &[&str]| r.call(a));
        assert_eq!(app, (Some("OpenRouter".into()), Some(true)));
        let kc = r.calls.borrow()[1].clone();
        assert_eq!(&kc[..2], &["/usr/bin/security", "find-generic-password"]);
        assert!(!kc.contains(&"-w".to_string()) && !kc.contains(&"-g".to_string()));
        let si = kc.iter().position(|s| s == "-s").unwrap();
        assert_eq!(kc[si + 1], "io.github.lewis-spruce.rustfall.test");
        let lines = selected_key_report(&c, app.0.as_deref(), app.1);
        assert_eq!(lines[0], "Selected model: openrouter:x/y. Its key OPENROUTER_API_KEY is NOT set in this terminal.");
        assert!(lines[1].contains("saved in the Keychain") && lines[1].contains("only to the brain the app starts"));

        let mut c2 = cfg(&[("OPENROUTER_API_KEY", &fake_key)]);
        c2.provider = "openrouter:x/y".into();
        let r2 = fake(Some("OpenRouter"), false);
        let app2 = app_selection(&c2, &|a: &[&str]| r2.call(a));
        let lines = selected_key_report(&c2, app2.0.as_deref(), app2.1);
        assert!(lines[0].contains("available here (from $OPENROUTER_API_KEY)"));
        assert!(lines[1].contains("no OPENROUTER_API_KEY is saved in the app"));
        assert!(!lines.iter().any(|l| l.contains("sk-or")));

        let mut c3 = cfg(&[]);
        c3.provider = "fake:demo".into();
        let r3 = fake(Some("Demo"), true);
        let app3 = app_selection(&c3, &|a: &[&str]| r3.call(a));
        assert_eq!(
            selected_key_report(&c3, app3.0.as_deref(), app3.1),
            vec!["Selected model: fake:demo (needs no key)", "rustfall.app uses Demo, which needs no key."]
        );
        let r4 = fake(None, true);
        assert_eq!(app_selection(&c3, &|a: &[&str]| r4.call(a)), (None, None));
    }

    #[test]
    fn local_server_status_words() {
        assert_eq!(local_server_status(404, b"", "u"), "HTTP 404 (u)");
        assert_eq!(local_server_status(200, b"{\"data\": [1, 2]}", "u"), "reachable at u (2 models)");
        assert_eq!(local_server_status(200, b"{\"data\": null}", "u"), "reachable at u (0 models)");
        assert_eq!(local_server_status(200, b"[]", "u"), "unexpected response (u)");
        assert!(is_loopback("http://127.0.0.1:11434/v1") && is_loopback("http://localhost:1/v1"));
        assert!(!is_loopback("https://example.com/v1"));
    }
}
