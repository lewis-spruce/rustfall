//! The WebSocket to the brain, and an in-memory pair for tests.
//!
//! The skeleton speaks plain `ws://` to a brain on this machine only
//! (127.0.0.1, ::1 or localhost). A remote brain over `wss://` is a later,
//! opt-in step.
//!
//! Every handshake proves this client holds the brain token and checks the
//! brain's proof back before anything is sent (see [`crate::handshake`]); the
//! token itself never goes on the wire. The token of the
//! brain on a port is, in order: the one this process gave the brain it
//! started ([`set_brain_token`]), `RUSTFALL_BRAIN_TOKEN`, or
//! `~/.rustfall/brain-<port>.token` (written 0600 by a running brain).

use std::collections::HashMap;
use std::io::ErrorKind;
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use tungstenite::client::IntoClientRequest;
use tungstenite::{Message, WebSocket};

use crate::handshake;
use crate::protocol::SESSION_PATH;

#[derive(Debug, Clone, PartialEq)]
pub enum Incoming {
    Text(String),
    Binary(Vec<u8>),
    Closed,
}

pub trait Transport {
    fn send_text(&mut self, text: String) -> Result<(), String>;
    fn send_binary(&mut self, bytes: Vec<u8>) -> Result<(), String>;
    /// None when nothing arrived within `timeout`.
    fn recv(&mut self, timeout: Duration) -> Result<Option<Incoming>, String>;
}

/// Parse `ws://HOST:PORT/v1/session` and refuse anything that is not loopback.
pub fn loopback_addr(url: &str) -> Result<SocketAddr, String> {
    let rest = url.strip_prefix("ws://").ok_or("only ws:// to a local brain is supported")?;
    let (authority, path) = rest.split_once('/').map(|(a, p)| (a, format!("/{p}"))).unwrap_or((rest, String::new()));
    if path != SESSION_PATH {
        return Err(format!("brain URL must end in {SESSION_PATH}"));
    }
    if authority.contains('@') {
        return Err("no credentials in the brain URL".into());
    }
    let addrs: Vec<SocketAddr> = authority.to_socket_addrs().map_err(|e| format!("bad brain address: {e}"))?.collect();
    let addr = addrs.first().copied().ok_or("bad brain address")?;
    if !addrs.iter().all(|a| a.ip().is_loopback()) {
        return Err("the brain must be on this machine (loopback)".into());
    }
    Ok(addr)
}

/// The env var that hands a brain (and its clients) the WebSocket token.
pub const TOKEN_ENV: &str = "RUSTFALL_BRAIN_TOKEN";

fn tokens() -> &'static Mutex<HashMap<u16, String>> {
    static TOKENS: OnceLock<Mutex<HashMap<u16, String>>> = OnceLock::new();
    TOKENS.get_or_init(Default::default)
}

/// 32 random bytes as lowercase hex: a fresh brain token.
pub fn new_token() -> Result<String, String> {
    let mut raw = [0u8; 32];
    getrandom::fill(&mut raw).map_err(|e| format!("no random source: {e}"))?;
    Ok(raw.iter().map(|b| format!("{b:02x}")).collect())
}

/// Remember the token of the brain this process started on `port`.
pub fn set_brain_token(port: u16, token: &str) {
    tokens().lock().unwrap().insert(port, token.to_string());
}

/// Forget it (the brain stopped).
pub fn clear_brain_token(port: u16) {
    tokens().lock().unwrap().remove(&port);
}

fn home() -> Option<PathBuf> {
    let var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var_os(var).filter(|h| !h.is_empty()).map(PathBuf::from)
}

/// `home`/.rustfall/brain-`port`.token
pub fn token_file(home: &Path, port: u16) -> PathBuf {
    home.join(".rustfall").join(format!("brain-{port}.token"))
}

/// The token for the brain on `port` (see the module docs), or None.
pub fn brain_token(port: u16) -> Option<String> {
    if let Some(t) = tokens().lock().unwrap().get(&port) {
        return Some(t.clone());
    }
    if let Some(t) = std::env::var(TOKEN_ENV).ok().filter(|t| !t.is_empty()) {
        return Some(t);
    }
    let text = std::fs::read_to_string(token_file(&home()?, port)).ok()?;
    Some(text.trim().to_string()).filter(|t| !t.is_empty())
}

