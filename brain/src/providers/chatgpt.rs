//! ChatGPT plan provider: plans through the user's own Codex CLI.
//!
//! `chatgpt:` runs the Codex CLI the user already installed and signed in
//! with (`codex login`), in app-server mode over stdio (JSON-RPC, one JSON
//! object per line). People with a ChatGPT plan can then run Freefall
//! without an API key.
//!
//! - `codex` is found in the usual install folders, then absolute PATH
//!   folders (never empty, relative or current-folder entries), or taken from
//!   an absolute `codex_bin` / FREEFALL_CODEX_BIN. The file and its folder
//!   must be owned by root or the user and not writable by others. It is
//!   never installed or downloaded, and every Codex command runs with that
//!   one path, a trimmed environment (no API keys) and the home or an empty
//!   folder as working folder.
//! - The user's Codex credentials are never read. Sign-in state comes from
//!   the protocol's `account/read` or from `codex login status`, whose output
//!   is classified and never printed.
//! - Codex runs locked down: shell, apps, plugins, browser, computer use,
//!   image tools, sub-agents and web search off; every configured MCP server
//!   disabled (the list must be read in full, and the running app-server must
//!   then report no MCP server on); read-only sandbox; approvals never
//!   granted; ephemeral threads; an empty working folder. The model gets one
//!   tool, `freefall_commands`, whose lines are yielded as plain text, so they
//!   go through the same parser and safety gate as every other provider. Any
//!   other tool interrupts the turn and fails the step closed.
//!
//! Each `stream()` call is one ephemeral thread with one turn. One
//! app-server process is shared per command line.

use std::collections::{HashMap, HashSet, VecDeque};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::future::BoxFuture;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};

use super::base::{Provider, StreamRequest, StreamTiming, TextStream, TimingCell, timing_cell};
use crate::config::Config;
use crate::env::Env;
use crate::error::{Error, Result};
use crate::pyfmt::{py_repr, take_chars};
use crate::types::{Frame, Message};

pub const TOOL_NAME: &str = "freefall_commands";
pub const MAX_LINES_PER_CALL: usize = 24;
pub const MAX_LINE_CHARS: usize = 2000;

pub const TOOL_DESCRIPTION: &str = "Hand Freefall the next command lines to run on the user's Mac. Each string is one \
     command in the Freefall grammar from your instructions (for example: press cmd+t, click 412 230, type \"hello\", \
     done \"summary\"). Freefall checks every line with its safety gate before anything happens.";

pub fn tool_spec() -> Value {
    json!({
        "type": "function",
        "name": TOOL_NAME,
        "description": TOOL_DESCRIPTION,
        "inputSchema": {
            "type": "object",
            "properties": {
                "lines": {
                    "type": "array",
                    "items": {"type": "string"},
                    "minItems": 1,
                    "maxItems": MAX_LINES_PER_CALL,
                    "description": "Command lines, in order, one command per string.",
                }
            },
            "required": ["lines"],
            "additionalProperties": false,
        },
    })
}

pub const TOOL_PREAMBLE: &str = "You are running inside Freefall through the Codex CLI. You have exactly one tool, \
     freefall_commands. Deliver this turn's command lines by calling freefall_commands once with all of them, then end \
     your turn. Do not write the commands as chat text and do not use any other tool.\n\n";

/// Codex features turned off for the Freefall process, when this Codex
/// version has them (an unknown `--disable` name makes Codex refuse to start).
pub const DISABLE_FEATURES: &[&str] = &[
    "shell_tool",
    "unified_exec",
    "apps",
    "plugins",
    "browser_use",
    "browser_use_external",
    "computer_use",
    "in_app_browser",
    "image_generation",
    "view_image",
    "multi_agent",
    "multi_agent_v2",
    "memories",
    "hooks",
    "goals",
    "sleep_tool",
    "tool_suggest",
    "web_search_request",
    "web_search_cached",
    "standalone_web_search",
    "skill_mcp_dependency_install",
    "request_permissions_tool",
];
/// Fail closed: refuse to run a Codex that cannot turn these off.
pub const REQUIRED_DISABLED: &[&str] = &["shell_tool"];
/// Thread items a Freefall turn may contain. Anything else means Codex used a
/// tool it should not have: the turn is interrupted and the step fails.
pub const ALLOWED_ITEMS: &[&str] = &["userMessage", "agentMessage", "reasoning", "plan", "dynamicToolCall", "contextCompaction"];
const V1_APPROVALS: &[&str] = &["execCommandApproval", "applyPatchApproval"];
const V2_APPROVALS: &[&str] = &["item/commandExecution/requestApproval", "item/fileChange/requestApproval"];

pub const SIGN_IN_HINT: &str = "Run `codex login` in Terminal and choose Sign in with ChatGPT.";
pub const INSTALL_HINT: &str = "Freefall could not find a trusted Codex CLI. Install it yourself (see \
     developers.openai.com/codex), run `codex login`, or set codex_bin / FREEFALL_CODEX_BIN to its absolute path.";
pub const MCP_LIST_FAILED: &str = "could not list Codex MCP servers, so Freefall cannot turn them off";

// ------------------------------------------------------------------ finding the CLI
/// Groups whose members can already act as root (macOS): wheel, admin.
const TRUSTED_GIDS: &[u32] = &[0, 80];
const SYSTEM_PATH: &[&str] = &["/usr/bin", "/bin", "/usr/sbin", "/sbin"];

/// Machine-wide install folders (Homebrew, /usr/local).
pub const INSTALL_DIRS: &[&str] = &["/opt/homebrew/bin", "/usr/local/bin"];

