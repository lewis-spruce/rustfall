//! `rustfall serve` (the v1 session brain) and `rustfall mcp` (MCP tools).

use std::future::Future;
use std::path::Path;
use std::sync::Arc;

use clap::Args;
use tokio::io::AsyncReadExt;

use super::{Common, FlagOverrides, Io, config_from_args, key_vendor, vendor_has_key};
use crate::config::{Config, ConfigError};
use crate::server::{self, Hub};

#[derive(Args, Debug, Clone, Default)]
pub struct ServeArgs {
    #[command(flatten)]
    pub common: Common,
    #[arg(long, default_value = "127.0.0.1")]
    pub host: String,
    #[arg(long, default_value_t = 8765)]
    pub port: u16,
    #[arg(long)]
    pub provider: Option<String>,
    #[arg(long)]
    pub decider: Option<String>,
    #[arg(long)]
    pub stt: Option<String>,
    /// write a JSONL timing log per app session here (local only)
    #[arg(long = "runs-dir")]
    pub runs_dir: Option<String>,
    /// pointer lane for `point` lines: dexter or dexter:ws://host:port/ws
    #[arg(long)]
    pub pointer: Option<String>,
    /// allow --host to be a non-loopback address (a remote brain: anyone who
    /// can reach it and holds the brain token can drive this computer)
    #[arg(long = "remote-brain")]
    pub remote_brain: bool,
    /// client tests: scripted model, free loopback port printed as `PORT n`,
    /// token from RUSTFALL_BRAIN_TOKEN, no control socket, exits when stdin closes
    #[arg(long = "test-brain", hide = true)]
    pub test_brain: bool,
    #[arg(long = "data-dir", hide = true)]
    pub data_dir: Option<String>,
}

#[derive(Args, Debug, Clone, Default)]
pub struct McpArgs {
    /// serve MCP over HTTP on 127.0.0.1:PORT instead of stdio
    #[arg(long, value_name = "127.0.0.1:8766")]
    pub http: Option<String>,
}

const KEY_ENV_FOR: &[(&str, &str)] = &[
    ("openai", "OPENAI_API_KEY"),
    ("anthropic", "ANTHROPIC_API_KEY"),
    ("gemini", "GEMINI_API_KEY"),
    ("openrouter", "OPENROUTER_API_KEY"),
];
/// rustfall.app passes the env var names of the keys it supplied here.
const APP_KEYS_ENV: &str = "RUSTFALL_APP_KEYS";

/// Adjust cfg for an unattended brain and say what changed, in plain words.
pub fn serve_notes(cfg: &mut Config) -> Vec<String> {
    let mut notes = Vec::new();
    if !vendor_has_key(cfg, &cfg.decider) {
        notes.push(format!("safety checker {} has no key, using the offline 'local' checker", cfg.decider));
        cfg.decider = "local".into();
    }
    let from_app = cfg.env.var(APP_KEYS_ENV);
    let vendor = key_vendor(&cfg.provider);
    if !vendor_has_key(cfg, &cfg.provider) {
        let v = vendor.clone().unwrap_or_default();
        let env = KEY_ENV_FOR.iter().find(|(k, _)| *k == v).map(|(_, e)| e.to_string()).unwrap_or_else(|| format!("a {v} key"));
        if from_app.is_some() {
            notes.push(format!(
                "model {} needs {env}, which is not saved in rustfall.app: tasks will fail until you paste it in \
                 Settings > Models or pick another model",
                cfg.provider
            ));
        } else {
            notes.push(format!(
                "model {} needs {env}, which is not set: tasks will fail until you export {env}=... before starting \
                 this brain, or pick another model. Keys saved in rustfall.app reach only the brain the app starts",
                cfg.provider
            ));
        }
    } else if let Some(v) = vendor {
        let src = cfg.api_key_source(&v).unwrap_or_default();
        let supplied: Vec<String> =
            from_app.unwrap_or_default().split(',').filter(|s| !s.is_empty()).map(str::to_string).collect();
        let where_ = if supplied.contains(&src) { "from rustfall.app (Keychain)" } else { "from this environment" };
        notes.push(format!("model {} uses {src}, {where_}", cfg.provider));
    }
    notes
}

fn runtime() -> std::io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_current_thread().enable_all().build()
}

/// Resolves when stdin closes. rustfall.app keeps the brain's stdin open;
/// when the app goes away (even a crash or force quit), the brain it started
/// exits with it, so a stale brain with old keys never outlives the app.
async fn stdin_closed() {
    let mut stdin = tokio::io::stdin();
    let mut buf = [0u8; 4096];
    while matches!(stdin.read(&mut buf).await, Ok(n) if n > 0) {}
}

