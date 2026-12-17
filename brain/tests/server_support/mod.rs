//! Shared helpers for the server tests: an in-memory WebSocket client (no
//! TCP), test frames, and a JSON Schema check of every frame the brain sends
//! against protocol/rustfall-protocol.v1.json.
#![allow(dead_code)]

pub mod schema;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Map, Value, json};
use tokio::io::DuplexStream;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;

use rustfall_brain::capture::gate::encode_jpeg;
use rustfall_brain::config::Config;
use rustfall_brain::decide::base::Decider;
use rustfall_brain::env::MapEnv;
use rustfall_brain::error::Result;
use rustfall_brain::providers::base::Provider;
use rustfall_brain::providers::fake::FakeProvider;
use rustfall_brain::server::session::header;
use rustfall_brain::server::{Factories, Hub, Session};

pub const W: u32 = 128;
pub const H: u32 = 96;

/// A config with no keys and no home: nothing reaches the network or ~/.rustfall.
pub fn config(provider: &str, decider: &str, stt: &str) -> Config {
    let mut cfg = Config::with_env(MapEnv::new(&[]).arc());
    cfg.provider = provider.into();
    cfg.decider = decider.into();
    cfg.stt = stt.into();
    // No data dir: tasks and memory stay in memory, nothing is written anywhere.
    cfg.data_dir = String::new();
    cfg
}

pub fn jpeg(color: [u8; 3], w: u32, h: u32) -> Vec<u8> {
    let img = image::RgbImage::from_pixel(w, h, image::Rgb(color));
    encode_jpeg(&img, 75).unwrap()
}

pub const WHITE: [u8; 3] = [255, 255, 255];
pub const RED: [u8; 3] = [255, 0, 0];

/// A 128x96 frame message with the media header.
pub fn frame(seq: u32, color: [u8; 3]) -> Vec<u8> {
    let mut m = header(1, 0.5, seq).to_vec();
    m.extend(jpeg(color, W, H));
    m
}

/// Factories whose provider is always `p` (the decider and STT as configured).
pub fn with_provider(p: Arc<dyn Provider>) -> Factories {
    Factories {
        provider: Arc::new(move |_: &str, _: &Config| -> Result<Arc<dyn Provider>> { Ok(p.clone()) }),
        ..Factories::default()
    }
}

/// Factories that record each provider spec built and return `p`.
pub fn recording_provider(p: Arc<dyn Provider>, built: Arc<Mutex<Vec<String>>>) -> Factories {
    Factories {
        provider: Arc::new(move |spec: &str, _: &Config| -> Result<Arc<dyn Provider>> {
            built.lock().unwrap().push(spec.to_string());
            Ok(p.clone())
        }),
        ..Factories::default()
    }
}

pub fn with_decider(mut f: Factories, d: Arc<dyn Decider>) -> Factories {
    f.decider = Arc::new(move |_: &str, _: &Config| -> Result<Arc<dyn Decider>> { Ok(d.clone()) });
    f
}

pub fn fake(scripts: &[&str]) -> Arc<FakeProvider> {
    Arc::new(FakeProvider::new("scripted", Some(scripts.iter().map(|s| s.to_string()).collect())))
}

pub type Ws = WebSocketStream<DuplexStream>;

/// One client connected to a hub through an in-memory pipe.
pub struct Client {
    pub ws: Ws,
    pub hub: Arc<Hub>,
    /// Every brain frame seen so far (all validated against the spec).
    pub seen: Vec<Value>,
}

/// Connect with a proof of the hub's token unless `request` already says otherwise.
pub async fn connect(
    hub: &Arc<Hub>,
    mut request: tokio_tungstenite::tungstenite::handshake::client::Request,
) -> Result<Ws, String> {
    if !request.headers().contains_key("authorization") {
        prove(&mut request, hub.token(), &rustfall_client_core::handshake::new_nonce().unwrap());
    }
    connect_raw(hub, request).await
}

/// Add the client nonce and proof of `token` to `request`.
pub fn prove(request: &mut tokio_tungstenite::tungstenite::handshake::client::Request, token: &str, nonce: &str) {
    use rustfall_client_core::handshake::{NONCE_HEADER, authorization};
    request.headers_mut().insert("authorization", authorization(token, nonce).parse().unwrap());
    request.headers_mut().insert(NONCE_HEADER, nonce.parse().unwrap());
}

/// Connect with exactly the headers of `request` (no token added).
pub async fn connect_raw(
    hub: &Arc<Hub>,
    request: tokio_tungstenite::tungstenite::handshake::client::Request,
) -> Result<Ws, String> {
    let (a, b) = tokio::io::duplex(1 << 22);
    tokio::spawn(hub.clone().websocket(b));
    tokio_tungstenite::client_async(request, a).await.map(|(ws, _)| ws).map_err(|e| e.to_string())
}