/// Where `codex` usually lives. Searched before PATH, so an earlier PATH
/// folder cannot shadow a normal install.
fn candidate_dirs(home: &Path, install_dirs: &[&str]) -> Vec<String> {
    let s = |p: PathBuf| p.to_string_lossy().into_owned();
    let mut dirs = vec![s(home.join(".local/bin"))];
    dirs.extend(install_dirs.iter().map(|d| d.to_string()));
    dirs.extend([
        s(home.join(".npm-global/bin")),
        s(home.join(".bun/bin")),
        s(home.join(".volta/bin")),
        s(home.join(".cargo/bin")),
    ]);
    let mut nvm: Vec<String> = std::fs::read_dir(home.join(".nvm/versions/node"))
        .map(|rd| rd.filter_map(|e| e.ok()).map(|e| s(e.path().join("bin"))).filter(|p| Path::new(p).exists()).collect())
        .unwrap_or_default();
    nvm.sort();
    nvm.reverse();
    dirs.extend(nvm);
    dirs
}

fn getuid() -> u32 {
    // SAFETY: getuid has no preconditions and cannot fail.
    unsafe { libc::getuid() }
}

/// Owned by root or this user, not writable by others (or by a group that is
/// not wheel/admin).
fn safe_owner(path: &Path) -> bool {
    let Ok(st) = std::fs::metadata(path) else {
        return false;
    };
    if !(st.uid() == 0 || st.uid() == getuid()) || st.mode() & 0o002 != 0 {
        return false;
    }
    st.mode() & 0o020 == 0 || TRUSTED_GIDS.contains(&st.gid())
}

fn executable(path: &Path) -> bool {
    let Ok(c) = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()) else {
        return false;
    };
    // SAFETY: c is a valid NUL-terminated path.
    unsafe { libc::access(c.as_ptr(), libc::X_OK) == 0 }
}

/// `path` itself (absolute, unresolved) when it is an executable file that
/// nobody but root, admins or this user can replace: the file, its folder,
/// and the file and folder a symlink points to.
pub fn trusted_executable(path: &Path) -> Option<String> {
    if !path.is_absolute() {
        return None;
    }
    let real = std::fs::canonicalize(path).ok()?;
    if !real.is_file() || !executable(&real) {
        return None;
    }
    let parent = path.parent()?;
    let real_parent = real.parent()?;
    [parent, real.as_path(), real_parent].iter().all(|p| safe_owner(p)).then(|| path.to_string_lossy().into_owned())
}

/// PATH folders that may be searched: absolute only, never empty, relative
/// or the current folder.
fn path_dirs(env: &dyn Env) -> Vec<String> {
    let cwd = std::fs::canonicalize(env.cwd()).ok();
    env.var("PATH")
        .unwrap_or_default()
        .split(':')
        .filter(|e| !e.is_empty() && Path::new(e).is_absolute())
        .filter(|e| cwd.is_none() || std::fs::canonicalize(e).ok() != cwd)
        .map(str::to_string)
        .collect()
}

fn expand_user(p: &str, home: &Path) -> String {
    match p.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => {
            format!("{}{rest}", home.to_string_lossy())
        }
        _ => p.to_string(),
    }
}

/// Absolute path to the user's Codex CLI, or None. Looks only; never installs.
///
/// An explicit `codex_bin` / FREEFALL_CODEX_BIN must be an absolute path to a
/// trusted executable, and nothing else is tried.
pub fn find_codex(codex_bin: &str, env: &dyn Env) -> Option<String> {
    find_codex_in(codex_bin, env, INSTALL_DIRS)
}

/// `find_codex` with the machine-wide install folders given (tests pass none).
pub fn find_codex_in(codex_bin: &str, env: &dyn Env, install_dirs: &[&str]) -> Option<String> {
    let home = env.home();
    let explicit = if codex_bin.trim().is_empty() { env.var("FREEFALL_CODEX_BIN").unwrap_or_default() } else { codex_bin.into() };
    let explicit = explicit.trim();
    if !explicit.is_empty() {
        let p = expand_user(explicit, &home);
        return if Path::new(&p).is_absolute() { trusted_executable(Path::new(&p)) } else { None };
    }
    let mut seen = HashSet::new();
    for folder in candidate_dirs(&home, install_dirs).into_iter().chain(path_dirs(env)) {
        if seen.contains(&folder) || !safe_owner(Path::new(&folder)) {
            continue;
        }
        seen.insert(folder.clone());
        if let Some(found) = trusted_executable(&Path::new(&folder).join("codex")) {
            return Some(found);
        }
    }
    None
}

/// Environment the Codex CLI gets: what it needs to run and reach the network,
/// never the brain's API keys or anything else.
pub const ENV_KEEP: &[&str] = &[
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "TMPDIR",
    "LANG",
    "TERM",
    "CODEX_HOME",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "HTTPS_PROXY",
    "HTTP_PROXY",
    "NO_PROXY",
    "ALL_PROXY",
    "https_proxy",
    "http_proxy",
    "no_proxy",
    "all_proxy",
    "__CF_USER_TEXT_ENCODING",
];

