//! WebSocket seam for the realtime adapters (Gemini Live, OpenAI Realtime,
//! Live mode backends).
//!
//! `WsConnector` opens a socket and hands back separate send and receive
//! halves, so a session can send (frames, barge-in) while a receive is
//! pending. The real connector is tokio-tungstenite over rustls; tests
//! install `MockWs`, which replays scripted server messages and records
//! every message the client sent.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use futures_util::future::BoxFuture;
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::{HeaderName, HeaderValue};
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::{self, Message};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

use crate::error::{Error, Result};
use crate::redact::redact;

/// One receive result.
#[derive(Debug, Clone, PartialEq)]
pub enum WsRecv {
    /// A text frame, or a binary frame decoded as UTF-8.
    Text(String),
    /// The peer closed the socket (close code when it sent one).
    Closed(Option<u16>),
}

pub trait WsSender: Send {
    fn send(&mut self, text: String) -> BoxFuture<'_, Result<()>>;
    fn close(&mut self) -> BoxFuture<'_, ()>;
}

pub trait WsReceiver: Send {
    fn recv(&mut self) -> BoxFuture<'_, Result<WsRecv>>;
}

pub struct WsPair {
    pub tx: Box<dyn WsSender>,
    pub rx: Box<dyn WsReceiver>,
}

pub trait WsConnector: Send + Sync {
    /// Open `url` with extra request headers. `max_size` caps one message.
    fn connect(
        &self,
        url: &str,
        headers: &[(String, String)],
        max_size: Option<usize>,
    ) -> BoxFuture<'static, Result<WsPair>>;
}

/// The real connector: tokio-tungstenite, rustls with the system roots.
pub struct TungsteniteConnector;

type Socket = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

struct TxHalf(SplitSink<Socket, Message>);
struct RxHalf(SplitStream<Socket>);

fn ws_error(e: tungstenite::Error) -> Error {
    Error::provider(format!("WebSocket error: {}", redact(&e.to_string())))
}

impl WsSender for TxHalf {
    fn send(&mut self, text: String) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move { self.0.send(Message::text(text)).await.map_err(ws_error) })
    }
    fn close(&mut self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let _ = self.0.close().await;
        })
    }
}

impl WsReceiver for RxHalf {
    fn recv(&mut self) -> BoxFuture<'_, Result<WsRecv>> {
        Box::pin(async move {
            loop {
                match self.0.next().await {
                    None => return Ok(WsRecv::Closed(None)),
                    Some(Ok(Message::Text(t))) => return Ok(WsRecv::Text(t.to_string())),
                    Some(Ok(Message::Binary(b))) => {
                        let s = String::from_utf8(b.to_vec()).map_err(|_| {
                            Error::provider("WebSocket sent a binary frame that is not UTF-8")
                        })?;
                        return Ok(WsRecv::Text(s));
                    }
                    Some(Ok(Message::Close(frame))) => {
                        return Ok(WsRecv::Closed(frame.map(|f| u16::from(f.code))));
                    }
                    Some(Ok(_)) => continue, // ping / pong / raw frames
                    Some(Err(
                        tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed,
                    )) => {
                        return Ok(WsRecv::Closed(None));
                    }
                    Some(Err(e)) => return Err(ws_error(e)),
                }
            }
        })
    }
}

impl WsConnector for TungsteniteConnector {
    fn connect(
        &self,
        url: &str,
        headers: &[(String, String)],
        max_size: Option<usize>,
    ) -> BoxFuture<'static, Result<WsPair>> {
        let url = url.to_string();
        let headers = headers.to_vec();
        Box::pin(async move {
            let mut req = url.as_str().into_client_request().map_err(ws_error)?;
            for (k, v) in &headers {
                let name = HeaderName::from_bytes(k.as_bytes())
                    .map_err(|_| Error::provider(format!("bad header name {k}")))?;
                let value = HeaderValue::from_str(v)
                    .map_err(|_| Error::provider(format!("bad value for header {k}")))?;
                req.headers_mut().insert(name, value);
            }
            let cfg = WebSocketConfig::default().max_message_size(max_size);
            let (socket, _) = tokio_tungstenite::connect_async_with_config(req, Some(cfg), true)
                .await
                .map_err(ws_error)?;
            let (tx, rx) = socket.split();
            Ok(WsPair {
                tx: Box::new(TxHalf(tx)),
                rx: Box::new(RxHalf(rx)),
            })
        })
    }
}

