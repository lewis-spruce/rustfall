//! DexterPointer: a fast pointer lane backed by a dexter-server.
//!
//! The planner hands over one short instruction (`Click the "Apply" button`).
//! This client streams the target app's frames and a virtual cursor to a
//! dexter-server (local MLX on a Mac, or a GPU box) at the server's control
//! rate, asks for a step every few frames, and turns each step into rustfall
//! command lines that the caller dispatches through the safety gate and the
//! client.
//!
//! Privacy: frames come only from the session ring, which the client fills
//! with target-app frames masked to that app's windows. The session never
//! builds a pointer outside Private mode (whole-screen capture). An optional
//! guard box refuses any frame lit outside it before it leaves the brain.
//!
//! The cursor Dexter sees is virtual: the last point this lane commanded. In
//! background mode the real pointer never moves, so a small arrow is drawn at
//! the virtual point on each frame sent, like the cursor Dexter was trained
//! to see.

use std::collections::{HashMap, VecDeque};
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::future::BoxFuture;
use futures_util::{SinkExt, StreamExt};
use image::{Rgb, RgbImage};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;

use super::gestures::{Lane, classify, presses_twice, to_px};
use super::wire::{self, Actions, Rect, Row, ServerConfig, ServerMsg};
use super::{PointDispatch, PointResult, Pointer};
use crate::capture::gate::{decode_jpeg, encode_jpeg};
use crate::capture::ring::FrameSource;
use crate::config::split_url;
use crate::error::{Error, Result};
use crate::types::Frame;

/// what Dexter's own client sends
pub const JPEG_QUALITY: u8 = 50;
pub const LIT: u8 = 24;
/// first MLX forward pass compiles kernels
pub const WARMUP_TIMEOUT_S: f64 = 240.0;
pub const STEP_TIMEOUT_S: f64 = 10.0;
pub const OPEN_TIMEOUT_S: f64 = 10.0;
pub const CURSOR: [(i64, i64); 7] = [(0, 0), (0, 17), (4, 13), (7, 20), (10, 19), (7, 12), (12, 12)];
pub const PRESSES: [&str; 4] = ["click", "double", "drag", "scroll"];

/// Bad pointer config or a dexter-server this client cannot use.
pub fn pointer_error(msg: impl Into<String>) -> Error {
    Error::new("PointerError", msg)
}

fn wire_error(e: wire::WireError) -> Error {
    Error::new("WireError", e.0)
}

/// Refuses a frame (privacy guard) before it leaves the brain.
pub type Guard = Arc<dyn Fn(&[u8]) -> Result<()> + Send + Sync>;

// ------------------------------------------------------------------ socket
/// Sending half of a dexter-server connection.
pub trait WsSink: Send {
    fn send(&mut self, data: Vec<u8>) -> BoxFuture<'_, Result<()>>;
    fn close(&mut self) -> BoxFuture<'_, ()>;
}

/// Receiving half: the next binary message, None for a text message, an
/// error once the connection is gone.
pub trait WsStream: Send {
    fn recv(&mut self) -> BoxFuture<'_, Result<Option<Vec<u8>>>>;
}

pub struct WsConn {
    pub tx: Box<dyn WsSink>,
    pub rx: Box<dyn WsStream>,
}

/// Opens a connection to a URL (tests swap in a local server).
pub type Connect = Arc<dyn Fn(&str) -> BoxFuture<'static, Result<WsConn>> + Send + Sync>;

type Tws = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

fn ws_error(e: tungstenite::Error) -> Error {
    use tungstenite::Error as E;
    match e {
        E::ConnectionClosed | E::AlreadyClosed => Error::new("ConnectionClosed", "the connection is closed"),
        E::Io(io) => io_error(&io),
        E::Capacity(c) => Error::new("PayloadTooBig", c.to_string()),
        E::Protocol(p) => Error::new("ProtocolError", p.to_string()),
        E::Http(r) => Error::new("InvalidStatus", format!("server rejected WebSocket connection: HTTP {}", r.status().as_u16())),
        E::Tls(t) => Error::new("SSLError", t.to_string()),
        other => Error::new("WebSocketException", other.to_string()),
    }
}