/// A trimmed environment for Codex. PATH holds only trusted folders: where
/// `codex` was found, where it really lives (an npm install runs
/// `#!/usr/bin/env node`), the usual install folders and the system ones.
pub fn child_env(codex: &str, env: &dyn Env) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> =
        env.vars().into_iter().filter(|(k, _)| ENV_KEEP.contains(&k.as_str()) || k.starts_with("LC_")).collect();
    let dir = |p: &Path| p.parent().map(|d| d.to_string_lossy().into_owned()).unwrap_or_default();
    let real = std::fs::canonicalize(codex).unwrap_or_else(|_| PathBuf::from(codex));
    let mut folders = vec![dir(Path::new(codex)), dir(&real)];
    folders.extend(candidate_dirs(&env.home(), INSTALL_DIRS));
    folders.extend(SYSTEM_PATH.iter().map(|s| s.to_string()));
    let mut path: Vec<String> = Vec::new();
    for f in folders {
        if !path.contains(&f) && Path::new(&f).is_dir() && safe_owner(Path::new(&f)) {
            path.push(f);
        }
    }
    out.retain(|(k, _)| k != "PATH");
    out.push(("PATH".into(), path.join(":")));
    out
}

/// Output of one Codex CLI command.
#[derive(Debug, Clone, Default)]
pub struct RunOut {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// Runs a Codex CLI command; None when it could not run or timed out.
pub type RunFn<'a> = &'a dyn Fn(&[String]) -> Option<RunOut>;

/// Run a Codex CLI command: trimmed environment, home folder as the working
/// folder (no project config from wherever the brain was started).
pub fn run_cli(argv: &[String]) -> Option<RunOut> {
    run_with(argv, &crate::env::ProcessEnv, Duration::from_secs(15))
}

pub fn run_with(argv: &[String], env: &dyn Env, timeout: Duration) -> Option<RunOut> {
    let (exe, args) = argv.split_first()?;
    let mut child = Command::new(exe)
        .args(args)
        .env_clear()
        .envs(child_env(exe, env))
        .current_dir(env.home())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    let read = |r: Option<Box<dyn std::io::Read + Send>>| {
        std::thread::spawn(move || {
            let mut s = Vec::new();
            if let Some(mut r) = r {
                let _ = r.read_to_end(&mut s);
            }
            String::from_utf8_lossy(&s).into_owned()
        })
    };
    let out = read(child.stdout.take().map(|s| Box::new(s) as Box<dyn std::io::Read + Send>));
    let err = read(child.stderr.take().map(|s| Box::new(s) as Box<dyn std::io::Read + Send>));
    let deadline = std::time::Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) if std::time::Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    };
    Some(RunOut {
        code: status.code().unwrap_or(-1),
        stdout: out.join().unwrap_or_default(),
        stderr: err.join().unwrap_or_default(),
    })
}

/// "chatgpt", "api-key", "signed-out" or "unknown". Runs `codex login status`
/// and classifies its words; the output itself is never returned or printed.
pub fn login_status(codex: &str, run: RunFn) -> &'static str {
    let Some(r) = run(&[codex.into(), "login".into(), "status".into()]) else {
        return "unknown";
    };
    let text = format!("{}\n{}", r.stdout, r.stderr).to_lowercase();
    if r.code != 0 || text.contains("not logged in") {
        "signed-out"
    } else if text.contains("chatgpt") {
        "chatgpt"
    } else if text.contains("api key") {
        "api-key"
    } else {
        "unknown"
    }
}

pub fn available_features(codex: &str, run: RunFn) -> HashSet<String> {
    match run(&[codex.into(), "features".into(), "list".into()]) {
        Some(r) if r.code == 0 => r.stdout.lines().filter_map(|l| l.split_whitespace().next()).map(str::to_string).collect(),
        _ => HashSet::new(),
    }
}

/// Names of every MCP server in the user's Codex config, or None when the
/// list cannot be read completely. `flags` are the app-server's `--disable`
/// flags: with plugins off, plugin servers are gone, and an override for a
/// server Codex does not have makes it refuse to start.
pub fn mcp_server_names(codex: &str, run: RunFn, flags: &[String]) -> Option<Vec<String>> {
    let mut argv = vec![codex.to_string()];
    argv.extend(flags.iter().cloned());
    argv.extend(["mcp", "list", "--json"].map(String::from));
    let r = run(&argv)?;
    if r.code != 0 {
        return None;
    }
    let Ok(Value::Array(data)) = serde_json::from_str::<Value>(&r.stdout) else {
        return None;
    };
    data.iter()
        .map(|s| match s.get("name") {
            Some(Value::String(n)) if !n.is_empty() => Some(n.clone()),
            _ => None, // an entry we cannot name is a server we cannot turn off
        })
        .collect()
}

fn bare_key(name: &str) -> bool {
    !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// The locked-down `codex app-server` command line. Fails closed when this
/// Codex cannot be locked down.
pub fn launch_argv(codex: &str, run: RunFn) -> Result<Vec<String>> {
    let features = available_features(codex, run);
    let missing: Vec<&str> = REQUIRED_DISABLED.iter().copied().filter(|f| !features.contains(*f)).collect();
    if !missing.is_empty() {
        return Err(Error::provider(format!(
            "this Codex CLI cannot turn off {}, so Freefall will not run it. Update Codex (`codex --version`) and try again.",
            missing.join(", ")
        )));
    }
    let flags: Vec<String> = DISABLE_FEATURES
        .iter()
        .filter(|f| features.contains(**f))
        .flat_map(|f| ["--disable".to_string(), f.to_string()])
        .collect();
    let names = mcp_server_names(codex, run, &flags).ok_or_else(|| Error::provider(MCP_LIST_FAILED))?;
    let mut argv = vec![codex.to_string(), "app-server".into()];
    argv.extend(flags);
    argv.extend(["-c".to_string(), "web_search=\"disabled\"".to_string()]);
    for name in names {
        // every server, also those already off: the override is what we can prove
        if !bare_key(&name) {
            return Err(Error::provider(format!(
                "cannot turn off the Codex MCP server {} for Freefall; rename or disable it in ~/.codex/config.toml",
                py_repr(&name)
            )));
        }
        argv.extend(["-c".to_string(), format!("mcp_servers.{name}.enabled=false")]);
    }
    Ok(argv)
}

/// The MCP server names `launch_argv` turned off.
pub fn disabled_mcp_servers(argv: &[String]) -> HashSet<String> {
    argv.iter()
        .filter_map(|a| a.strip_prefix("mcp_servers.").and_then(|r| r.strip_suffix(".enabled=false")))
        .map(str::to_string)
        .collect()
}

fn opt_repr(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => py_repr(s),
        Some(other) => crate::providers::http::value_str(other),
        None => "None".into(),
    }
}