/// The process-wide connector.
pub fn default_connector() -> Arc<dyn WsConnector> {
    Arc::new(TungsteniteConnector)
}

/// `https://` -> `wss://`, `http://` -> `ws://` (first occurrence only).
pub fn ws_scheme(url: &str) -> String {
    if let Some(rest) = url.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = url.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        url.to_string()
    }
}

// ------------------------------------------------------------------ test mock

/// One scripted server event for `MockWs`.
#[derive(Debug, Clone)]
pub enum MockRecv {
    Text(String),
    /// UTF-8 JSON in a binary frame.
    Binary(Vec<u8>),
    Closed(u16),
    /// Never answers (the receive stays pending until dropped).
    Hang,
}

impl MockRecv {
    pub fn json(v: &serde_json::Value) -> Self {
        MockRecv::Text(v.to_string())
    }
}

/// One connection the mock accepted.
#[derive(Debug, Clone, Default)]
pub struct MockConn {
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub sent: Vec<String>,
    pub closed: bool,
}

/// A scripted WebSocket server: each `connect` takes the next script. When a
/// script runs out the socket reports a normal close (1000).
pub struct MockWs {
    scripts: Mutex<VecDeque<Vec<MockRecv>>>,
    pub conns: Arc<Mutex<Vec<MockConn>>>,
}

impl MockWs {
    pub fn new(scripts: Vec<Vec<MockRecv>>) -> Arc<Self> {
        Arc::new(MockWs {
            scripts: Mutex::new(scripts.into()),
            conns: Arc::new(Mutex::new(Vec::new())),
        })
    }
    pub fn conns(&self) -> Vec<MockConn> {
        self.conns.lock().unwrap().clone()
    }
    /// Sent messages of connection `i`, parsed as JSON.
    pub fn sent_json(&self, i: usize) -> Vec<serde_json::Value> {
        self.conns()[i]
            .sent
            .iter()
            .map(|s| serde_json::from_str(s).unwrap_or(serde_json::Value::Null))
            .collect()
    }
    /// Sent messages of every connection, in order.
    pub fn all_sent_json(&self) -> Vec<serde_json::Value> {
        (0..self.conns().len())
            .flat_map(|i| self.sent_json(i))
            .collect()
    }
}

struct MockTx {
    conns: Arc<Mutex<Vec<MockConn>>>,
    idx: usize,
}

struct MockRx {
    script: VecDeque<MockRecv>,
}

impl WsSender for MockTx {
    fn send(&mut self, text: String) -> BoxFuture<'_, Result<()>> {
        let mut conns = self.conns.lock().unwrap();
        let c = &mut conns[self.idx];
        let r = if c.closed {
            Err(Error::provider("WebSocket is closed"))
        } else {
            c.sent.push(text);
            Ok(())
        };
        Box::pin(async move { r })
    }
    fn close(&mut self) -> BoxFuture<'_, ()> {
        self.conns.lock().unwrap()[self.idx].closed = true;
        Box::pin(async {})
    }
}

impl WsReceiver for MockRx {
    fn recv(&mut self) -> BoxFuture<'_, Result<WsRecv>> {
        let next = self.script.pop_front();
        Box::pin(async move {
            match next {
                None => Ok(WsRecv::Closed(Some(1000))),
                Some(MockRecv::Text(t)) => Ok(WsRecv::Text(t)),
                Some(MockRecv::Binary(b)) => {
                    Ok(WsRecv::Text(String::from_utf8_lossy(&b).into_owned()))
                }
                Some(MockRecv::Closed(c)) => Ok(WsRecv::Closed(Some(c))),
                Some(MockRecv::Hang) => std::future::pending().await,
            }
        })
    }
}

impl WsConnector for MockWs {
    fn connect(
        &self,
        url: &str,
        headers: &[(String, String)],
        _max_size: Option<usize>,
    ) -> BoxFuture<'static, Result<WsPair>> {
        let script = self.scripts.lock().unwrap().pop_front();
        let mut conns = self.conns.lock().unwrap();
        conns.push(MockConn {
            url: url.into(),
            headers: headers.to_vec(),
            ..Default::default()
        });
        let idx = conns.len() - 1;
        let tx = MockTx {
            conns: self.conns.clone(),
            idx,
        };
        let result = match script {
            Some(s) => Ok(WsPair {
                tx: Box::new(tx),
                rx: Box::new(MockRx { script: s.into() }),
            }),
            None => Err(Error::provider(
                "connection refused (no scripted connection left)",
            )),
        };
        Box::pin(async move { result })
    }
}