fn io_error(e: &std::io::Error) -> Error {
    use std::io::ErrorKind as K;
    let kind = match e.kind() {
        K::ConnectionRefused => "ConnectionRefusedError",
        K::ConnectionReset => "ConnectionResetError",
        K::TimedOut => "TimeoutError",
        _ => "OSError",
    };
    Error::new(kind, crate::env::strerror(e))
}

struct TwsSink(futures_util::stream::SplitSink<Tws, tungstenite::Message>);
struct TwsStream(futures_util::stream::SplitStream<Tws>);

impl WsSink for TwsSink {
    fn send(&mut self, data: Vec<u8>) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move { self.0.send(tungstenite::Message::Binary(data.into())).await.map_err(ws_error) })
    }
    fn close(&mut self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let _ = tokio::time::timeout(Duration::from_secs(2), self.0.close()).await;
        })
    }
}

impl WsStream for TwsStream {
    fn recv(&mut self) -> BoxFuture<'_, Result<Option<Vec<u8>>>> {
        Box::pin(async move {
            loop {
                match self.0.next().await {
                    None => return Err(Error::new("ConnectionClosed", "the connection is closed")),
                    Some(Err(e)) => return Err(ws_error(e)),
                    Some(Ok(tungstenite::Message::Binary(b))) => return Ok(Some(b.to_vec())),
                    Some(Ok(tungstenite::Message::Text(_))) => return Ok(None),
                    Some(Ok(tungstenite::Message::Close(_))) => {
                        return Err(Error::new("ConnectionClosed", "the server closed the connection"));
                    }
                    Some(Ok(_)) => continue, // ping, pong
                }
            }
        })
    }
}

/// Open a WebSocket (no compression, 1 MiB messages, no proxy, 10 s).
pub fn connect_ws(url: &str, key: Option<String>) -> BoxFuture<'static, Result<WsConn>> {
    let url = url.to_string();
    Box::pin(async move {
        let mut req = url.as_str().into_client_request().map_err(ws_error)?;
        if let Some(k) = key {
            let v =
                format!("Bearer {k}").parse().map_err(|_| pointer_error("RUSTFALL_DEXTER_KEY is not a valid header value"))?;
            req.headers_mut().insert("authorization", v);
        }
        let config = WebSocketConfig::default().max_message_size(Some(1 << 20));
        let connector = crate::tls::ws_connector()?;
        let fut = tokio_tungstenite::connect_async_tls_with_config(req, Some(config), true, Some(connector));
        let (ws, _) = tokio::time::timeout(Duration::from_secs_f64(OPEN_TIMEOUT_S), fut)
            .await
            .map_err(|_| Error::timeout())?
            .map_err(ws_error)?;
        let (tx, rx) = ws.split();
        Ok(WsConn { tx: Box::new(TwsSink(tx)), rx: Box::new(TwsStream(rx)) })
    })
}

// ------------------------------------------------------------------ urls
/// Validate a dexter-server URL. Errors never echo the URL: it may hold a secret.
pub fn check_url(url: &str) -> Result<String> {
    let parts = split_url(url);
    if parts.netloc.contains('[') && !parts.netloc.contains(']') {
        return Err(pointer_error("dexter url is not a valid URL"));
    }
    // First, so no later error can print a URL that carries a key.
    if parts.has_userinfo || parts.netloc.contains('@') || url.split("/ws").next().unwrap_or("").contains('@') {
        return Err(pointer_error("dexter url must not carry a user or password; set RUSTFALL_DEXTER_KEY instead"));
    }
    if !matches!(parts.scheme.as_str(), "ws" | "wss") || parts.host.is_none() {
        let scheme = if parts.scheme.is_empty() { "none".to_string() } else { parts.scheme.clone() };
        return Err(pointer_error(format!(
            "dexter url must be ws:// or wss://host:port/ws (got scheme {})",
            crate::pyfmt::py_repr(&scheme)
        )));
    }
    // urlsplit: path up to '?' or '#', then query, then fragment.
    let rest = url.split_once("://").map(|(_, r)| r).unwrap_or("");
    let after = rest.get(parts.netloc.len()..).unwrap_or("");
    let (before_frag, fragment) = after.split_once('#').unwrap_or((after, ""));
    let (path, query) = before_frag.split_once('?').unwrap_or((before_frag, ""));
    if path != "/ws" || !query.is_empty() || !fragment.is_empty() {
        return Err(pointer_error("dexter-server speaks on the /ws path only"));
    }
    Ok(url.to_string())
}