/// Ask the running app-server which MCP servers it has. Every one must be a
/// server Freefall turned off, with no tools. Anything else, or no answer,
/// stops the provider before any thread starts.
pub async fn verify_no_mcp(client: &CodexClient, disabled: &HashSet<String>) -> Result<()> {
    let mut cursor: Option<String> = None;
    for _ in 0..50 {
        let mut params = json!({"detail": "toolsAndAuthOnly"});
        if let Some(c) = &cursor {
            params["cursor"] = json!(c);
        }
        let page = client.request("mcpServerStatus/list", params, Duration::from_secs(30)).await.map_err(|e| {
            Error::provider(format!(
                "could not confirm that Codex MCP servers are off ({e}), so Freefall will not use this Codex"
            ))
        })?;
        let Some(data) = page.get("data").and_then(Value::as_array) else {
            return Err(Error::provider("could not confirm that Codex MCP servers are off (unexpected answer)"));
        };
        for server in data {
            let name = server.get("name");
            let off = name.and_then(Value::as_str).is_some_and(|n| disabled.contains(n));
            if !off || truthy(server.get("tools")) {
                return Err(Error::provider(format!(
                    "the Codex MCP server {} is still on, so Freefall will not use this Codex. Disable it in ~/.codex/config.toml",
                    opt_repr(name)
                )));
            }
        }
        cursor = page.get("nextCursor").and_then(Value::as_str).filter(|c| !c.is_empty()).map(str::to_string);
        if cursor.is_none() {
            return Ok(());
        }
    }
    Err(Error::provider("could not confirm that Codex MCP servers are off (too many pages)"))
}

fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
        Some(Value::Number(n)) => n.as_f64() != Some(0.0),
    }
}

// ---------------------------------------------------------------------- transport
/// One JSON-RPC peer: newline-delimited JSON objects.
pub trait RpcTransport: Send + Sync {
    fn send(&self, msg: Value) -> BoxFuture<'_, Result<()>>;
    /// Next message, or None when the peer is gone.
    fn recv(&self) -> BoxFuture<'_, Option<Map<String, Value>>>;
    fn close(&self) -> BoxFuture<'_, ()>;
    fn stderr_tail(&self) -> String {
        String::new()
    }
}

/// Runs the Codex CLI as a child process and speaks JSON-RPC on its stdio.
pub struct ProcessTransport {
    child: Mutex<Option<tokio::process::Child>>,
    stdin: tokio::sync::Mutex<Option<tokio::process::ChildStdin>>,
    stdout: tokio::sync::Mutex<Option<BufReader<tokio::process::ChildStdout>>>,
    err: Arc<Mutex<VecDeque<String>>>,
    err_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl ProcessTransport {
    pub fn start(argv: &[String], cwd: Option<&str>, env: Vec<(String, String)>) -> Result<Self> {
        let (exe, args) = argv.split_first().ok_or_else(|| Error::provider("could not start the Codex CLI (no command)"))?;
        let mut cmd = tokio::process::Command::new(exe);
        cmd.args(args)
            .env_clear()
            .envs(env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Some(c) = cwd {
            cmd.current_dir(c);
        }
        let mut child =
            cmd.spawn().map_err(|e| Error::provider(format!("could not start the Codex CLI ({})", crate::env::strerror(&e))))?;
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().map(BufReader::new);
        let err = Arc::new(Mutex::new(VecDeque::new()));
        let err_task = child.stderr.take().map(|stderr| {
            let err = err.clone();
            tokio::spawn(async move {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let mut q = err.lock().unwrap();
                    if q.len() == 20 {
                        q.pop_front();
                    }
                    q.push_back(line.trim_end().to_string());
                }
            })
        });
        Ok(ProcessTransport {
            child: Mutex::new(Some(child)),
            stdin: tokio::sync::Mutex::new(stdin),
            stdout: tokio::sync::Mutex::new(stdout),
            err,
            err_task: Mutex::new(err_task),
        })
    }
}

impl RpcTransport for ProcessTransport {
    fn send(&self, msg: Value) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            let mut guard = self.stdin.lock().await;
            let stdin = guard.as_mut().ok_or_else(|| Error::provider("the Codex CLI is not running"))?;
            let mut line = serde_json::to_vec(&msg).unwrap_or_default();
            line.push(b'\n');
            let r = async {
                stdin.write_all(&line).await?;
                stdin.flush().await
            }
            .await;
            r.map_err(|_| Error::provider("the Codex CLI closed its input"))
        })
    }

    fn recv(&self) -> BoxFuture<'_, Option<Map<String, Value>>> {
        Box::pin(async move {
            let mut guard = self.stdout.lock().await;
            let stdout = guard.as_mut()?;
            let mut line = Vec::new();
            loop {
                line.clear();
                match stdout.read_until(b'\n', &mut line).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        if let Ok(Value::Object(m)) = serde_json::from_slice::<Value>(&line) {
                            return Some(m);
                        }
                    }
                }
            }
            // Gone: let the stderr reader catch the last words for the error.
            let task = self.err_task.lock().unwrap().take();
            if let Some(task) = task {
                let _ = tokio::time::timeout(Duration::from_secs(1), task).await;
            }
            None
        })
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            self.stdin.lock().await.take(); // EOF asks Codex to exit
            let child = self.child.lock().unwrap().take();
            if let Some(mut child) = child {
                if tokio::time::timeout(Duration::from_secs(2), child.wait()).await.is_err() {
                    let _ = child.start_kill();
                    let _ = child.wait().await;
                }
            }
            if let Some(t) = self.err_task.lock().unwrap().take() {
                t.abort();
            }
        })
    }

    fn stderr_tail(&self) -> String {
        let q = self.err.lock().unwrap();
        let skip = q.len().saturating_sub(3);
        let joined = q.iter().skip(skip).cloned().collect::<Vec<_>>().join(" | ");
        let n = joined.chars().count();
        joined.chars().skip(n.saturating_sub(400)).collect()
    }
}

