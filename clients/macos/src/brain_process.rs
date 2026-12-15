//! Starts the local brain the way rustfall.app does, and stops it. Ported
//! from Freefall's `BrainProcess.swift`.
//!
//! What runs is chosen by [`crate::brain_launch::command`]: the native
//! `rustfall serve` binary `brain.json` names, else the one next to the app
//! bundle. Keys reach
//! the child through its environment only (never arguments, never the log),
//! and only for a brain this object starts: a brain someone else runs, or a
//! remote one, is used as is and the keys are not even read.
//!
//! Each start makes a fresh WebSocket token: the child gets it in its
//! environment, and this process's client transport uses it for that port.
//!
//! The child's stdin is a pipe this process holds; the brain exits when it
//! closes, so a crashed app never leaves a brain behind.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::time::{Duration, Instant};

use crate::brain_launch::{self, Install};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Someone else's brain answered (or a remote brain): used as is.
    AlreadyRunning,
    Started,
    /// Plain words for the UI.
    Failed(String),
}

fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/"))
}

/// ~/Library/Logs/rustfall/brain.log
pub fn default_log_path() -> PathBuf {
    home().join("Library/Logs/rustfall/brain.log")
}

/// ~/Library/Application Support/rustfall/brain.json, written by `make app`.
pub fn install_path() -> PathBuf {
    home().join("Library/Application Support/rustfall/brain.json")
}

pub fn read_install() -> Option<Install> {
    read_install_from(&install_path())
}

pub fn read_install_from(path: &Path) -> Option<Install> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

/// True when something accepts TCP connections on host:port.
pub fn listening(host: &str, port: u16) -> bool {
    let host = if host == "::1" { "127.0.0.1" } else { host };
    let addrs: Vec<SocketAddr> = match (host, port).to_socket_addrs() {
        Ok(a) => a.collect(),
        Err(_) => return false,
    };
    addrs.iter().any(|a| TcpStream::connect_timeout(a, Duration::from_millis(300)).is_ok())
}

pub struct BrainProcess {
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    pub spec: Option<String>,
    pub decider: Option<String>,
    keys_print: Option<u64>,
    /// The port of the brain we started, whose token the transport holds.
    port: Option<u16>,
    pub start_timeout: Duration,
    /// None: read `brain.json` at start.
    pub install: Option<Install>,
    pub bundle_path: String,
    pub log_path: PathBuf,
    pub base_environment: HashMap<String, String>,
}

impl Default for BrainProcess {
    fn default() -> Self {
        Self::new()
    }
}

impl BrainProcess {
    pub fn new() -> Self {
        BrainProcess {
            child: None,
            stdin: None,
            spec: None,
            decider: None,
            keys_print: None,
            port: None,
            start_timeout: Duration::from_secs(25),
            install: None,
            bundle_path: String::new(),
            log_path: default_log_path(),
            base_environment: std::env::vars().collect(),
        }
    }

    pub fn running(&mut self) -> bool {
        self.child.as_mut().is_some_and(|c| matches!(c.try_wait(), Ok(None)))
    }

    pub fn pid(&self) -> Option<u32> {
        self.child.as_ref().map(Child::id)
    }

    /// Make sure a brain answers at `brain_url`. Starts one with
    /// `provider_spec` (and `decider`) when the URL is local and nothing
    /// listens; restarts our own child when a spec or a key changed. `keys` (the Keychain
    /// read) is called only for a brain this object starts or already owns.
    /// Blocks up to `start_timeout`: call it off the UI thread.
    pub fn ensure(
        &mut self,
        brain_url: &str,
        provider_spec: &str,
        decider: Option<&str>,
        keys: impl Fn() -> HashMap<String, String>,
    ) -> Outcome {
        let Some((host, port)) = brain_launch::local_endpoint(brain_url) else {
            return Outcome::AlreadyRunning; // remote brain: not ours to start
        };
        let mut current = None;
        if self.running() {
            let k = keys();
            if self.spec.as_deref() != Some(provider_spec)
                || self.decider.as_deref() != decider
                || self.keys_print != Some(brain_launch::fingerprint(&k))
            {
                self.stop();
            }
            current = Some(k);
        }
        if listening(&host, port) {
            return if self.running() { Outcome::Started } else { Outcome::AlreadyRunning };
        }
        let k = current.unwrap_or_else(keys);
        self.start(&host, port, provider_spec, decider, &k)
    }