pub fn is_loopback(host: Option<&str>) -> bool {
    let Some(host) = host.filter(|h| !h.is_empty()) else {
        return false;
    };
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    // any other name may resolve off this Mac
    host.parse::<IpAddr>().map(|ip| ip.is_loopback()).unwrap_or(false)
}

/// ws:// to a host other than this Mac: frames would cross the network unencrypted.
pub fn cleartext_remote(url: &str) -> bool {
    let parts = split_url(url);
    parts.scheme == "ws" && !is_loopback(parts.host.as_deref())
}

// ------------------------------------------------------------------ frames
/// PIL `convert("L")` luma.
fn luma(p: &Rgb<u8>) -> u8 {
    ((p[0] as u32 * 19595 + p[1] as u32 * 38470 + p[2] as u32 * 7471 + 0x8000) >> 16) as u8
}

/// (x0, y0, x1, y1) around pixels brighter than `LIT`, x1/y1 exclusive.
pub fn lit_bbox(img: &RgbImage) -> Option<(i64, i64, i64, i64)> {
    let (mut x0, mut y0, mut x1, mut y1) = (u32::MAX, u32::MAX, 0, 0);
    for (x, y, p) in img.enumerate_pixels() {
        if luma(p) > LIT {
            x0 = x0.min(x);
            y0 = y0.min(y);
            x1 = x1.max(x + 1);
            y1 = y1.max(y + 1);
        }
    }
    (x0 != u32::MAX).then_some((x0 as i64, y0 as i64, x1 as i64, y1 as i64))
}

/// Even-odd point-in-polygon test at a pixel centre.
fn inside(pts: &[(i64, i64)], x: f64, y: f64) -> bool {
    let mut c = false;
    let mut j = pts.len() - 1;
    for i in 0..pts.len() {
        let (xi, yi) = (pts[i].0 as f64, pts[i].1 as f64);
        let (xj, yj) = (pts[j].0 as f64, pts[j].1 as f64);
        if (yi > y) != (yj > y) && x < (xj - xi) * (y - yi) / (yj - yi) + xi {
            c = !c;
        }
        j = i;
    }
    c
}

fn put(img: &mut RgbImage, x: i64, y: i64, c: Rgb<u8>) {
    if x >= 0 && y >= 0 && (x as u32) < img.width() && (y as u32) < img.height() {
        img.put_pixel(x as u32, y as u32, c);
    }
}

/// A white arrow with a black outline, like ImageDraw.polygon(fill, outline).
fn draw_cursor(img: &mut RgbImage, cx: i64, cy: i64) {
    let pts: Vec<(i64, i64)> = CURSOR.iter().map(|(dx, dy)| (cx + dx, cy + dy)).collect();
    let (minx, maxx) = (pts.iter().map(|p| p.0).min().unwrap_or(0), pts.iter().map(|p| p.0).max().unwrap_or(0));
    let (miny, maxy) = (pts.iter().map(|p| p.1).min().unwrap_or(0), pts.iter().map(|p| p.1).max().unwrap_or(0));
    for y in miny..=maxy {
        for x in minx..=maxx {
            if inside(&pts, x as f64 + 0.5, y as f64 + 0.5) {
                put(img, x, y, Rgb([255, 255, 255]));
            }
        }
    }
    for i in 0..pts.len() {
        let ((mut x0, mut y0), (x1, y1)) = (pts[i], pts[(i + 1) % pts.len()]);
        let (dx, dy) = ((x1 - x0).abs(), -(y1 - y0).abs());
        let (sx, sy) = (if x0 < x1 { 1 } else { -1 }, if y0 < y1 { 1 } else { -1 });
        let mut err = dx + dy;
        loop {
            put(img, x0, y0, Rgb([0, 0, 0]));
            if x0 == x1 && y0 == y1 {
                break;
            }
            let e2 = 2 * err;
            if e2 >= dy {
                err += dy;
                x0 += sx;
            }
            if e2 <= dx {
                err += dx;
                y0 += sy;
            }
        }
    }
}

fn session_id() -> String {
    format!("ff_{}", crate::telemetry::random_hex(20))
}

