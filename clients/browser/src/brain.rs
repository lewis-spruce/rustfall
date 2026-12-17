//! A brain of the harness's own: `rustfall serve` on a free loopback port,
//! with a fresh token, its own data folder (no tasks or memory of the
//! user's), and its run logs in the eval's output folder. It exits when the
//! harness drops it or dies (`RUSTFALL_EXIT_WITH_APP`: its stdin closes).

use std::fs::File;
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::time::{Duration, Instant};

use rustfall_client_core::transport::{TOKEN_ENV, clear_brain_token, new_token, set_brain_token};

/// Provider arguments when none are given: the ChatGPT plan through the
/// signed-in Codex CLI (no API key), and the offline safety checker.
pub const DEFAULT_ARGS: &str = "--provider chatgpt: --decider local";
/// Env var naming the `rustfall` binary to spawn.
pub const BIN_ENV: &str = "RUSTFALL_BIN";

/// The `rustfall` binary: `RUSTFALL_BIN`, next to this executable, or the
/// workspace's release build.
pub fn find_bin() -> Result<PathBuf, String> {
    if let Some(p) = std::env::var_os(BIN_ENV).filter(|p| !p.is_empty()) {
        return Ok(PathBuf::from(p));
    }
    let name = if cfg!(windows) { "rustfall.exe" } else { "rustfall" };
    let beside = std::env::current_exe().ok().and_then(|e| e.parent().map(|d| d.join(name)));
    let release = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/release").join(name);
    [beside, Some(release)]
        .into_iter()
        .flatten()
        .find(|p| p.is_file())
        .ok_or_else(|| format!("no rustfall binary: run `cargo build --release --locked -p rustfall-brain` or set {BIN_ENV}"))
}

/// Split a command line on whitespace, keeping 'single' or "double" quoted parts.
pub fn split_args(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut any = false;
    for c in s.chars() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), c) => cur.push(c),
            (None, '"' | '\'') => {
                quote = Some(c);
                any = true;
            }
            (None, c) if c.is_whitespace() => {
                if any || !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
                any = false;
            }
            (None, c) => cur.push(c),
        }
    }
    if any || !cur.is_empty() {
        out.push(cur);
    }
    out
}

pub struct SpawnedBrain {
    child: Child,
    _stdin: Option<ChildStdin>,
    pub port: u16,
    pub log: PathBuf,
}

fn free_port() -> Result<u16, String> {
    let l = TcpListener::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
    Ok(l.local_addr().map_err(|e| e.to_string())?.port())
}

impl SpawnedBrain {
    /// Start `bin serve --port P ARGS --runs-dir RUNS` in `dir`, and wait
    /// until it listens.
    pub fn start(bin: &Path, args: &[String], dir: &Path) -> Result<SpawnedBrain, String> {
        let runs = dir.join("runs");
        let data = dir.join("brain-data");
        for d in [&runs, &data] {
            std::fs::create_dir_all(d).map_err(|e| format!("cannot create {}: {e}", d.display()))?;
        }
        let log = dir.join("brain.log");
        let out = File::create(&log).map_err(|e| format!("cannot create {}: {e}", log.display()))?;
        let err = out.try_clone().map_err(|e| e.to_string())?;
        let port = free_port()?;
        let token = new_token()?;
        let mut child = Command::new(bin)
            .arg("serve")
            .args(["--port", &port.to_string()])
            .args(args)
            .arg("--runs-dir")
            .arg(&runs)
            .current_dir(dir)
            .env(TOKEN_ENV, &token)
            .env("RUSTFALL_DATA_DIR", &data)
            .env("RUSTFALL_EXIT_WITH_APP", "1")
            .stdin(Stdio::piped())
            .stdout(out)
            .stderr(err)
            .spawn()
            .map_err(|e| format!("cannot start {}: {e}", bin.display()))?;
        let stdin = child.stdin.take();
        set_brain_token(port, &token);
        let mut brain = SpawnedBrain { child, _stdin: stdin, port, log };
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if let Ok(Some(status)) = brain.child.try_wait() {
                let said = std::fs::read_to_string(&brain.log).unwrap_or_default();
                return Err(format!("the brain exited at start ({status}): {}", said.trim()));
            }
            if TcpStream::connect_timeout(&([127, 0, 0, 1], port).into(), Duration::from_millis(200)).is_ok() {
                return Ok(brain);
            }
            if Instant::now() >= deadline {
                return Err(format!("the brain did not listen on port {port} within 30 s (see {})", brain.log.display()));
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    pub fn url(&self) -> String {
        format!("ws://127.0.0.1:{}/v1/session", self.port)
    }
}

impl Drop for SpawnedBrain {
    fn drop(&mut self) {
        self._stdin.take();
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && matches!(self.child.try_wait(), Ok(None)) {
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        clear_brain_token(self.port);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_serve_arguments_like_a_shell() {
        assert_eq!(split_args(DEFAULT_ARGS), ["--provider", "chatgpt:", "--decider", "local"]);
        assert_eq!(split_args(r#"--provider "openai:gpt 5"  --x ''"#), ["--provider", "openai:gpt 5", "--x", ""]);
        assert!(split_args("   ").is_empty());
    }
}