    pub fn start(
        &mut self,
        host: &str,
        port: u16,
        provider_spec: &str,
        decider: Option<&str>,
        keys: &HashMap<String, String>,
    ) -> Outcome {
        let install = self.install.clone().or_else(read_install);
        let cmd = match brain_launch::command(install.as_ref(), &self.bundle_path, host, port, provider_spec, decider, &|p| {
            Path::new(p).exists()
        }) {
            Ok(c) => c,
            Err(_) => return Outcome::Failed(brain_launch::NOT_INSTALLED_MESSAGE.into()),
        };
        if let Some(dir) = self.log_path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        // Owner-only log (0600): it never holds keys, but it holds what the brain said.
        let log = {
            use std::os::unix::fs::OpenOptionsExt;
            OpenOptions::new().create(true).write(true).truncate(true).mode(0o600).open(&self.log_path)
        };
        let (out, err) = match log.and_then(|f| Ok((f.try_clone()?, f))) {
            Ok((a, b)) => (Stdio::from(a), Stdio::from(b)),
            Err(_) => (Stdio::null(), Stdio::null()),
        };
        let token = match rustfall_client_core::transport::new_token() {
            Ok(t) => t,
            Err(e) => return Outcome::Failed(format!("Could not start the brain: {e}")),
        };
        let env = brain_launch::child_environment(&self.base_environment, keys, &token);
        let spawned = Command::new(&cmd.executable)
            .args(&cmd.arguments)
            .env_clear()
            .envs(&env)
            .stdin(Stdio::piped())
            .stdout(out)
            .stderr(err)
            .spawn();
        let mut child = match spawned {
            Ok(c) => c,
            Err(e) => {
                return Outcome::Failed(format!("Could not start the brain ({}): {e}", cmd.executable));
            }
        };
        self.stdin = child.stdin.take();
        self.child = Some(child);
        rustfall_client_core::transport::set_brain_token(port, &token);
        self.port = Some(port);
        self.spec = Some(provider_spec.into());
        self.decider = decider.map(Into::into);
        self.keys_print = Some(brain_launch::fingerprint(keys));
        let deadline = Instant::now() + self.start_timeout;
        while Instant::now() < deadline {
            // A dead child with something else on the port is a failure, never ours.
            if !self.running() {
                break;
            }
            if listening(host, port) {
                return Outcome::Started;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        let secrets: Vec<&str> = keys.values().map(String::as_str).collect();
        let tail = brain_launch::redact(&self.log_tail(4000), &secrets);
        self.stop();
        Outcome::Failed(brain_launch::explain(&tail, port))
    }

    /// The last `bytes` of the log.
    pub fn log_tail(&self, bytes: u64) -> String {
        let Ok(mut f) = File::open(&self.log_path) else {
            return String::new();
        };
        let len = f.metadata().map(|m| m.len()).unwrap_or(0);
        let _ = f.seek(SeekFrom::Start(len.saturating_sub(bytes)));
        let mut buf = Vec::new();
        let _ = f.read_to_end(&mut buf);
        String::from_utf8_lossy(&buf).into_owned()
    }

    /// Stop the brain we started (no-op for a brain someone else runs).
    pub fn stop(&mut self) {
        if let Some(mut c) = self.child.take() {
            if matches!(c.try_wait(), Ok(None)) {
                // SAFETY: signalling our own child.
                unsafe { libc::kill(c.id() as i32, libc::SIGTERM) };
                let deadline = Instant::now() + Duration::from_secs(3);
                while matches!(c.try_wait(), Ok(None)) && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(50));
                }
                if matches!(c.try_wait(), Ok(None)) {
                    let _ = c.kill();
                }
            }
            let _ = c.wait();
        }
        if let Some(port) = self.port.take() {
            rustfall_client_core::transport::clear_brain_token(port);
        }
        self.stdin = None;
        self.spec = None;
        self.decider = None;
        self.keys_print = None;
    }

    /// Close the child's stdin as an app crash would, and forget the child
    /// (tests: the brain must exit on its own).
    pub fn simulate_app_exit(&mut self) -> Option<Child> {
        if let Some(port) = self.port.take() {
            rustfall_client_core::transport::clear_brain_token(port);
        }
        self.stdin = None;
        self.spec = None;
        self.decider = None;
        self.keys_print = None;
        self.child.take()
    }
}

impl Drop for BrainProcess {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    mod native_brain {
        include!(concat!(env!("CARGO_MANIFEST_DIR"), "/../core/tests/native_brain/mod.rs"));
    }

    fn scratch_log(name: &str) -> PathBuf {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.scratch/macos-tests");
        std::fs::create_dir_all(&dir).unwrap();
        dir.join(format!("brain-{name}-{}.log", std::process::id()))
    }

    fn free_port() -> u16 {
        TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
    }

    fn repo_brain(name: &str) -> BrainProcess {
        let mut b = BrainProcess::new();
        let bin = native_brain::brain_bin().expect("the brain binary").to_string_lossy().into_owned();
        b.install = Some(Install { brain: Some(bin) });
        b.log_path = scratch_log(name);
        b.base_environment.retain(|k, _| !k.ends_with("_API_KEY"));
        b
    }