/// (frame seq, cursor px): what an encoded obs frame shows.
type FrameKey = (u64, (i64, i64));

/// Request pacing, ported from Dexter's step player.
#[derive(Debug, Default)]
struct Steps {
    stride: i64,
    last_request: Option<i64>,
    awaiting: bool,
    request_after: i64,
    steps_end: i64,
    /// (frame_id, row) to report as state
    rows: VecDeque<(i64, Row)>,
}

impl Steps {
    fn due(&self, frame: i64) -> bool {
        match self.last_request {
            None => true,
            Some(last) => !self.awaiting && frame >= self.request_after && frame - last >= self.stride,
        }
    }
    fn requested(&mut self, frame: i64) {
        self.last_request = Some(frame);
        self.awaiting = true;
    }
    fn take(&mut self, actions: &Actions, frame: i64) {
        let n = actions.rows.len() as i64;
        let start = frame.max(self.steps_end);
        let end = start + n;
        self.steps_end = end;
        self.awaiting = false;
        let offset = actions.first_frame_id - actions.read_frame_id;
        self.request_after = if presses_twice(&actions.rows, 0.5) { end } else { start + 1.max(n - offset) };
        self.rows.extend(actions.rows.iter().enumerate().map(|(i, r)| (start + i as i64, *r)));
    }
}

/// State the tick loop, the receiver and the sender share (locked briefly,
/// never across an await).
struct Shared {
    lane: Lane,
    steps: Steps,
    result: PointResult,
    requested_at: HashMap<i64, Instant>,
    ending: Vec<&'static str>,
    /// click-like presses, scrolls
    used: [i64; 2],
    dropped: bool,
    failed: Vec<String>,
}

fn ms_since(t: Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1000.0
}

fn first_verb(line: &str) -> &str {
    line.split_whitespace().next().unwrap_or("")
}

/// Errors as a PointResult detail, the way the Python lane words them.
fn error_detail(e: &Error) -> String {
    match e.kind {
        "PointerError" | "WireError" => e.message.chars().take(300).collect(),
        "TimeoutError" | "OSError" | "ConnectionRefusedError" | "ConnectionResetError" => {
            format!("dexter-server connection: {}", e.kind)
        }
        kind => format!("dexter-server: {kind}: {}", e.message.chars().take(200).collect::<String>()),
    }
}

pub struct DexterPointer {
    pub url: String,
    pub key: Option<String>,
    pub max_seconds: f64,
    /// clicks, double clicks, right clicks, drags per instruction
    pub max_presses: i64,
    pub max_scrolls: i64,
    pub guard: Option<Guard>,
    pub draw_cursor: bool,
    pub package_version: String,
    pub connect: Option<Connect>,
}

impl DexterPointer {
    pub fn new(url: &str) -> Result<Self> {
        Ok(DexterPointer {
            url: check_url(url)?,
            key: None,
            max_seconds: 20.0,
            max_presses: 2,
            max_scrolls: 10,
            guard: None,
            draw_cursor: true,
            package_version: "rustfall".into(),
            connect: None,
        })
    }

    // ------------------------------------------------------------ frames
    /// Decode one ring frame after the guard passed it.
    fn source(&self, frame: &Frame) -> Result<RgbImage> {
        if let Some(g) = &self.guard {
            g(frame.jpeg.as_slice())?;
        }
        decode_jpeg(frame.jpeg.as_slice())
    }

    fn encode(&self, img: &RgbImage, capture: Rect, cursor: Option<(i64, i64)>) -> Result<Vec<u8>> {
        let mut crop =
            image::imageops::crop_imm(img, capture.x as u32, capture.y as u32, capture.w as u32, capture.h as u32).to_image();
        if let (true, Some((x, y))) = (self.draw_cursor, cursor) {
            draw_cursor(&mut crop, x - capture.x, y - capture.y);
        }
        encode_jpeg(&crop, JPEG_QUALITY)
    }

    // ------------------------------------------------------------ socket
    async fn open(&self) -> Result<WsConn> {
        match &self.connect {
            Some(c) => c(&self.url).await,
            None => connect_ws(&self.url, self.key.clone()).await,
        }
    }