impl Drop for ProcessTransport {
    fn drop(&mut self) {
        if let Some(child) = self.child.get_mut().unwrap().as_mut() {
            let _ = child.start_kill();
        }
    }
}

// ------------------------------------------------------------------ JSON-RPC client
type Pending = HashMap<u64, oneshot::Sender<Result<Map<String, Value>>>>;
type Threads = HashMap<String, mpsc::UnboundedSender<Option<Map<String, Value>>>>;

/// JSON-RPC client for `codex app-server`. Routes server requests and
/// notifications to the thread they belong to.
pub struct CodexClient {
    pub t: Arc<dyn RpcTransport>,
    next: AtomicU64,
    pending: Mutex<Pending>,
    threads: Mutex<Threads>,
    closed: AtomicBool,
    pub account: Mutex<Option<Value>>,
    reader: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

/// Marks the client closed and fails every waiter when the read loop ends,
/// also when its runtime is dropped under it.
struct ReaderGuard(Arc<CodexClient>);

impl Drop for ReaderGuard {
    fn drop(&mut self) {
        let c = &self.0;
        c.closed.store(true, Ordering::SeqCst);
        let tail = c.t.stderr_tail();
        let gone = format!("the Codex CLI stopped{}", if tail.is_empty() { String::new() } else { format!(": {tail}") });
        for (_, tx) in c.pending.lock().unwrap().drain() {
            let _ = tx.send(Err(Error::provider(gone.clone())));
        }
        for tx in c.threads.lock().unwrap().values() {
            let _ = tx.send(None);
        }
    }
}

impl CodexClient {
    pub fn new(t: Arc<dyn RpcTransport>) -> Arc<Self> {
        Arc::new(CodexClient {
            t,
            next: AtomicU64::new(0),
            pending: Mutex::new(HashMap::new()),
            threads: Mutex::new(HashMap::new()),
            closed: AtomicBool::new(false),
            account: Mutex::new(None),
            reader: Mutex::new(None),
        })
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst) || self.reader.lock().unwrap().as_ref().is_some_and(|h| h.is_finished())
    }

    pub async fn start(self: &Arc<Self>) -> Result<()> {
        let me = self.clone();
        *self.reader.lock().unwrap() = Some(tokio::spawn(async move {
            let guard = ReaderGuard(me);
            guard.0.read_loop().await;
        }));
        let init = json!({
            "clientInfo": {"name": "freefall", "title": "Freefall", "version": crate::VERSION},
            "capabilities": {"experimentalApi": true}, // needed for dynamicTools
        });
        self.request("initialize", init, Duration::from_secs(30)).await?;
        self.t.send(json!({"method": "initialized"})).await?;
        let acct = self.request("account/read", json!({}), Duration::from_secs(30)).await?;
        *self.account.lock().unwrap() = acct.get("account").filter(|a| !a.is_null()).cloned();
        Ok(())
    }

    async fn read_loop(self: &Arc<Self>) {
        while let Some(msg) = self.t.recv().await {
            if msg.contains_key("method") {
                let tid = msg.get("params").and_then(|p| p.get("threadId")).and_then(Value::as_str).map(str::to_string);
                let tx = tid.and_then(|t| self.threads.lock().unwrap().get(&t).cloned());
                match tx {
                    Some(tx) => {
                        let _ = tx.send(Some(msg));
                    }
                    // a server request for no thread we run: refuse it
                    None if msg.contains_key("id") => {
                        self.reply(&msg, None, Some(json!({"code": -32601, "message": "not supported by Freefall"}))).await
                    }
                    None => {}
                }
            } else if let Some(id) = msg.get("id").and_then(Value::as_u64) {
                let tx = self.pending.lock().unwrap().remove(&id);
                if let Some(tx) = tx {
                    let _ = tx.send(Ok(msg));
                }
            }
        }
    }