pub fn request(path: &str) -> tokio_tungstenite::tungstenite::handshake::client::Request {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    format!("ws://localhost{path}").into_client_request().unwrap()
}

impl Client {
    pub async fn send(&mut self, kind: &str, data: Value) {
        self.ws.send(Message::text(json!({"type": kind, "data": data}).to_string())).await.unwrap();
    }

    pub async fn send_raw(&mut self, text: &str) {
        self.ws.send(Message::text(text.to_string())).await.unwrap();
    }

    pub async fn send_bytes(&mut self, b: Vec<u8>) {
        self.ws.send(Message::binary(b)).await.unwrap();
    }

    /// The next brain frame (validated), or panic after 6 s.
    pub async fn next(&mut self) -> Value {
        let msg = tokio::time::timeout(Duration::from_secs(6), self.ws.next()).await.expect("timed out waiting for the brain");
        let msg = msg.expect("socket closed").expect("socket error");
        let Message::Text(t) = msg else { panic!("unexpected frame {msg:?}") };
        let event: Value = serde_json::from_str(t.as_str()).unwrap();
        schema::assert_valid(&event);
        assert!(event["session"].as_str().is_some_and(|s| !s.is_empty()) && event["id"].is_string());
        assert!(event["ts"].as_f64().is_some_and(|t| t >= 0.0));
        self.seen.push(event.clone());
        event
    }

    /// Data of the next `kind` event whose data contains `fields`. Fails on
    /// any `computer.commands` that is not the one waited for.
    pub async fn until(&mut self, kind: &str, fields: Value) -> Value {
        loop {
            let event = self.next().await;
            let data = event["data"].clone();
            let matches = fields.as_object().is_none_or(|f| f.iter().all(|(k, v)| data.get(k) == Some(v)));
            if event["type"] == kind && matches {
                return data;
            }
            assert_ne!(event["type"], "computer.commands", "unexpected {event}");
        }
    }

    pub async fn command(&mut self) -> Value {
        self.until("computer.commands", json!({})).await["cmds"][0].clone()
    }

    pub async fn ack(&mut self, c: &Value, ok: bool, error: Option<&str>) {
        let mut r = json!({"cmd_id": c["cmd_id"], "at": 1, "ok": ok});
        if let Some(e) = error {
            r["error"] = json!(e);
        }
        self.send("computer.command.results", json!({"results": [r]})).await;
    }

    pub fn session(&self) -> Arc<Session> {
        self.hub.sessions().into_iter().next().expect("a session")
    }
}

/// Connect, create a session, send frame 17 (display 7) and wait for it.
pub async fn client(cfg: Config, factories: Factories, create: Value) -> (Client, Arc<Session>) {
    let hub = Hub::with_factories(cfg, factories);
    let ws = connect(&hub, request("/v1/session")).await.unwrap();
    let mut c = Client { ws, hub, seen: vec![] };
    c.send("session.create", create).await;
    c.until("session.created", json!({"brain": "rustfall/0.2"})).await;
    c.until("computer.label.updated", json!({"label": "Listening"})).await;
    c.send_bytes(frame(17, WHITE)).await;
    c.send("media.frame.meta", json!({"seq": 17, "display": 7})).await;
    let s = loop {
        if let Some(s) = c.hub.sessions().into_iter().next() {
            break s;
        }
        tokio::task::yield_now().await;
    };
    assert!(s.ring.wait_for(|f| f.seq == 17, 3.0).await.is_some());
    // media.frame.meta is handled after the frame: wait until it landed.
    assert!(s.ring.wait_for(|f| f.meta.get("display") == Some(&json!(7)), 3.0).await.is_some());
    (c, s)
}

pub fn create(mode: &str, extra: Value) -> Value {
    let mut d = json!({"mode": mode, "modes": ["dry-run", "background", "drive"]});
    if let (Some(d), Some(e)) = (d.as_object_mut(), extra.as_object()) {
        d.extend(e.clone());
    }
    d
}

pub fn args(v: Value) -> Map<String, Value> {
    v.as_object().cloned().unwrap_or_default()
}

/// Run `f` on a current-thread runtime (the brain's own).
pub fn run<F: std::future::Future>(f: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(f)
}

/// A unique empty directory under the system temp dir.
pub fn temp_dir(name: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("ff-{name}-{}-{}", std::process::id(), rustfall_brain::telemetry::random_hex(8)));
    std::fs::create_dir_all(&d).unwrap();
    d
}