    async fn expect(rx: &mut dyn WsStream, kinds: &[&str], timeout: f64) -> Result<ServerMsg> {
        let deadline = Instant::now() + Duration::from_secs_f64(timeout);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                let mut k = kinds.to_vec();
                k.sort();
                return Err(pointer_error(format!("no {} from dexter-server in {timeout:.0} s", k.join("/"))));
            }
            let data = tokio::time::timeout(left, rx.recv()).await.map_err(|_| Error::timeout())??;
            let msg = decode(data)?;
            if kinds.contains(&msg.kind()) {
                return Ok(msg);
            }
            if !matches!(msg, ServerMsg::ObsAck(..) | ServerMsg::Keepalive | ServerMsg::Actions(_)) {
                return Err(pointer_error(format!("unexpected {} from dexter-server", msg.kind())));
            }
        }
    }

    // ------------------------------------------------------------ run
    /// Run one instruction to done, impossible, timeout or a stop.
    ///
    /// stop_after_press: end with status "pressed" once the first click,
    /// double click, right click, drag or scroll line ran. Dry-run uses it:
    /// nothing changes on screen there, so Dexter would never see "done".
    pub async fn run(
        &self,
        instruction: &str,
        frames: Arc<dyn FrameSource>,
        dispatch: &mut dyn PointDispatch,
        should_stop: &(dyn Fn() -> bool + Send + Sync),
        stop_after_press: bool,
    ) -> PointResult {
        let err = |d: String| PointResult { detail: d, ..PointResult::new("error") };
        if instruction.trim().is_empty() {
            return err("empty instruction".into());
        }
        let t_start = Instant::now();
        let Some(frame) = frames.newest() else {
            return err("no frame".into());
        };
        let img = match self.source(&frame) {
            Ok(i) => i,
            Err(e) => return err(format!("frame guard: {e}")),
        };
        let mut ws = match self.open().await {
            Ok(ws) => ws,
            Err(e) => {
                return err(format!("cannot reach dexter-server at {}: {}", self.url, e.kind));
            }
        };
        let r = self.session(&mut ws, instruction, &frames, &frame, img, dispatch, should_stop, stop_after_press, t_start).await;
        ws.tx.close().await;
        r.unwrap_or_else(|e| err(error_detail(&e)))
    }

    #[allow(clippy::too_many_arguments)]
    async fn session(
        &self,
        ws: &mut WsConn,
        instruction: &str,
        frames: &Arc<dyn FrameSource>,
        frame: &Frame,
        img: RgbImage,
        dispatch: &mut dyn PointDispatch,
        should_stop: &(dyn Fn() -> bool + Send + Sync),
        stop_after_press: bool,
        t_start: Instant,
    ) -> Result<PointResult> {
        ws.tx.send(wire::config(&self.package_version)).await?;
        let ServerMsg::ServerConfig(cfg) = Self::expect(ws.rx.as_mut(), &["server_config"], OPEN_TIMEOUT_S).await? else {
            unreachable!()
        };
        if !cfg.image_on_every_capture || cfg.combine != "play_steps" {
            return Err(pointer_error("this dexter-server does not serve a step model"));
        }
        let (fw, fh) = (frame.width as i64, frame.height as i64);
        let display = Rect::new(0, 0, fw, fh);
        let wanted = lit_bbox(&img).map(|(x0, y0, x1, y1)| Rect::new(x0, y0, x1 - x0, y1 - y0)).unwrap_or(display);
        ws.tx.send(wire::view(display, wanted)).await?;
        let mut msg = Self::expect(ws.rx.as_mut(), &["view_set", "view_refused"], OPEN_TIMEOUT_S).await?;
        if matches!(msg, ServerMsg::ViewRefused(_)) && wanted != display {
            ws.tx.send(wire::view(display, display)).await?;
            msg = Self::expect(ws.rx.as_mut(), &["view_set", "view_refused"], OPEN_TIMEOUT_S).await?;
        }
        let capture = match msg {
            ServerMsg::ViewSet(r) => r,
            ServerMsg::ViewRefused(reason) => {
                return Err(pointer_error(format!("dexter-server refused the {fw}x{fh} frame: {reason}")));
            }
            _ => unreachable!(),
        };
        if capture.x < 0 || capture.y < 0 || capture.x + capture.w > fw || capture.y + capture.h > fh {
            return Err(pointer_error(format!("dexter-server set a view {capture} outside the {fw}x{fh} frame")));
        }
        let mut lane = Lane::new(capture);
        lane.cursor = Some((capture.x + capture.w / 2, capture.y + capture.h / 2));
        ws.tx.send(wire::warmup(&self.encode(&img, capture, lane.cursor)?)).await?;
        Self::expect(ws.rx.as_mut(), &["warmup_done"], WARMUP_TIMEOUT_S).await?;
        let sid = session_id();
        ws.tx.send(wire::session("session_begin", &sid).map_err(wire_error)?).await?;
        Self::expect(ws.rx.as_mut(), &["session_ready"], OPEN_TIMEOUT_S).await?;
        let mut result = PointResult { capture: Some(capture), ..PointResult::new("timeout") };
        result.setup_ms = ms_since(t_start);
        let shared = Mutex::new(Shared {
            lane,
            steps: Steps { stride: cfg.request_stride, ..Steps::default() },
            result,
            requested_at: HashMap::new(),
            ending: Vec::new(),
            used: [0, 0],
            dropped: false,
            failed: Vec::new(),
        });
        let played =
            self.play(ws, &sid, &cfg, instruction, frames, frame, img, &shared, dispatch, should_stop, stop_after_press).await;
        let s = shared.into_inner().unwrap();
        let mut result = s.result;
        result.lines = s.lane.sent;
        if let Ok(end) = wire::session("session_end", &sid) {
            if ws.tx.send(end).await.is_ok() {
                let _ = Self::expect(ws.rx.as_mut(), &["session_ended"], 2.0).await;
            }
        }
        played.map(|_| result)
    }

    #[allow(clippy::too_many_arguments)]
    async fn play(
        &self,
        ws: &mut WsConn,
        sid: &str,
        cfg: &ServerConfig,
        instruction: &str,
        frames: &Arc<dyn FrameSource>,
        frame: &Frame,
        mut img: RgbImage,
        shared: &Mutex<Shared>,
        dispatch: &mut dyn PointDispatch,
        should_stop: &(dyn Fn() -> bool + Send + Sync),
        stop_after_press: bool,
    ) -> Result<()> {
        let hz = cfg.control_hz as f64;
        let t0 = Instant::now();
        let frame_now = move || (t0.elapsed().as_secs_f64() * hz) as i64;
        let (capture, start_cursor) = {
            let s = shared.lock().unwrap();
            (s.lane.capture, s.lane.cursor.unwrap_or((0, 0)))
        };
        let mut state: [f64; 5] = [
            (start_cursor.0 - capture.x) as f64 / capture.w as f64,
            (start_cursor.1 - capture.y) as f64 / capture.h as f64,
            0.0,
            0.0,
            0.0,
        ];
        let lock = || shared.lock().unwrap();
        // End with an error and send none of the lines still queued.
        let drop_with = |reason: String| {
            let mut s = lock();
            s.dropped = true;
            s.result.status = "error".into();
            s.result.detail = reason;
        };

        ws.tx.send(wire::instruction(sid, instruction, 0).map_err(wire_error)?).await?;
        let (qtx, mut qrx) = mpsc::unbounded_channel::<String>();
        let (max_presses, max_scrolls) = (self.max_presses, self.max_scrolls);
        let rx = ws.rx.as_mut();
        let sid_owned = sid.to_string();
        let cfg_r = cfg.clone();

        // In order, one at a time: each line waits for the gate and the client.
        let mut send_fut = Box::pin(async move {
            while let Some(line) = qrx.recv().await {
                if lock().dropped {
                    return;
                }
                let ok = dispatch.dispatch(line.clone()).await;
                let mut s = lock();
                if !ok {
                    s.failed.push(line);
                    return;
                }
                if s.result.first_press_ms.is_none() && PRESSES.contains(&first_verb(&line)) {
                    s.result.first_press_ms = Some(ms_since(t0));
                    if stop_after_press {
                        s.ending.push("pressed");
                        return;
                    }
                }
            }
        });

        let mut recv_fut = Some(Box::pin(async move {
            loop {
                let msg = decode(rx.recv().await?)?;
                let a = match msg {
                    ServerMsg::Actions(a) => a,
                    ServerMsg::ObsAck(..) | ServerMsg::Keepalive => continue,
                    other => {
                        return Err(pointer_error(format!("unexpected {} during a session", other.kind())));
                    }
                };
                if a.session_id != sid_owned {
                    return Err(pointer_error("actions for another session"));
                }
                let mut s = lock();
                if let Some(sent) = s.requested_at.remove(&a.read_frame_id) {
                    s.result.step_ms.push(ms_since(sent));
                }
                s.result.inference_ms.push(a.inference_ms);
                s.result.steps += 1;
                s.steps.take(&a, frame_now());
                match a.step_status.as_deref() {
                    Some("complete") => {
                        s.ending.push("done");
                        return Ok(());
                    }
                    Some("impossible") => {
                        s.ending.push("impossible");
                        return Ok(());
                    }
                    _ => {}
                }
                let held = s.lane.held();
                let g = classify(&a.rows, held, cfg_r.button_threshold, cfg_r.scroll_threshold, cfg_r.scroll_gain);
                for line in s.lane.lines(g) {
                    let verb = first_verb(&line);
                    if PRESSES.contains(&verb) {
                        s.used[usize::from(verb == "scroll")] += 1;
                    }
                    if s.used[0] > max_presses || s.used[1] > max_scrolls {
                        // The screen did not show the effect Dexter wanted, so it
                        // presses again. Never repeat a click without limit.
                        s.result.detail = format!("press limit ({max_presses} clicks, {max_scrolls} scrolls) reached");
                        s.ending.push("stopped");
                        return Ok(());
                    }
                    let _ = qtx.send(line);
                }
            }
        }));

        let mut recv_out: Option<Result<()>> = None;
        let mut send_done = false;
        // Await `$e` while the receiver and the sender keep running.
        macro_rules! pump {
            ($e:expr) => {{
                let fut = $e;
                tokio::pin!(fut);
                loop {
                    tokio::select! {
                        biased;
                        r = async { recv_fut.as_mut().unwrap().as_mut().await }, if recv_out.is_none() && recv_fut.is_some() => {
                            recv_out = Some(r);
                        }
                        _ = &mut send_fut, if !send_done => { send_done = true; }
                        v = &mut fut => break v,
                    }
                }
            }};
        }

        let mut seq = frame.seq;
        let mut cached: Option<(FrameKey, Vec<u8>)> = None;
        let mut last_frame_id: i64 = -1;
        let outcome: Result<()> = loop {
            {
                let mut s = lock();
                if let Some(e) = s.ending.first().copied() {
                    s.result.status = e.into();
                    break Ok(());
                }
            }
            if let Some(r) = recv_out.take() {
                if let Err(e) = r {
                    break Err(e); // what broke the stream
                }
                let mut s = lock();
                s.result.status = s.ending.first().copied().unwrap_or("error").into();
                break Ok(());
            }
            {
                let mut s = lock();
                if !s.failed.is_empty() || send_done {
                    s.result.status = "stopped".into();
                    s.result.detail = format!("command not run: {}", s.failed.first().map(String::as_str).unwrap_or("?"));
                    break Ok(());
                }
            }
            pump!(tokio::task::yield_now()); // let the sender and receiver run between ticks
            if should_stop() {
                let mut s = lock();
                s.result.status = "stopped".into();
                s.result.detail = "interrupted".into();
                break Ok(());
            }
            if t0.elapsed().as_secs_f64() > self.max_seconds {
                let mut s = lock();
                s.result.status = "timeout".into();
                s.result.detail = format!("no done after {:.0} s", self.max_seconds);
                break Ok(());
            }
            let fid = frame_now();
            if fid <= last_frame_id {
                let wait = (last_frame_id + 1) as f64 / hz - t0.elapsed().as_secs_f64();
                pump!(tokio::time::sleep(Duration::from_secs_f64(wait.max(0.0))));
                continue;
            }
            last_frame_id = fid;
            if let Some(newest) = frames.newest().filter(|n| n.seq != seq) {
                if (newest.width, newest.height) != (frame.width, frame.height) {
                    // The app crop changed (window resized or moved to another
                    // display): pending points are in the old frame.
                    drop_with("frame size changed".into());
                    break Ok(());
                }
                match self.source(&newest) {
                    Ok(i) => img = i, // guard every new frame
                    Err(e) => {
                        let msg: String = e.to_string().chars().take(200).collect();
                        drop_with(format!("frame guard refused a frame mid-run: {msg}"));
                        break Ok(());
                    }
                }
                seq = newest.seq;
            }
            let request = {
                let mut s = lock();
                while s.steps.rows.front().is_some_and(|(f, _)| *f <= fid) {
                    let (_, row) = s.steps.rows.pop_front().unwrap();
                    state = [
                        row[0],
                        row[1],
                        f64::from(u8::from(row[2] > cfg.button_threshold)),
                        f64::from(u8::from(row[3] > cfg.button_threshold)),
                        if row[4].abs() >= cfg.scroll_threshold { row[4] } else { 0.0 },
                    ];
                }
                let request = s.steps.due(fid);
                if request {
                    s.steps.requested(fid);
                    s.requested_at.insert(fid, Instant::now());
                }
                request
            };
            let key = (seq, to_px(state[0], state[1], capture));
            if cached.as_ref().is_none_or(|(k, _)| *k != key) {
                match self.encode(&img, capture, Some(key.1)) {
                    Ok(j) => cached = Some((key, j)),
                    Err(e) => break Err(e),
                }
            }
            let jpeg = &cached.as_ref().unwrap().1;
            let data = wire::obs(sid, jpeg, &state, fid, fid as f64 / hz, request);
            if let Err(e) = pump!(ws.tx.send(data)) {
                break Err(e);
            }
            state[4] = 0.0; // a scroll is reported once
        };
        // Stop the receiver; that also closes the line queue.
        drop(recv_fut.take());
        // Let lines already decided finish: they are short and gated.
        if !send_done {
            let _ = tokio::time::timeout(Duration::from_secs_f64(STEP_TIMEOUT_S), &mut send_fut).await;
        }
        drop(send_fut);
        let mut s = lock();
        if !s.failed.is_empty() && !matches!(s.result.status.as_str(), "stopped" | "error") {
            s.result.status = "stopped".into();
            s.result.detail = format!("command not run: {}", s.failed[0]);
        }
        outcome
    }
}