    #[test]
    fn not_installed_says_what_to_run() {
        let mut b = BrainProcess::new();
        b.install = Some(Install { brain: Some("/nonexistent/rustfall".into()) });
        b.bundle_path = "/nonexistent/build/rustfall.app".into();
        b.log_path = scratch_log("missing");
        assert_eq!(
            b.start("127.0.0.1", free_port(), "fake:demo", None, &HashMap::new()),
            Outcome::Failed(brain_launch::NOT_INSTALLED_MESSAGE.into())
        );
        assert!(!b.running());
    }

    #[test]
    fn brain_that_exits_is_explained() {
        let mut b = BrainProcess::new();
        b.install = Some(Install { brain: Some("/usr/bin/false".into()) });
        b.log_path = scratch_log("exits");
        b.start_timeout = Duration::from_secs(5);
        let Outcome::Failed(why) = b.start("127.0.0.1", free_port(), "fake:demo", None, &HashMap::new()) else {
            panic!("expected a failure")
        };
        assert!(why.contains("brain.log") || why.starts_with("The brain stopped"), "{why}");
        assert!(!b.running());
        let _ = std::fs::remove_file(&b.log_path);
    }

    #[test]
    fn user_run_brain_gets_no_keys() {
        let mut b = BrainProcess::new();
        b.log_path = scratch_log("foreign");
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let asked = std::cell::Cell::new(false);
        let keys = || {
            asked.set(true);
            HashMap::from([("OPENROUTER_API_KEY".to_string(), "sk-or-v1-synthetic".to_string())])
        };
        assert_eq!(b.ensure(&format!("ws://127.0.0.1:{port}/v1/session"), "openrouter:x/y", None, keys), Outcome::AlreadyRunning);
        assert!(!asked.get(), "the Keychain must not even be read for a brain we did not start");
        assert!(!b.running() && b.pid().is_none());
        assert_eq!(b.ensure("wss://brain.example.com/v1/session", "openrouter:x/y", None, keys), Outcome::AlreadyRunning);
        assert!(!asked.get());
    }

    #[test]
    fn listening_sees_a_listener_and_not_a_closed_port() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        assert!(listening("127.0.0.1", port));
        drop(l);
        // Port 1 (tcpmux) is closed on any Mac; a freed port may be reused by a parallel test.
        assert!(!listening("127.0.0.1", 1));
    }

    /// The native brain with the scripted demo model: starts, answers,
    /// keeps keys out of its arguments, and exits when its stdin closes.
    #[test]
    fn starts_the_native_brain_and_it_exits_with_the_app() {
        let mut b = repo_brain("live");
        let port = free_port();
        let key = format!("sk-or-v1-synthetic-{}", std::process::id());
        let keys = HashMap::from([("OPENROUTER_API_KEY".to_string(), key.clone())]);
        assert_eq!(b.start("127.0.0.1", port, "fake:demo", None, &keys), Outcome::Started, "log: {}", b.log_tail(4000));
        assert!(b.running() && b.spec.as_deref() == Some("fake:demo"));
        assert!(listening("127.0.0.1", port));
        assert!(b.log_tail(4000).contains("provider=fake:demo"), "log: {}", b.log_tail(4000));
        assert!(!b.log_tail(100_000).contains(&key));
        // The client transport holds the token of the brain we started.
        use rustfall_client_core::transport::{WsTransport, brain_token, set_brain_token};
        let url = format!("ws://127.0.0.1:{port}/v1/session");
        let token = brain_token(port).expect("the token of our brain");
        assert!(!b.log_tail(100_000).contains(&token), "the token is never logged");
        assert!(WsTransport::connect(&url, Duration::from_secs(5)).is_ok());
        set_brain_token(port, &"0".repeat(64));
        let refused = WsTransport::connect(&url, Duration::from_secs(5)).err().expect("a wrong token is refused");
        assert!(refused.contains("401"), "{refused}");
        set_brain_token(port, &token);
        // Same spec and keys: kept. Changed key: restarted.
        assert_eq!(b.ensure(&format!("ws://127.0.0.1:{port}/v1/session"), "fake:demo", None, || keys.clone()), Outcome::Started);
        let mut child = b.simulate_app_exit().unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while matches!(child.try_wait(), Ok(None)) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        let exited = !matches!(child.try_wait(), Ok(None));
        if !exited {
            let _ = child.kill();
        }
        let _ = child.wait();
        assert!(exited, "the brain must exit when the app's stdin pipe closes");
        let _ = std::fs::remove_file(&b.log_path);
    }
}