    pub async fn request(&self, method: &str, params: Value, timeout: Duration) -> Result<Value> {
        if self.is_closed() {
            return Err(Error::provider("the Codex CLI is not running"));
        }
        let rid = self.next.fetch_add(1, Ordering::SeqCst) + 1;
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(rid, tx);
        if let Err(e) = self.t.send(json!({"method": method, "id": rid, "params": params})).await {
            self.pending.lock().unwrap().remove(&rid);
            return Err(e);
        }
        let msg = match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(r)) => r?,
            Ok(Err(_)) => return Err(Error::provider("the Codex CLI stopped")),
            Err(_) => {
                self.pending.lock().unwrap().remove(&rid);
                return Err(Error::provider(format!("the Codex CLI did not answer {method} in {:.0} s", timeout.as_secs_f64())));
            }
        };
        if let Some(err) = msg.get("error") {
            let m = err.get("message").filter(|m| truthy(Some(m))).map(crate::providers::http::value_str);
            return Err(Error::provider(format!(
                "Codex {method} failed: {}",
                take_chars(&m.unwrap_or_else(|| "error".into()), 200)
            )));
        }
        Ok(msg.get("result").cloned().unwrap_or(Value::Null))
    }

    pub async fn reply(&self, request: &Map<String, Value>, result: Option<Value>, error: Option<Value>) {
        let mut body = json!({"id": request.get("id").cloned().unwrap_or(Value::Null)});
        match error {
            Some(e) => body["error"] = e,
            None => body["result"] = result.unwrap_or(Value::Null),
        }
        let _ = self.t.send(body).await;
    }

    pub fn subscribe(&self, thread_id: &str) -> mpsc::UnboundedReceiver<Option<Map<String, Value>>> {
        let (tx, rx) = mpsc::unbounded_channel();
        if self.is_closed() {
            let _ = tx.send(None);
        }
        self.threads.lock().unwrap().insert(thread_id.to_string(), tx);
        rx
    }

    pub fn unsubscribe(&self, thread_id: &str) {
        self.threads.lock().unwrap().remove(thread_id);
    }

    pub async fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.t.close().await;
        let reader = self.reader.lock().unwrap().take();
        if let Some(r) = reader {
            r.abort();
        }
    }
}

/// Builds the transport for an app-server command line (tests inject one).
pub type TransportFactory = Arc<dyn Fn(&[String], Option<&str>) -> Result<Arc<dyn RpcTransport>> + Send + Sync>;

/// One app-server per command line.
static CLIENTS: Mutex<Vec<(Vec<String>, Arc<CodexClient>)>> = Mutex::new(Vec::new());
static LAUNCH: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn take_client(key: &[String]) -> Option<Arc<CodexClient>> {
    let mut clients = CLIENTS.lock().unwrap();
    let i = clients.iter().position(|(k, _)| k == key)?;
    Some(clients.remove(i).1)
}

pub async fn shared_client(argv: &[String], cwd: Option<&str>, factory: Option<TransportFactory>) -> Result<Arc<CodexClient>> {
    let _lock = LAUNCH.lock().await;
    if let Some(old) = take_client(argv) {
        if !old.is_closed() {
            CLIENTS.lock().unwrap().push((argv.to_vec(), old.clone()));
            return Ok(old);
        }
        old.close().await; // its runtime or process is gone
    }
    let transport: Arc<dyn RpcTransport> = match &factory {
        Some(f) => f(argv, cwd)?,
        None => Arc::new(ProcessTransport::start(argv, cwd, child_env(&argv[0], &crate::env::ProcessEnv))?),
    };
    let client = CodexClient::new(transport);
    let ready = async {
        client.start().await?;
        verify_no_mcp(&client, &disabled_mcp_servers(argv)).await
    }
    .await;
    if let Err(e) = ready {
        client.close().await;
        return Err(e);
    }
    CLIENTS.lock().unwrap().push((argv.to_vec(), client.clone()));
    Ok(client)
}

/// Stop every app-server this process started (tests, shutdown).
pub async fn close_all() {
    let all: Vec<_> = std::mem::take(&mut *CLIENTS.lock().unwrap());
    for (_, c) in all {
        c.close().await;
    }
}

// ------------------------------------------------------------------------ provider
/// Tool arguments -> clean command lines (strings only, no blank lines, capped).
pub fn split_lines(raw: &Value) -> Vec<String> {
    let items = match raw {
        Value::Object(m) => m.get("lines").cloned().unwrap_or(Value::Null),
        other => other.clone(),
    };
    let items = match items {
        Value::String(s) => vec![Value::String(s)],
        Value::Array(a) => a,
        _ => return Vec::new(),
    };
    let mut out = Vec::new();
    for item in items.iter().take(MAX_LINES_PER_CALL) {
        let Some(s) = item.as_str() else { continue };
        for line in s.replace('\r', "\n").split('\n') {
            let line = line.trim();
            if !line.is_empty() {
                out.push(take_chars(line, MAX_LINE_CHARS).to_string());
            }
        }
    }
    out.truncate(MAX_LINES_PER_CALL);
    out
}

/// (instructions, turn input). Images go inline as data URLs, never to disk.
pub fn build_input(messages: &[Message], images: &[Frame]) -> (String, Vec<Value>) {
    let system: Vec<&str> =
        messages.iter().filter(|m| m.role.as_str() == "system" && !m.content.is_empty()).map(|m| m.content.as_str()).collect();
    let convo: Vec<&Message> = messages.iter().filter(|m| m.role.as_str() != "system" && !m.content.is_empty()).collect();
    let text = if convo.len() == 1 {
        convo[0].content.clone()
    } else {
        convo.iter().map(|m| format!("[{}]\n{}", m.role.as_str(), m.content)).collect::<Vec<_>>().join("\n\n")
    };
    let mut items: Vec<Value> = images.iter().map(|f| json!({"type": "image", "url": f.data_url()})).collect();
    let text = if text.is_empty() { "Look at the screen and choose the next commands.".to_string() } else { text };
    items.push(json!({"type": "text", "text": text, "text_elements": []}));
    (format!("{TOOL_PREAMBLE}{}", system.join("\n\n")), items)
}

struct Inner {
    model: String,
    codex_bin: Option<String>,
    workdir: Option<String>,
    effort: String,
    argv: Mutex<Option<Vec<String>>>,
    factory: Option<TransportFactory>,
    turn_timeout: Duration,
}