fn decode(data: Option<Vec<u8>>) -> Result<ServerMsg> {
    match data {
        None => Err(wire_error(wire::WireError("expected a binary message".into()))),
        Some(d) => wire::decode(&d).map_err(wire_error),
    }
}

impl Pointer for DexterPointer {
    fn name(&self) -> String {
        "dexter".into()
    }
    fn point<'a>(
        &'a self,
        instruction: &'a str,
        frames: Arc<dyn FrameSource>,
        dispatch: &'a mut dyn PointDispatch,
        should_stop: &'a (dyn Fn() -> bool + Send + Sync),
        stop_after_press: bool,
    ) -> BoxFuture<'a, PointResult> {
        Box::pin(self.run(instruction, frames, dispatch, should_stop, stop_after_press))
    }
}

/// One config handshake, no frames. Returns a plain status line.
pub async fn probe(url: &str, key: Option<String>, timeout: f64, connect: Option<Connect>) -> Result<String> {
    let mut pointer = DexterPointer::new(url)?;
    pointer.key = key;
    pointer.connect = connect;
    let t0 = Instant::now();
    let mut ws = match tokio::time::timeout(Duration::from_secs_f64(timeout), pointer.open()).await {
        Ok(Ok(ws)) => ws,
        Ok(Err(e)) => return Err(pointer_error(format!("cannot reach {url} ({})", e.kind))),
        Err(_) => return Err(pointer_error(format!("cannot reach {url} (TimeoutError)"))),
    };
    let r = async {
        ws.tx.send(wire::config(&pointer.package_version)).await?;
        DexterPointer::expect(ws.rx.as_mut(), &["server_config"], timeout).await
    }
    .await;
    ws.tx.close().await;
    let cfg = match r {
        Ok(ServerMsg::ServerConfig(c)) => c,
        Ok(_) => unreachable!(),
        Err(e) if e.kind == "PointerError" => return Err(e),
        Err(e) => {
            let msg: String = e.message.chars().take(120).collect();
            return Err(pointer_error(format!("{url} answered but not as a dexter-server ({}: {msg})", e.kind)));
        }
    };
    Ok(format!("model {}, {} Hz, handshake {:.0} ms", cfg.model.as_deref().unwrap_or("unnamed"), cfg.control_hz, ms_since(t0)))
}
