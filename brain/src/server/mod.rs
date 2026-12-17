//! WebSocket sessions and an owner-only local control channel.
//!
//! The brain listens on loopback (`ws://127.0.0.1:8765/v1/session`) unless
//! the user opts into a remote brain. Browsers are refused: any request with
//! an `Origin` header gets 403 at the handshake. Both ends prove they hold a
//! random per-launch token without sending it (see
//! [`rustfall_client_core::handshake`]): a missing or wrong client proof, or
//! a nonce already used, gets 401, and the response carries the brain's own
//! proof so the client knows it reached the brain it started. The token comes from
//! `RUSTFALL_BRAIN_TOKEN` (set by the app that starts the brain) or is
//! generated, and is written 0600 to ~/.rustfall/brain-<port>.token so local
//! clients of an already running brain can read it.
//!
//! POSIX uses a unix socket in ~/.rustfall (0700) for MCP control. Windows
//! has no unix socket here, so there the control channel is a loopback TCP
//! port; its port and a random per-run token go to
//! ~/.rustfall/control-<port>.json, protected by the user profile's ACLs,
//! and every request must carry that token.

pub mod dispatch;
pub mod live;
pub mod session;

use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, WebSocketConfig};

pub use session::{Factories, Outgoing, Session};

use rustfall_client_core::handshake;

use crate::config::Config;
use crate::error::{Error, Result};

pub const PATH: &str = "/v1/session";
const MAX_MESSAGE: usize = 8 << 20;
const MAX_CONTROL_LINE: usize = 256 << 10;
pub(crate) const ACCEPT_BACKOFF: Duration = Duration::from_millis(50);

/// The control endpoint for `port` in `home`/.rustfall, which must stay
/// private: a folder others could only read is tightened to 0700, one others
/// could write to is refused.
pub fn socket_path(home: &Path, port: u16) -> Result<PathBuf> {
    let dir = home.join(".rustfall");
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
        let denied = || Error::new("PermissionError", "~/.rustfall must be private (0700)");
        if !dir.exists() {
            std::fs::DirBuilder::new()
                .mode(0o700)
                .recursive(true)
                .create(&dir)
                .map_err(|e| Error::new("OSError", e.to_string()))?;
        }
        let uid = unsafe { libc::getuid() };
        let mut info = std::fs::symlink_metadata(&dir).map_err(|e| Error::new("OSError", e.to_string()))?;
        if !info.is_dir() {
            return Err(denied());
        }
        if info.uid() == uid && info.mode() & 0o077 != 0 && info.mode() & 0o022 == 0 {
            // Made earlier under the default umask: others could read it but never
            // write to it, so nothing can have been planted and tightening is safe.
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
                .map_err(|e| Error::new("OSError", e.to_string()))?;
            info = std::fs::symlink_metadata(&dir).map_err(|e| Error::new("OSError", e.to_string()))?;
        }
        if info.uid() != uid || info.mode() & 0o077 != 0 {
            return Err(denied());
        }
        Ok(dir.join(format!("control-{port}.sock")))
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(&dir).map_err(|e| Error::new("OSError", e.to_string()))?;
        Ok(dir.join(format!("control-{port}.json")))
    }
}