pub struct WsTransport {
    ws: WebSocket<TcpStream>,
}

impl WsTransport {
    pub fn connect(url: &str, timeout: Duration) -> Result<Self, String> {
        let addr = loopback_addr(url)?;
        let token = brain_token(addr.port()).ok_or_else(|| {
            format!(
                "no brain token: set {TOKEN_ENV} or start the brain on this machine (it writes ~/.rustfall/brain-{}.token)",
                addr.port()
            )
        })?;
        let mut request = url.into_client_request().map_err(|e| format!("bad brain URL: {e}"))?;
        let nonce = handshake::new_nonce()?;
        let proof = handshake::authorization(&token, &nonce).parse().map_err(|_| "bad handshake proof".to_string())?;
        request.headers_mut().insert("authorization", proof);
        request.headers_mut().insert(handshake::NONCE_HEADER, nonce.parse().map_err(|_| "bad handshake nonce".to_string())?);
        let stream = TcpStream::connect_timeout(&addr, timeout).map_err(|e| format!("cannot reach the brain: {e}"))?;
        stream.set_nodelay(true).ok();
        stream.set_read_timeout(Some(timeout)).map_err(|e| e.to_string())?;
        let (ws, resp) = tungstenite::client::client(request, stream).map_err(|e| match e {
            tungstenite::HandshakeError::Failure(tungstenite::Error::Http(r)) if r.status() == 401 => {
                "the brain refused the token (401): is this the brain you started?".to_string()
            }
            e => format!("handshake failed: {e}"),
        })?;
        // Nothing is sent until the brain has proved it holds the token too.
        let proof = resp.headers().get(handshake::SERVER_PROOF_HEADER).map(|v| v.as_bytes());
        if !handshake::server_proof_matches(proof, &nonce, &token) {
            return Err(format!("the process on port {} is not the brain this client started", addr.port()));
        }
        Ok(WsTransport { ws })
    }
}

impl Transport for WsTransport {
    fn send_text(&mut self, text: String) -> Result<(), String> {
        self.ws.send(Message::text(text)).map_err(|e| e.to_string())
    }
    fn send_binary(&mut self, bytes: Vec<u8>) -> Result<(), String> {
        self.ws.send(Message::binary(bytes)).map_err(|e| e.to_string())
    }
    fn recv(&mut self, timeout: Duration) -> Result<Option<Incoming>, String> {
        self.ws.get_mut().set_read_timeout(Some(timeout.max(Duration::from_millis(1)))).map_err(|e| e.to_string())?;
        loop {
            return match self.ws.read() {
                Ok(Message::Text(t)) => Ok(Some(Incoming::Text(t.as_str().to_string()))),
                Ok(Message::Binary(b)) => Ok(Some(Incoming::Binary(b.to_vec()))),
                Ok(Message::Close(_)) => Ok(Some(Incoming::Closed)),
                Ok(_) => continue, // ping/pong: tungstenite answers on the next write
                Err(tungstenite::Error::Io(e)) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => Ok(None),
                Err(tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed) => Ok(Some(Incoming::Closed)),
                Err(e) => Err(e.to_string()),
            };
        }
    }
}

/// One end of an in-memory connection.
pub struct MemTransport {
    tx: Sender<Incoming>,
    rx: Receiver<Incoming>,
}

/// (client end, brain end).
pub fn mem_pair() -> (MemTransport, MemTransport) {
    let (a_tx, a_rx) = channel();
    let (b_tx, b_rx) = channel();
    (MemTransport { tx: a_tx, rx: b_rx }, MemTransport { tx: b_tx, rx: a_rx })
}