/// Plans with the user's ChatGPT plan through their own Codex CLI.
pub struct ChatGPTProvider {
    inner: Arc<Inner>,
    pub timing: TimingCell,
}

impl ChatGPTProvider {
    pub fn new(model: &str, codex_bin: Option<String>, workdir: Option<String>, effort: &str) -> Self {
        let model = if model == "default" { "" } else { model };
        ChatGPTProvider {
            inner: Arc::new(Inner {
                model: model.into(),
                codex_bin,
                workdir,
                effort: effort.into(),
                argv: Mutex::new(None),
                factory: None,
                turn_timeout: Duration::from_secs(90),
            }),
            timing: timing_cell(),
        }
    }

    /// A provider with a fixed app-server command line and transport (tests).
    pub fn with_transport(model: &str, argv: Vec<String>, factory: Option<TransportFactory>) -> Self {
        let p = Self::new(model, None, None, "low");
        let mut inner = Arc::into_inner(p.inner).expect("fresh provider");
        inner.argv = Mutex::new(Some(argv));
        inner.factory = factory;
        ChatGPTProvider { inner: Arc::new(inner), timing: p.timing }
    }

    pub fn turn_timeout(mut self, t: Duration) -> Self {
        Arc::get_mut(&mut self.inner).expect("not streaming yet").turn_timeout = t;
        self
    }

    pub fn codex_bin(&self) -> Option<&str> {
        self.inner.codex_bin.as_deref()
    }
}

impl Inner {
    async fn launch(self: &Arc<Self>) -> Result<Vec<String>> {
        if let Some(a) = self.argv.lock().unwrap().clone() {
            return Ok(a);
        }
        let codex = self.codex_bin.clone().ok_or_else(|| Error::provider(INSTALL_HINT))?;
        let argv = tokio::task::spawn_blocking(move || launch_argv(&codex, &run_cli))
            .await
            .map_err(|e| Error::provider(format!("could not inspect the Codex CLI ({e})")))??;
        *self.argv.lock().unwrap() = Some(argv.clone());
        Ok(argv)
    }

    async fn client(self: &Arc<Self>) -> Result<Arc<CodexClient>> {
        let argv = self.launch().await?;
        if let Some(w) = &self.workdir {
            use std::os::unix::fs::DirBuilderExt;
            let _ = std::fs::DirBuilder::new().recursive(true).mode(0o700).create(w);
        }
        let client = shared_client(&argv, self.workdir.as_deref(), self.factory.clone()).await?;
        if client.account.lock().unwrap().is_none() {
            return Err(Error::provider(format!("the Codex CLI is not signed in. {SIGN_IN_HINT}")));
        }
        Ok(client)
    }

    fn thread_params(&self, instructions: &str) -> Value {
        let mut p = json!({
            "baseInstructions": instructions,
            "sandbox": "read-only",
            "approvalPolicy": "never",
            "ephemeral": true,
            "dynamicTools": [tool_spec()],
            "config": {"web_search": "disabled"},
            "serviceName": "freefall",
        });
        if let Some(w) = &self.workdir {
            p["cwd"] = json!(w);
        }
        if !self.model.is_empty() {
            p["model"] = json!(self.model);
        }
        p
    }
}

/// Cleanup for one turn, run however the stream ends (finished, error, or
/// dropped by the brain mid-turn: then Codex is told to stop too).
struct TurnGuard {
    client: Arc<CodexClient>,
    thread_id: String,
    turn_id: String,
    finished: bool,
    timing: TimingCell,
}

impl Drop for TurnGuard {
    fn drop(&mut self) {
        self.client.unsubscribe(&self.thread_id);
        if !self.turn_id.is_empty() && !self.finished && !self.client.is_closed() {
            // Fire and forget, so cancellation is never held up.
            if let Ok(rt) = tokio::runtime::Handle::try_current() {
                let (client, params) = (self.client.clone(), json!({"threadId": self.thread_id, "turnId": self.turn_id}));
                rt.spawn(async move {
                    let _ = client.request("turn/interrupt", params, Duration::from_secs(5)).await;
                });
            }
        }
        self.timing.lock().unwrap().mark_done();
    }
}

async fn deny(client: &CodexClient, msg: &Map<String, Value>) {
    let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
    if V2_APPROVALS.contains(&method) {
        client.reply(msg, Some(json!({"decision": "cancel"})), None).await;
    } else if V1_APPROVALS.contains(&method) {
        client.reply(msg, Some(json!({"decision": "abort"})), None).await;
    } else {
        client.reply(msg, None, Some(json!({"code": -32601, "message": "not supported by Freefall"}))).await;
    }
}

fn err_message(v: Option<&Value>, default: &str) -> String {
    let m = v.and_then(|e| e.get("message")).filter(|m| truthy(Some(m))).map(crate::providers::http::value_str);
    take_chars(&m.unwrap_or_else(|| default.into()), 200).to_string()
}