/// True for 127.0.0.0/8, ::1 and "localhost".
pub fn is_loopback(host: &str) -> bool {
    host == "localhost" || host.trim_matches(['[', ']']).parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// All app sessions of one brain.
pub struct Hub {
    pub cfg: Config,
    pub factories: Factories,
    sessions: Mutex<Vec<Arc<Session>>>,
    /// The key of the handshake proofs; never sent.
    token: String,
    /// Handshake nonces already accepted in this launch (bounded, oldest first).
    nonces: Mutex<(HashSet<String>, VecDeque<String>)>,
}

/// Most nonces remembered for replay checks.
const MAX_NONCES: usize = 4096;

/// The env var that hands the brain its WebSocket token.
pub const TOKEN_ENV: &str = "RUSTFALL_BRAIN_TOKEN";
/// Shortest token accepted from the environment (32 random bytes in hex = 64).
pub const MIN_TOKEN_LEN: usize = 32;

/// 32 random bytes as lowercase hex.
pub fn new_token() -> Result<String> {
    let mut raw = [0u8; 32];
    getrandom::fill(&mut raw).map_err(|e| Error::new("OSError", e.to_string()))?;
    Ok(raw.iter().map(|b| format!("{b:02x}")).collect())
}

/// The token from `RUSTFALL_BRAIN_TOKEN`, else a fresh one. A token that is
/// set but too short or not plain ASCII is refused, never weakened.
pub fn token_from_env(value: Option<String>) -> Result<String> {
    match value {
        None => new_token(),
        Some(t) if t.len() >= MIN_TOKEN_LEN && t.bytes().all(|b| b.is_ascii_graphic()) => Ok(t),
        Some(_) => {
            Err(Error::new("ValueError", format!("{TOKEN_ENV} must be at least {MIN_TOKEN_LEN} printable ASCII characters")))
        }
    }
}

/// ~/.rustfall/brain-<port>.token: where local clients find the token of the
/// brain on `port`.
pub fn token_path(home: &Path, port: u16) -> Result<PathBuf> {
    let control = socket_path(home, port)?; // creates and checks the private folder
    Ok(control.with_file_name(format!("brain-{port}.token")))
}

/// Write `token` owner-only (0600) next to the control endpoint; the file is
/// removed when the returned guard drops.
pub fn write_token_file(home: &Path, port: u16, token: &str) -> Result<impl Drop + use<>> {
    let path = token_path(home, port)?;
    let tmp = path.with_extension(format!("token.{}.tmp", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let written = opts.open(&tmp).and_then(|mut f| {
        use std::io::Write as _;
        f.write_all(token.as_bytes())
    });
    if let Err(e) = written.and_then(|()| std::fs::rename(&tmp, &path)) {
        let _ = std::fs::remove_file(&tmp);
        return Err(Error::new("OSError", e.to_string()));
    }
    Ok(RemoveOnDrop(path))
}

fn close_frame(code: u16, reason: &str) -> Message {
    Message::Close(Some(CloseFrame { code: CloseCode::from(code), reason: reason.into() }))
}

impl Hub {
    pub fn new(cfg: Config) -> Arc<Self> {
        Self::with_factories(cfg, Factories::default())
    }

    /// A hub with a fresh random token (see [`Hub::token`]).
    pub fn with_factories(cfg: Config, factories: Factories) -> Arc<Self> {
        let token = new_token().expect("the OS random source");
        Self::with_token(cfg, factories, token)
    }

    pub fn with_token(cfg: Config, factories: Factories, token: String) -> Arc<Self> {
        // App start: what was running when the last brain quit is paused.
        session::recover_tasks(&cfg);
        Arc::new(Hub { cfg, factories, sessions: Mutex::new(Vec::new()), token, nonces: Mutex::default() })
    }

    /// The key both ends prove they hold at the WebSocket handshake.
    pub fn token(&self) -> &str {
        &self.token
    }

    /// Record `nonce`; false when it was already used in this launch.
    fn fresh_nonce(&self, nonce: &str) -> bool {
        let mut guard = self.nonces.lock().unwrap();
        let (seen, order) = &mut *guard;
        if !seen.insert(nonce.to_string()) {
            return false;
        }
        order.push_back(nonce.to_string());
        if order.len() > MAX_NONCES {
            if let Some(old) = order.pop_front() {
                seen.remove(&old);
            }
        }
        true
    }

    pub fn sessions(&self) -> Vec<Arc<Session>> {
        self.sessions.lock().unwrap().clone()
    }

    /// Serve one connection: WebSocket handshake, `session.create`, then
    /// events until the client goes away.
    pub async fn websocket<S>(self: Arc<Self>, stream: S)
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let path = Arc::new(Mutex::new(String::new()));
        let seen = path.clone();
        let token = self.token.clone();
        let hub = self.clone();
        let check = move |req: &Request, mut resp: Response| -> std::result::Result<Response, ErrorResponse> {
            use tokio_tungstenite::tungstenite::http::StatusCode;
            *seen.lock().unwrap() = req.uri().path().to_string();
            let refuse = |status: StatusCode, why: &str| {
                let mut refused = ErrorResponse::new(Some(why.into()));
                *refused.status_mut() = status;
                Err(refused)
            };
            if req.headers().contains_key("origin") {
                // A browser page: never let a website drive this computer.
                return refuse(StatusCode::FORBIDDEN, "browser origins are not allowed");
            }
            let nonce = req.headers().get(handshake::NONCE_HEADER).and_then(|v| v.to_str().ok()).unwrap_or("");
            let auth = req.headers().get("authorization").map(|v| v.as_bytes());
            if !handshake::client_proof_matches(auth, nonce, &token) {
                // Any local process (or the network with --remote-brain) could
                // otherwise drive this computer and spend the keys.
                return refuse(StatusCode::UNAUTHORIZED, "missing or wrong brain token proof");
            }
            if !hub.fresh_nonce(nonce) {
                return refuse(StatusCode::UNAUTHORIZED, "handshake nonce already used");
            }
            let proof = handshake::server_proof(&token, nonce).parse().expect("hex is a header value");
            resp.headers_mut().insert(handshake::SERVER_PROOF_HEADER, proof);
            Ok(resp)
        };
        let config = WebSocketConfig::default().max_message_size(Some(MAX_MESSAGE)).max_frame_size(Some(MAX_MESSAGE));
        let Ok(ws) = tokio_tungstenite::accept_hdr_async_with_config(stream, check, Some(config)).await else { return };
        let (mut sink, mut source) = ws.split();
        let (tx, mut rx) = mpsc::unbounded_channel::<Outgoing>();
        let writer = tokio::spawn(async move {
            while let Some(out) = rx.recv().await {
                let (msg, last) = match out {
                    Outgoing::Text(t) => (Message::text(t), false),
                    Outgoing::Binary(b) => (Message::binary(b), false),
                    Outgoing::Close(code, reason) => (close_frame(code, &reason), true),
                };
                if sink.send(msg).await.is_err() || last {
                    break;
                }
            }
            let _ = sink.flush().await;
        });
        let refuse = |reason: &str| {
            let _ = tx.send(Outgoing::Close(1008, reason.into()));
        };
        if *path.lock().unwrap() != PATH {
            refuse("expected /v1/session");
            let _ = writer.await;
            return;
        }
        let s = Session::with_factories(self.cfg.clone(), Some(tx.clone()), self.factories.clone());
        let created = match tokio::time::timeout(Duration::from_secs(10), source.next()).await {
            Ok(Some(Ok(Message::Text(t)))) => match serde_json::from_str::<Value>(t.as_str()) {
                Ok(first) if first.get("type").and_then(Value::as_str) == Some("session.create") => match first.get("data") {
                    Some(Value::Object(d)) => s.create(d).is_ok(),
                    _ => false,
                },
                _ => false,
            },
            Ok(None) | Ok(Some(Err(_))) => {
                // Gone before session.create: nothing to say, nothing to keep.
                writer.abort();
                return;
            }
            _ => false,
        };
        if !created {
            refuse("invalid session.create or missing consent");
            drop(tx);
            let _ = writer.await;
            return;
        }
        self.sessions.lock().unwrap().push(s.clone());
        while let Some(Ok(msg)) = source.next().await {
            let result = match msg {
                Message::Text(t) => s.receive_text(t.as_str()).await,
                Message::Binary(b) => s.media_async(&b).await,
                Message::Close(_) => break,
                _ => Ok(()),
            };
            if let Err(e) = result {
                if e.kind == "DryRunOnly" {
                    s.emit("error", json!({"code": "dry_run_only", "message": e.message}));
                } else {
                    s.emit("error", json!({"code": "bad_event", "message": "Invalid event or busy session"}));
                }
            }
        }
        self.sessions.lock().unwrap().retain(|x| !Arc::ptr_eq(x, &s));
        s.close().await;
        drop(s);
        drop(tx);
        writer.abort();
    }

    /// One control request: a JSON line `{op, ...args}` in, a JSON line out
    /// (`{value}`, `{error}` or `{offline: true}` when no app is connected).
    /// `token`: required on the Windows loopback port (anyone local can connect).
    pub async fn control<S>(self: Arc<Self>, stream: S, token: Option<String>)
    where
        S: AsyncRead + AsyncWrite + Unpin + Send,
    {
        let (read, mut write) = tokio::io::split(stream);
        let mut line = Vec::new();
        let mut reader = BufReader::new(read.take(MAX_CONTROL_LINE as u64));
        let read = tokio::time::timeout(Duration::from_secs(5), reader.read_until(b'\n', &mut line)).await;
        let result = match read {
            Ok(Ok(_)) => self.control_request(&line, token.as_deref()).await,
            _ => json!({"error": "control request failed"}),
        };
        let mut out = result.to_string().into_bytes();
        out.push(b'\n');
        let _ = write.write_all(&out).await;
        let _ = write.shutdown().await;
    }

    async fn control_request(&self, line: &[u8], token: Option<&str>) -> Value {
        let mut req: Map<String, Value> = match serde_json::from_slice(line) {
            Ok(Value::Object(m)) => m,
            Ok(_) => return json!({"error": "control request failed"}),
            Err(e) => return json!({"error": e.to_string()}),
        };
        if let Some(token) = token {
            let presented = req.remove("token");
            let ok = presented.as_ref().and_then(Value::as_str).is_some_and(|p| constant_time(p.as_bytes(), token.as_bytes()));
            if !ok {
                return json!({"error": "unauthorized"});
            }
        }
        let sessions = self.sessions();
        if sessions.is_empty() {
            return json!({"offline": true});
        }
        if sessions.len() > 1 {
            return json!({"error": "connect only one app for MCP control"});
        }
        let Some(Value::String(op)) = req.remove("op") else { return json!({"error": "control request failed"}) };
        match sessions[0].call(&op, &req).await {
            Ok(v) => json!({"value": v}),
            Err(e) => json!({"error": public_error(&e)}),
        }
    }
}

/// What a control or MCP caller sees: the message of a value error, a fixed
/// line for anything else.
pub fn public_error(e: &Error) -> String {
    if e.kind == "ValueError" || e.kind == "DryRunOnly" { e.message.clone() } else { "control request failed".into() }
}

pub fn constant_time(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Accept WebSocket connections on `listener` until `stop` resolves.
pub async fn accept_websockets(hub: Arc<Hub>, listener: tokio::net::TcpListener) {
    loop {
        let Ok((stream, _)) = listener.accept().await else {
            tokio::time::sleep(ACCEPT_BACKOFF).await; // e.g. out of file descriptors
            continue;
        };
        let _ = stream.set_nodelay(true);
        tokio::spawn(hub.clone().websocket(stream));
    }
}

#[cfg(unix)]
async fn serve_control(hub: Arc<Hub>, path: PathBuf) -> Result<()> {
    use std::os::unix::fs::FileTypeExt;
    if std::fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_socket()) {
        let _ = std::fs::remove_file(&path); // left by a brain that did not exit cleanly
    }
    let listener = tokio::net::UnixListener::bind(&path).map_err(|e| Error::new("OSError", e.to_string()))?;
    let _cleanup = RemoveOnDrop(path);
    loop {
        match listener.accept().await {
            Ok((stream, _)) => drop(tokio::spawn(hub.clone().control(stream, None))),
            Err(_) => tokio::time::sleep(ACCEPT_BACKOFF).await,
        }
    }
}

#[cfg(not(unix))]
async fn serve_control(hub: Arc<Hub>, path: PathBuf) -> Result<()> {
    let token = new_token()?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.map_err(|e| Error::new("OSError", e.to_string()))?;
    let port = listener.local_addr().map_err(|e| Error::new("OSError", e.to_string()))?.port();
    let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    std::fs::write(&tmp, json!({"port": port, "token": token}).to_string()).map_err(|e| Error::new("OSError", e.to_string()))?;
    if let Err(e) = std::fs::rename(&tmp, &path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(Error::new("OSError", e.to_string()));
    }
    let _cleanup = RemoveOnDrop(path);
    loop {
        match listener.accept().await {
            Ok((stream, _)) => drop(tokio::spawn(hub.clone().control(stream, Some(token.clone())))),
            Err(_) => tokio::time::sleep(ACCEPT_BACKOFF).await,
        }
    }
}

struct RemoveOnDrop(PathBuf);

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Listen for app sessions and MCP control until Ctrl-C. `home` holds the
/// control endpoint and the token file. `token`: the WebSocket bearer token
/// (None: generate one).
pub async fn serve(listener: tokio::net::TcpListener, port: u16, cfg: Config, home: &Path, token: Option<String>) -> Result<()> {
    let token = match token {
        Some(t) => t,
        None => new_token()?,
    };
    let path = socket_path(home, port)?;
    let _token_file = write_token_file(home, port, &token)?;
    let hub = Hub::with_token(cfg, Factories::default(), token);
    tokio::select! {
        _ = accept_websockets(hub.clone(), listener) => Ok(()),
        r = serve_control(hub, path) => r,
        _ = tokio::signal::ctrl_c() => Ok(()),
    }
}