async fn bind(host: &str, port: u16) -> std::io::Result<tokio::net::TcpListener> {
    tokio::net::TcpListener::bind((host, port)).await
}

fn port_in_use(port: u16, io: &mut Io) -> i32 {
    let check = if cfg!(windows) { format!("netstat -ano | findstr :{port}") } else { format!("lsof -i :{port}") };
    let _ = writeln!(
        io.err,
        "error: port {port} is already in use. Another brain may be running (check with: {check}), or pass --port."
    );
    2
}

pub fn cmd_serve(a: &ServeArgs, io: &mut Io) -> Result<i32, ConfigError> {
    if a.test_brain {
        // Hermetic, like clients/scripts/fake_brain.py: no config file, no overrides.
        let defaults = Config::default();
        let cfg = Config {
            provider: a.provider.clone().unwrap_or_else(|| "fake:demo".into()),
            decider: "fake".into(),
            stt: "fake:search".into(),
            // Hermetic: no tasks.sqlite or memory.json unless a data dir is asked for.
            data_dir: a.data_dir.clone().unwrap_or_default(),
            ..defaults
        };
        let rt = runtime().map_err(|e| ConfigError(e.to_string()))?;
        return Ok(rt.block_on(test_brain(cfg, io)));
    }
    let flags = FlagOverrides {
        provider: a.provider.as_deref(),
        decider: a.decider.as_deref(),
        max_turns: None,
        fps: None,
        stt: a.stt.as_deref(),
        runs_dir: a.runs_dir.as_deref(),
    };
    let mut cfg = config_from_args(&a.common, flags)?;
    if a.runs_dir.is_some() {
        cfg.log_sessions = true;
    }
    if let Some(p) = &a.pointer {
        cfg.pointer = p.clone();
    }
    let rt = runtime().map_err(|e| ConfigError(e.to_string()))?;
    if !server::is_loopback(&a.host) && !a.remote_brain {
        let _ = writeln!(
            io.err,
            "error: --host {} is not a loopback address. The brain listens on 127.0.0.1 only; pass --remote-brain \
             to let other machines drive this computer.",
            a.host
        );
        return Ok(2);
    }
    for note in serve_notes(&mut cfg) {
        let _ = writeln!(io.out, "note: {note}");
    }
    let pointer = cfg.pointer.trim().to_lowercase();
    if !pointer.is_empty() && pointer != "off" && pointer != "none" {
        match crate::point::pointer_url(&cfg.pointer, &cfg) {
            Ok(url) => {
                let _ = writeln!(io.out, "pointer lane: {} at {url} (used only by clients with a target app)", cfg.pointer);
            }
            Err(e) => {
                let _ = writeln!(io.err, "error: {}", e.message);
                return Ok(2);
            }
        }
    }
    let exit_with_app = cfg.env.var("RUSTFALL_EXIT_WITH_APP").as_deref() == Some("1");
    let home = cfg.env.home();
    // Never printed: clients get it from the app (env) or the 0600 token file.
    let token = match server::token_from_env(cfg.env.var(server::TOKEN_ENV)) {
        Ok(t) => t,
        Err(e) => {
            let _ = writeln!(io.err, "error: {}", e.message);
            return Ok(2);
        }
    };
    rt.block_on(async {
        let listener = match bind(&a.host, a.port).await {
            Ok(l) => l,
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => return Ok(port_in_use(a.port, io)),
            Err(e) => return Err(ConfigError(e.to_string())),
        };
        let _ = writeln!(
            io.out,
            "brain listening on ws://{}:{}/v1/session (provider={} decider={})",
            a.host, a.port, cfg.provider, cfg.decider
        );
        if a.remote_brain {
            let _ = writeln!(
                io.out,
                "note: every client must send the brain token (~/.rustfall/brain-{}.token on this machine)",
                a.port
            );
        }
        let _ = io.out.flush();
        let stop = async move { if exit_with_app { stdin_closed().await } else { std::future::pending().await } };
        match serve_until(listener, a.port, cfg, &home, token, stop).await {
            Ok(()) => Ok(0),
            Err(e) => {
                let _ = writeln!(io.err, "error: {}", e.message);
                Ok(2)
            }
        }
    })
}

async fn serve_until(
    listener: tokio::net::TcpListener,
    port: u16,
    cfg: Config,
    home: &Path,
    token: String,
    stop: impl Future<Output = ()>,
) -> crate::error::Result<()> {
    tokio::select! {
        r = server::serve(listener, port, cfg, home, Some(token)) => r,
        _ = stop => Ok(()),
    }
}

