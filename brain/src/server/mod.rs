//! WebSocket sessions and an owner-only local control channel.
//!
//! The brain listens on loopback (`ws://127.0.0.1:8765/v1/session`) unless
//! the user opts into a remote brain. Browsers are refused: any request with
//! an `Origin` header gets 403 at the handshake.
//!
//! POSIX uses a unix socket in ~/.freefall (0700) for MCP control. Windows
//! has no unix socket here, so there the control channel is a loopback TCP
//! port; its port and a random per-run token go to
//! ~/.freefall/control-<port>.json, protected by the user profile's ACLs,
//! and every request must carry that token.

pub mod dispatch;
pub mod live;
pub mod session;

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

use crate::config::Config;
use crate::error::{Error, Result};

pub const PATH: &str = "/v1/session";
const MAX_MESSAGE: usize = 8 << 20;
const MAX_CONTROL_LINE: usize = 256 << 10;
pub(crate) const ACCEPT_BACKOFF: Duration = Duration::from_millis(50);

/// The control endpoint for `port` in `home`/.freefall, which must stay
/// private: a folder others could only read is tightened to 0700, one others
/// could write to is refused.
pub fn socket_path(home: &Path, port: u16) -> Result<PathBuf> {
    let dir = home.join(".freefall");
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
        let denied = || Error::new("PermissionError", "~/.freefall must be private (0700)");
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
}

fn close_frame(code: u16, reason: &str) -> Message {
    Message::Close(Some(CloseFrame { code: CloseCode::from(code), reason: reason.into() }))
}

impl Hub {
    pub fn new(cfg: Config) -> Arc<Self> {
        Self::with_factories(cfg, Factories::default())
    }

    pub fn with_factories(cfg: Config, factories: Factories) -> Arc<Self> {
        Arc::new(Hub { cfg, factories, sessions: Mutex::new(Vec::new()) })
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
        let check = move |req: &Request, resp: Response| -> std::result::Result<Response, ErrorResponse> {
            *seen.lock().unwrap() = req.uri().path().to_string();
            if req.headers().contains_key("origin") {
                // A browser page: never let a website drive this computer.
                let mut refused = ErrorResponse::new(Some("browser origins are not allowed".into()));
                *refused.status_mut() = tokio_tungstenite::tungstenite::http::StatusCode::FORBIDDEN;
                return Err(refused);
            }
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
                Ok(first) if first.get("type").and_then(Value::as_str) == Some("session.create") => {
                    match first.get("data") {
                        Some(Value::Object(d)) => s.create(d).is_ok(),
                        _ => false,
                    }
                }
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
                Message::Binary(b) => s.media(&b),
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
            let ok = presented
                .as_ref()
                .and_then(Value::as_str)
                .is_some_and(|p| constant_time(p.as_bytes(), token.as_bytes()));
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
    let mut raw = [0u8; 32];
    getrandom::fill(&mut raw).map_err(|e| Error::new("OSError", e.to_string()))?;
    let token: String = raw.iter().map(|b| format!("{b:02x}")).collect();
    let listener =
        tokio::net::TcpListener::bind("127.0.0.1:0").await.map_err(|e| Error::new("OSError", e.to_string()))?;
    let port = listener.local_addr().map_err(|e| Error::new("OSError", e.to_string()))?.port();
    let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    std::fs::write(&tmp, json!({"port": port, "token": token}).to_string())
        .map_err(|e| Error::new("OSError", e.to_string()))?;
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
/// control endpoint.
pub async fn serve(listener: tokio::net::TcpListener, port: u16, cfg: Config, home: &Path) -> Result<()> {
    let hub = Hub::new(cfg);
    let path = socket_path(home, port)?;
    tokio::select! {
        _ = accept_websockets(hub.clone(), listener) => Ok(()),
        r = serve_control(hub, path) => r,
        _ = tokio::signal::ctrl_c() => Ok(()),
    }
}