impl Transport for MemTransport {
    fn send_text(&mut self, text: String) -> Result<(), String> {
        self.tx.send(Incoming::Text(text)).map_err(|_| "peer gone".into())
    }
    fn send_binary(&mut self, bytes: Vec<u8>) -> Result<(), String> {
        self.tx.send(Incoming::Binary(bytes)).map_err(|_| "peer gone".into())
    }
    fn recv(&mut self, timeout: Duration) -> Result<Option<Incoming>, String> {
        match self.rx.recv_timeout(timeout) {
            Ok(m) => Ok(Some(m)),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => Ok(Some(Incoming::Closed)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_loopback_brains() {
        assert!(loopback_addr("ws://127.0.0.1:8765/v1/session").is_ok());
        assert!(loopback_addr("ws://[::1]:8765/v1/session").is_ok());
        assert!(loopback_addr("ws://10.0.0.2:8765/v1/session").is_err());
        assert!(loopback_addr("ws://8.8.8.8:80/v1/session").is_err());
        assert!(loopback_addr("wss://127.0.0.1:8765/v1/session").is_err());
        assert!(loopback_addr("ws://127.0.0.1:8765/other").is_err());
        let with_credentials = format!("ws://user{}127.0.0.1:8765/v1/session", '@');
        assert!(loopback_addr(&with_credentials).is_err());
    }

    #[test]
    fn the_handshake_proves_the_token_without_sending_it() {
        use std::net::TcpListener;
        use tungstenite::handshake::server::{ErrorResponse, Request, Response};
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let token = new_token().unwrap();
        assert_eq!(token.len(), 64);
        set_brain_token(port, &token);
        let key = token.clone();
        let server = std::thread::spawn(move || {
            let token = key;
            let (stream, _) = listener.accept().unwrap();
            let mut seen = None;
            let check = |req: &Request, mut resp: Response| -> Result<Response, ErrorResponse> {
                let auth = req.headers().get("authorization").map(|v| v.to_str().unwrap().to_string());
                let nonce = req.headers()[handshake::NONCE_HEADER].to_str().unwrap().to_string();
                let proof = handshake::server_proof(&token, &nonce).parse().unwrap();
                resp.headers_mut().insert(handshake::SERVER_PROOF_HEADER, proof);
                seen = Some((auth, nonce));
                Ok(resp)
            };
            let _ws = tungstenite::accept_hdr(stream, check).unwrap();
            seen
        });
        let url = format!("ws://127.0.0.1:{port}/v1/session");
        let _t = WsTransport::connect(&url, Duration::from_secs(5)).unwrap();
        let (auth, nonce) = server.join().unwrap().unwrap();
        let auth = auth.unwrap();
        assert!(!auth.contains(&token), "the token never goes on the wire");
        assert!(handshake::client_proof_matches(Some(auth.as_bytes()), &nonce, &token));
        clear_brain_token(port);
    }

    #[test]
    fn a_refused_token_says_so() {
        use std::net::TcpListener;
        use tungstenite::handshake::server::{ErrorResponse, Request, Response};
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        set_brain_token(port, "wrong");
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let check = |_: &Request, _: Response| -> Result<Response, ErrorResponse> {
                let mut r = ErrorResponse::new(None);
                *r.status_mut() = tungstenite::http::StatusCode::UNAUTHORIZED;
                Err(r)
            };
            assert!(tungstenite::accept_hdr(stream, check).is_err());
        });
        let err = WsTransport::connect(&format!("ws://127.0.0.1:{port}/v1/session"), Duration::from_secs(5)).err().unwrap();
        assert!(err.contains("401"), "{err}");
        server.join().unwrap();
        clear_brain_token(port);
    }

    /// A listener that accepts any handshake but cannot prove the token: the
    /// client refuses it before sending a single frame.
    #[test]
    fn a_brain_without_a_valid_proof_gets_nothing() {
        use std::io::Read;
        use std::net::TcpListener;
        use tungstenite::handshake::server::{ErrorResponse, Request, Response};
        for proof in [None, Some("00".repeat(32))] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            set_brain_token(port, &new_token().unwrap());
            let server = std::thread::spawn(move || {
                let (stream, _) = listener.accept().unwrap();
                let check = |_: &Request, mut resp: Response| -> Result<Response, ErrorResponse> {
                    if let Some(p) = proof {
                        resp.headers_mut().insert(handshake::SERVER_PROOF_HEADER, p.parse().unwrap());
                    }
                    Ok(resp)
                };
                let ws = tungstenite::accept_hdr(stream, check).unwrap();
                let mut stream = ws.into_inner();
                stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let mut after = Vec::new();
                let _ = stream.read_to_end(&mut after);
                after
            });
            let url = format!("ws://127.0.0.1:{port}/v1/session");
            let err = WsTransport::connect(&url, Duration::from_secs(5)).err().expect("an unproven brain is refused");
            assert!(err.contains(&format!("port {port} is not the brain this client started")), "{err}");
            assert!(server.join().unwrap().is_empty(), "nothing was sent to it");
            clear_brain_token(port);
        }
    }
}