/// The real brain with the scripted model, for client tests (the Rust
/// counterpart of clients/scripts/fake_brain.py).
async fn test_brain(cfg: Config, io: &mut Io<'_>) -> i32 {
    let listener = match bind("127.0.0.1", 0).await {
        Ok(l) => l,
        Err(e) => {
            let _ = writeln!(io.err, "error: {e}");
            return 2;
        }
    };
    let port = listener.local_addr().map(|a| a.port()).unwrap_or(0);
    // The client tests hand the same token to the brain and the client. With
    // none set, a fresh one goes to ~/.rustfall/brain-<port>.token as usual.
    let env_token = cfg.env.var(server::TOKEN_ENV);
    let generated = env_token.is_none();
    let token = match server::token_from_env(env_token) {
        Ok(t) => t,
        Err(e) => {
            let _ = writeln!(io.err, "error: {}", e.message);
            return 2;
        }
    };
    let _token_file = if generated {
        match server::write_token_file(&cfg.env.home(), port, &token) {
            Ok(g) => Some(g),
            Err(e) => {
                let _ = writeln!(io.err, "error: {}", e.message);
                return 2;
            }
        }
    } else {
        None
    };
    let _ = writeln!(io.out, "PORT {port}");
    let _ = io.out.flush();
    let hub = Hub::with_token(cfg, server::Factories::default(), token);
    tokio::select! {
        _ = server::accept_websockets(hub, listener) => {}
        _ = stdin_closed() => {}
    }
    0
}

pub fn cmd_mcp(a: &McpArgs, io: &mut Io) -> Result<i32, ConfigError> {
    let env = crate::env::process();
    let port = env.var("RUSTFALL_PORT").and_then(|p| p.parse().ok()).unwrap_or(8765);
    let bridge = Arc::new(crate::mcp::Bridge::new(env.home(), port));
    let mcp = Arc::new(crate::mcp::Server::new(bridge.clone()));
    let rt = runtime().map_err(|e| ConfigError(e.to_string()))?;
    let Some(addr) = &a.http else {
        rt.block_on(crate::mcp::run_stdio(mcp));
        return Ok(0);
    };
    let Some((host, port)) = addr.rsplit_once(':') else {
        let _ = writeln!(io.err, "error: --http expects 127.0.0.1:PORT");
        return Ok(2);
    };
    if host != "127.0.0.1" {
        let _ = writeln!(io.err, "error: MCP HTTP requires 127.0.0.1");
        return Ok(2);
    }
    let Ok(port) = port.parse::<u16>() else {
        let _ = writeln!(io.err, "error: --http expects 127.0.0.1:PORT");
        return Ok(2);
    };
    let token = match crate::mcp::http::check_token(env.var("RUSTFALL_MCP_TOKEN").as_deref()) {
        Ok(t) => t,
        Err(e) => {
            let _ = writeln!(io.err, "error: {}", e.message);
            return Ok(2);
        }
    };
    rt.block_on(async {
        let listener = match bind(host, port).await {
            Ok(l) => l,
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => return Ok(port_in_use(port, io)),
            Err(e) => return Err(ConfigError(e.to_string())),
        };
        // A shared local brain must survive individual stateless HTTP requests.
        tokio::select! {
            _ = crate::mcp::http::serve(mcp, listener, &token) => {}
            _ = tokio::signal::ctrl_c() => {}
        }
        crate::mcp::Backend::close(bridge.as_ref()).await;
        Ok(0)
    })
}

#[cfg(test)]
mod tests {
    use super::super::testio::run;

    #[test]
    fn serve_refuses_a_non_loopback_host_without_opt_in() {
        let (code, _, err) = run(&["serve", "--host", "0.0.0.0", "--port", "1"], None);
        assert_eq!(code, 2);
        assert!(err.contains("--remote-brain"), "{err}");
    }

    #[test]
    fn mcp_http_needs_loopback_and_a_token() {
        let (code, _, err) = run(&["mcp", "--http", "0.0.0.0:8766"], None);
        assert_eq!((code, err.contains("requires 127.0.0.1")), (2, true), "{err}");
    }

    #[test]
    fn loopback_hosts() {
        use crate::server::is_loopback;
        assert!(is_loopback("127.0.0.1") && is_loopback("::1") && is_loopback("[::1]") && is_loopback("localhost"));
        assert!(!is_loopback("0.0.0.0") && !is_loopback("192.168.1.2") && !is_loopback("example.com"));
    }
}