impl Provider for ChatGPTProvider {
    fn name(&self) -> String {
        format!("chatgpt:{}", if self.inner.model.is_empty() { "default" } else { &self.inner.model })
    }
    fn timing(&self) -> Option<StreamTiming> {
        Some(*self.timing.lock().unwrap())
    }
    fn stream(&self, req: StreamRequest) -> TextStream {
        *self.timing.lock().unwrap() = StreamTiming::new();
        let inner = self.inner.clone();
        let timing = self.timing.clone();
        Box::pin(async_stream::try_stream! {
            let client = inner.client().await?;
            let (instructions, items) = build_input(&req.messages, &req.images);
            let started = client.request("thread/start", inner.thread_params(&instructions), Duration::from_secs(60)).await?;
            let thread_id = started.get("thread").and_then(|t| t.get("id")).map(crate::providers::http::value_str).unwrap_or_default();
            let thread_id = if thread_id == "None" { String::new() } else { thread_id };
            if thread_id.is_empty() {
                Err(Error::provider("Codex thread/start returned no thread id"))?;
            }
            let mut rx = client.subscribe(&thread_id);
            let mut guard = TurnGuard { client: client.clone(), thread_id: thread_id.clone(), turn_id: String::new(), finished: false, timing: timing.clone() };
            let mut sent_lines = 0usize;
            let mut text = String::new();
            let mut turn_params = json!({"threadId": thread_id, "input": items});
            if !inner.effort.is_empty() {
                turn_params["effort"] = json!(inner.effort);
            }
            let turn = client.request("turn/start", turn_params, Duration::from_secs(60)).await?;
            guard.turn_id = turn.get("turn").and_then(|t| t.get("id")).and_then(Value::as_str).unwrap_or("").to_string();
            timing.lock().unwrap().mark_headers();
            let deadline = tokio::time::Instant::now() + inner.turn_timeout;
            loop {
                let msg = match tokio::time::timeout_at(deadline, rx.recv()).await {
                    Err(_) => Err(Error::provider(format!("the Codex turn took longer than {:.0} s", inner.turn_timeout.as_secs_f64())))?,
                    Ok(Some(Some(m))) => m,
                    Ok(_) => {
                        let tail = client.t.stderr_tail();
                        Err(Error::provider(format!("the Codex CLI stopped mid-turn{}", if tail.is_empty() { String::new() } else { format!(": {tail}") })))?
                    }
                };
                let method = msg.get("method").and_then(Value::as_str).unwrap_or("").to_string();
                let params = msg.get("params").cloned().unwrap_or(Value::Null);
                if msg.contains_key("id") {
                    // a request from Codex
                    let no_ns = !truthy(params.get("namespace"));
                    if method == "item/tool/call" && params.get("tool").and_then(Value::as_str) == Some(TOOL_NAME) && no_ns {
                        let lines = split_lines(params.get("arguments").unwrap_or(&Value::Null));
                        let answer = format!(
                            "Freefall received {} line(s). Each one goes through its safety gate; you will see the result in the \
                             next screenshot. End your turn now.",
                            lines.len()
                        );
                        client.reply(&msg, Some(json!({"success": true, "contentItems": [{"type": "inputText", "text": answer}]})), None).await;
                        for line in lines {
                            timing.lock().unwrap().mark_token();
                            sent_lines += 1;
                            yield format!("{line}\n");
                        }
                        continue;
                    }
                    deny(&client, &msg).await;
                    let what = if method.is_empty() { "a tool".to_string() } else { method.clone() };
                    Err(Error::provider(format!("Codex asked for {what}, which Freefall does not allow; the step was stopped")))?;
                }
                match method.as_str() {
                    "item/started" => {
                        let item = params.get("item").cloned().unwrap_or(Value::Null);
                        let kind = item.get("type").and_then(Value::as_str);
                        let tool = item.get("tool").and_then(Value::as_str);
                        let allowed = kind.is_some_and(|k| ALLOWED_ITEMS.contains(&k));
                        if !allowed || (kind == Some("dynamicToolCall") && tool != Some(TOOL_NAME)) {
                            let kind = kind.map(str::to_string).unwrap_or_else(|| "None".into());
                            Err(Error::provider(format!("Codex started a {kind} step, which Freefall does not allow; the step was stopped")))?;
                        }
                    }
                    "item/agentMessage/delta" => {
                        if let Some(d) = params.get("delta").filter(|d| truthy(Some(d))) {
                            text.push_str(&crate::providers::http::value_str(d));
                        }
                    }
                    "thread/tokenUsage/updated" => {
                        let last = params.get("tokenUsage").and_then(|u| u.get("last")).cloned().unwrap_or(Value::Null);
                        let mut t = timing.lock().unwrap();
                        if let Some(n) = last.get("inputTokens").and_then(Value::as_i64) {
                            t.input_tokens = Some(n);
                        }
                        if let Some(n) = last.get("outputTokens").and_then(Value::as_i64) {
                            t.output_tokens = Some(n);
                        }
                    }
                    "error" if !truthy(params.get("willRetry")) => {
                        Err(Error::provider(format!("Codex error: {}", err_message(params.get("error"), "unknown"))))?;
                    }
                    "turn/completed" => {
                        guard.finished = true;
                        let t = params.get("turn").cloned().unwrap_or(Value::Null);
                        if t.get("status").and_then(Value::as_str) == Some("failed") {
                            Err(Error::provider(format!("Codex turn failed: {}", err_message(t.get("error"), "unknown"))))?;
                        }
                        break;
                    }
                    _ => {}
                }
            }
            if sent_lines == 0 && !text.trim().is_empty() {
                // The model wrote its lines as chat text: the parser and the
                // safety gate decide what they are, as for any text provider.
                timing.lock().unwrap().mark_token();
                yield format!("{}\n", text.trim());
            }
            drop(guard);
        })
    }
}

pub fn create(model: &str, config: &Config) -> Result<ChatGPTProvider> {
    let data_dir = if config.data_dir.is_empty() {
        config.env.home().join(".freefall")
    } else {
        PathBuf::from(expand_user(&config.data_dir, &config.env.home()))
    };
    Ok(ChatGPTProvider::new(
        model,
        find_codex(&config.codex_bin, config.env.as_ref()),
        Some(data_dir.join("chatgpt-workdir").to_string_lossy().into_owned()),
        &config.codex_effort,
    ))
}
