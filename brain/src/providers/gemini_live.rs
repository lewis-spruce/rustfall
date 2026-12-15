//! Google Gemini Live API provider (bidirectional WebSocket).
//!
//! Streams 16 kHz mono PCM16LE mic audio and JPEG screen frames (capped at
//! 1 fps) over `BidiGenerateContent` and yields text deltas as they arrive
//! (`outputAudioTranscription` for native-audio models, plus non-thought text
//! parts). Supports server VAD and client barge-in, and configures context
//! window compression and session resumption so sessions survive past the
//! 2-minute uncompressed limit and the 10-minute socket lifetime.

use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use base64::Engine as _;
use futures_util::{Stream, StreamExt};
use serde_json::{Map, Value, json};

use super::base::{Provider, StreamRequest, StreamTiming, TextStream, TimingCell, timing_cell};
use super::http::value_str;
use super::openai_realtime::AudioStream;
use super::ws::{WsConnector, WsReceiver, WsRecv, WsSender, default_connector};
use crate::commands::NORM1000;
use crate::config::Config;
use crate::error::{Error, Result};
use crate::types::{Frame, Message, Role, ToolSpec};

pub const DEFAULT_MODEL: &str = "gemini-4-live";
pub const DEFAULT_BASE_URL: &str = "https://generativelanguage.googleapis.com/v1beta";
pub const DEFAULT_AUDIO_SAMPLE_RATE: u32 = 16_000;
pub const MAX_VIDEO_FPS: f64 = 1.0;
/// 2 hours, per the Gemini Live API docs.
pub const RESUMPTION_HANDLE_TTL_S: f64 = 2.0 * 60.0 * 60.0;
pub const DEFAULT_RECV_TIMEOUT_S: f64 = 60.0;

/// Seconds on a monotonic clock (injectable for tests).
pub type Clock = Arc<dyn Fn() -> f64 + Send + Sync>;

static T0: LazyLock<Instant> = LazyLock::new(Instant::now);

pub fn monotonic() -> Clock {
    Arc::new(|| T0.elapsed().as_secs_f64())
}

pub type AudioCallback = Arc<dyn Fn(&[u8]) + Send + Sync>;
pub type TextCallback = Arc<dyn Fn(&str) + Send + Sync>;
pub type InterruptCallback = Arc<dyn Fn() + Send + Sync>;
pub type FrameStream = Pin<Box<dyn Stream<Item = Frame> + Send>>;

/// The BidiGenerateContent WebSocket URL for a Gemini REST base URL.
pub fn build_ws_url(base_url: &str) -> String {
    let base = if base_url.is_empty() {
        DEFAULT_BASE_URL
    } else {
        base_url
    };
    let (scheme, rest) = base.split_once("://").unwrap_or(("", base));
    let (netloc, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, ""),
    };
    let path = path.split(['?', '#']).next().unwrap_or("");
    if (scheme == "ws" || scheme == "wss") && path.contains("BidiGenerateContent") {
        return base.to_string();
    }
    let ws = if scheme == "http" || scheme == "ws" {
        "ws"
    } else {
        "wss"
    };
    let host = if netloc.is_empty() {
        "generativelanguage.googleapis.com"
    } else {
        netloc
    };
    let version = path
        .split('/')
        .find(|s| !s.is_empty())
        .filter(|s| s.starts_with('v'))
        .unwrap_or("v1beta");
    format!(
        "{ws}://{host}/ws/google.ai.generativelanguage.{version}.GenerativeService.BidiGenerateContent"
    )
}

fn decode_ws_message(raw: &str) -> Result<Map<String, Value>> {
    match serde_json::from_str::<Value>(raw)
        .map_err(|e| Error::new("JSONDecodeError", e.to_string()))?
    {
        Value::Object(m) => Ok(m),
        _ => Err(Error::provider(
            "Gemini Live sent a non-object WebSocket payload",
        )),
    }
}

fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64() != Some(0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
    }
}

/// `msg.get(a) or msg.get(b)` for camelCase / snake_case fields.
fn either<'a>(m: &'a Map<String, Value>, a: &str, b: &str) -> Option<&'a Value> {
    m.get(a)
        .filter(|v| truthy(Some(v)))
        .or_else(|| m.get(b).filter(|v| truthy(Some(v))))
}

fn error_status(err: &Value) -> String {
    [err.get("status"), err.get("code")]
        .into_iter()
        .flatten()
        .find(|v| truthy(Some(v)))
        .map(value_str)
        .unwrap_or_else(|| "unknown".into())
}

/// Configuration for a Gemini Live session.
#[derive(Debug, Clone)]
pub struct LiveSessionConfig {
    pub response_modalities: Vec<String>,
    pub output_audio_transcription: bool,
    pub input_audio_transcription: bool,
    pub audio_sample_rate: u32,
    pub max_fps: f64,
    pub enable_context_compression: bool,
    pub compression_trigger_tokens: Option<i64>,
    pub compression_target_tokens: Option<i64>,
    pub enable_session_resumption: bool,
    /// START_OF_ACTIVITY_INTERRUPTS cancels generation when the user speaks.
    pub activity_handling: String,
    pub disable_automatic_vad: bool,
    pub silence_duration_ms: Option<i64>,
    pub prefix_padding_ms: Option<i64>,
    pub turn_coverage: Option<String>,
    pub media_resolution: Option<String>,
    pub thinking_level: Option<String>,
    pub proactive_video: bool,
    pub max_reconnects: u64,
    pub recv_timeout_s: f64,
}

impl Default for LiveSessionConfig {
    fn default() -> Self {
        LiveSessionConfig {
            response_modalities: vec!["AUDIO".into()],
            output_audio_transcription: true,
            input_audio_transcription: false,
            audio_sample_rate: DEFAULT_AUDIO_SAMPLE_RATE,
            max_fps: MAX_VIDEO_FPS,
            enable_context_compression: true,
            compression_trigger_tokens: None,
            compression_target_tokens: None,
            enable_session_resumption: true,
            activity_handling: "START_OF_ACTIVITY_INTERRUPTS".into(),
            disable_automatic_vad: false,
            silence_duration_ms: None,
            prefix_padding_ms: None,
            turn_coverage: None,
            media_resolution: None,
            thinking_level: None,
            proactive_video: false,
            max_reconnects: 3,
            recv_timeout_s: DEFAULT_RECV_TIMEOUT_S,
        }
    }
}

impl LiveSessionConfig {
    pub fn clamped_min_frame_interval(&self) -> f64 {
        1.0 / self.max_fps.clamp(0.05, MAX_VIDEO_FPS)
    }
}

fn some_str(s: &Option<String>) -> Option<&str> {
    s.as_deref().filter(|s| !s.is_empty())
}

/// The initial `BidiGenerateContentSetup` client message.
pub fn build_setup_message(
    model: &str,
    cfg: &LiveSessionConfig,
    system_instruction: &str,
    tools: &[ToolSpec],
    max_tokens: Option<u32>,
    resumption_handle: Option<&str>,
) -> Value {
    let model_resource = if model.starts_with("models/") {
        model.to_string()
    } else {
        format!("models/{model}")
    };
    let mut gen_cfg = json!({"responseModalities": cfg.response_modalities});
    if let Some(n) = max_tokens.filter(|n| *n > 0) {
        gen_cfg["maxOutputTokens"] = json!(n);
    }
    if let Some(r) = some_str(&cfg.media_resolution) {
        gen_cfg["mediaResolution"] = json!(r);
    }
    if let Some(t) = some_str(&cfg.thinking_level) {
        gen_cfg["thinkingConfig"] = json!({"thinkingLevel": t});
    }
    let mut setup = json!({"model": model_resource, "generationConfig": gen_cfg});
    if !system_instruction.is_empty() {
        setup["systemInstruction"] = json!({"parts": [{"text": system_instruction}]});
    }
    if !tools.is_empty() {
        let decls: Vec<Value> = tools
            .iter()
            .map(|t| {
                let mut d = json!({"name": t.name, "description": t.description});
                if truthy(Some(&t.parameters)) {
                    d["parameters"] = t.parameters.clone();
                }
                d
            })
            .collect();
        setup["tools"] = json!([{"functionDeclarations": decls}]);
    }
    if cfg.output_audio_transcription {
        setup["outputAudioTranscription"] = json!({});
    }
    if cfg.input_audio_transcription {
        setup["inputAudioTranscription"] = json!({});
    }
    let mut rt = json!({"activityHandling": cfg.activity_handling});
    let mut aad = Map::new();
    if cfg.disable_automatic_vad {
        aad.insert("disabled".into(), json!(true));
    }
    if let Some(ms) = cfg.silence_duration_ms {
        aad.insert("silenceDurationMs".into(), json!(ms));
    }
    if let Some(ms) = cfg.prefix_padding_ms {
        aad.insert("prefixPaddingMs".into(), json!(ms));
    }
    if !aad.is_empty() {
        rt["automaticActivityDetection"] = Value::Object(aad);
    }
    if let Some(tc) = some_str(&cfg.turn_coverage) {
        rt["turnCoverage"] = json!(tc);
    }
    setup["realtimeInputConfig"] = rt;
    if cfg.enable_context_compression {
        let mut sliding = Map::new();
        if let Some(t) = cfg.compression_target_tokens {
            sliding.insert("targetTokens".into(), json!(t.to_string()));
        }
        let mut comp = json!({"slidingWindow": sliding});
        if let Some(t) = cfg.compression_trigger_tokens {
            comp["triggerTokens"] = json!(t.to_string());
        }
        setup["contextWindowCompression"] = comp;
    }
    if cfg.enable_session_resumption {
        let mut r = Map::new();
        if let Some(h) = resumption_handle.filter(|h| !h.is_empty()) {
            r.insert("handle".into(), json!(h));
        }
        setup["sessionResumption"] = Value::Object(r);
    }
    if cfg.proactive_video {
        setup["proactivity"] = json!({"proactiveAudio": true, "proactiveVideo": true});
    }
    json!({"setup": setup})
}

/// Observable session state: resumption, GoAway and barge-in tracking.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LiveSessionState {
    pub resumption_handle: Option<String>,
    pub resumption_handle_at: Option<f64>,
    pub resumable: bool,
    pub go_away_received: bool,
    pub go_away_time_left: Option<String>,
    pub reconnect_count: u64,
    pub interrupted_count: u64,
    pub frames_sent: u64,
    pub frames_dropped_rate_limit: u64,
    pub audio_bytes_sent: u64,
    pub cancelled_tool_ids: Vec<String>,
}

impl LiveSessionState {
    pub fn valid_handle(&self, now: f64) -> Option<String> {
        let (h, at) = (self.resumption_handle.as_ref()?, self.resumption_handle_at?);
        if h.is_empty() || now - at >= RESUMPTION_HANDLE_TTL_S {
            return None;
        }
        Some(h.clone())
    }
}

pub type SharedState = Arc<Mutex<LiveSessionState>>;

/// Callbacks a session reports to.
#[derive(Clone, Default)]
pub struct LiveCallbacks {
    pub on_audio: Option<AudioCallback>,
    pub on_input_transcription: Option<TextCallback>,
    pub on_interrupt: Option<InterruptCallback>,
}

/// A persistent Gemini Live WebSocket session: 1 fps cap, barge-in cancel,
/// context compression and automatic session resumption. Methods take
/// `&self`, so frames and audio can be sent while a receive is pending.
pub struct GeminiLiveSession {
    pub model: String,
    key: String,
    pub base_url: String,
    pub config: LiveSessionConfig,
    pub system_instruction: String,
    pub tools: Vec<ToolSpec>,
    pub max_tokens: Option<u32>,
    pub state: SharedState,
    pub callbacks: LiveCallbacks,
    pub clock: Clock,
    connector: Arc<dyn WsConnector>,
    tx: tokio::sync::Mutex<Option<Box<dyn WsSender>>>,
    rx: tokio::sync::Mutex<Option<Box<dyn WsReceiver>>>,
    connected: AtomicBool,
    last_frame_at: Mutex<Option<f64>>,
    cancel: tokio::sync::watch::Sender<bool>,
    closed: AtomicBool,
    pub last_send_at: Mutex<Option<f64>>,
}

/// Constructor options for a session.
pub struct SessionOpts {
    pub model: String,
    pub api_key: String,
    pub base_url: String,
    pub config: LiveSessionConfig,
    pub system_instruction: String,
    pub tools: Vec<ToolSpec>,
    pub max_tokens: Option<u32>,
    pub state: Option<SharedState>,
    pub callbacks: LiveCallbacks,
    pub clock: Clock,
    pub connector: Option<Arc<dyn WsConnector>>,
}

impl SessionOpts {
    pub fn new(model: &str, api_key: &str) -> Self {
        SessionOpts {
            model: model.into(),
            api_key: api_key.into(),
            base_url: DEFAULT_BASE_URL.into(),
            config: LiveSessionConfig::default(),
            system_instruction: String::new(),
            tools: vec![],
            max_tokens: None,
            state: None,
            callbacks: LiveCallbacks::default(),
            clock: monotonic(),
            connector: None,
        }
    }
}

enum Got {
    Msg(Result<WsRecv>),
    Cancelled,
    TimedOut,
}

impl GeminiLiveSession {
    pub fn new(o: SessionOpts) -> Arc<Self> {
        let base = if o.base_url.is_empty() {
            DEFAULT_BASE_URL.to_string()
        } else {
            o.base_url
        };
        Arc::new(GeminiLiveSession {
            model: o
                .model
                .strip_prefix("models/")
                .unwrap_or(&o.model)
                .to_string(),
            key: o.api_key,
            base_url: base.trim_end_matches('/').to_string(),
            config: o.config,
            system_instruction: o.system_instruction,
            tools: o.tools,
            max_tokens: o.max_tokens,
            state: o.state.unwrap_or_default(),
            callbacks: o.callbacks,
            clock: o.clock,
            connector: o.connector.unwrap_or_else(default_connector),
            tx: tokio::sync::Mutex::new(None),
            rx: tokio::sync::Mutex::new(None),
            connected: AtomicBool::new(false),
            last_frame_at: Mutex::new(None),
            cancel: tokio::sync::watch::channel(false).0,
            closed: AtomicBool::new(false),
            last_send_at: Mutex::new(None),
        })
    }

    fn now(&self) -> f64 {
        (self.clock)()
    }

    /// Open the WebSocket, send `setup` and wait for `setupComplete`.
    pub async fn connect(&self, timing: Option<&TimingCell>) -> Result<()> {
        self.closed.store(false, Ordering::SeqCst);
        let url = build_ws_url(&self.base_url);
        let pair = self
            .connector
            .connect(&url, &[("x-goog-api-key".into(), self.key.clone())], None)
            .await?;
        *self.tx.lock().await = Some(pair.tx);
        *self.rx.lock().await = Some(pair.rx);
        self.connected.store(true, Ordering::SeqCst);
        if let Some(t) = timing {
            t.lock().unwrap().mark_headers();
        }
        let handle = self.state.lock().unwrap().valid_handle(self.now());
        let setup = build_setup_message(
            &self.model,
            &self.config,
            &self.system_instruction,
            &self.tools,
            self.max_tokens,
            handle.as_deref(),
        );
        self.send_json(&setup).await?;
        self.await_setup_complete().await
    }

    async fn await_setup_complete(&self) -> Result<()> {
        let deadline = self.now() + self.config.recv_timeout_s;
        loop {
            let remaining = (deadline - self.now()).max(0.1);
            let raw = {
                let mut guard = self.rx.lock().await;
                let rx = guard
                    .as_mut()
                    .ok_or_else(|| Error::provider("Gemini Live WebSocket is not connected"))?;
                tokio::time::timeout(Duration::from_secs_f64(remaining), rx.recv())
                    .await
                    .map_err(|_| Error::new("TimeoutError", "Gemini Live setup timed out"))??
            };
            let raw = match raw {
                WsRecv::Text(t) => t,
                WsRecv::Closed(code) => return Err(closed_error(code)),
            };
            let msg = decode_ws_message(&raw)?;
            self.handle_control_fields(&msg);
            if let Some(err) = msg.get("error") {
                return Err(Error::provider(format!(
                    "Gemini Live setup error: {}",
                    error_status(err)
                )));
            }
            if msg.contains_key("setupComplete") || msg.contains_key("setup_complete") {
                return Ok(());
            }
        }
    }

    async fn drop_socket(&self) {
        self.connected.store(false, Ordering::SeqCst);
        if let Some(mut tx) = self.tx.lock().await.take() {
            tx.close().await;
        }
        if let Ok(mut rx) = self.rx.try_lock() {
            *rx = None;
        }
    }

    pub async fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.drop_socket().await;
    }

    /// Reconnect with the latest valid resumption handle (counts against
    /// `max_reconnects`).
    pub async fn reconnect(&self, timing: Option<&TimingCell>) -> Result<bool> {
        if !self.config.enable_session_resumption {
            return Ok(false);
        }
        {
            let st = self.state.lock().unwrap();
            if st.reconnect_count >= self.config.max_reconnects
                || st.valid_handle(self.now()).is_none()
            {
                return Ok(false);
            }
        }
        self.close().await;
        {
            let mut st = self.state.lock().unwrap();
            st.reconnect_count += 1;
            st.go_away_received = false;
        }
        self.connect(timing).await?;
        Ok(true)
    }

    /// A new socket with the resumption handle (no reconnect budget).
    async fn rotate(&self) -> bool {
        self.drop_socket().await;
        {
            let mut st = self.state.lock().unwrap();
            st.reconnect_count += 1;
            st.go_away_received = false;
        }
        self.connect(None).await.is_ok()
    }

    async fn send_json(&self, payload: &Value) -> Result<()> {
        if !self.connected.load(Ordering::SeqCst) && !self.closed.load(Ordering::SeqCst) {
            // A socket rotation (goAway or drop) is in progress: wait for it.
            for _ in 0..50 {
                tokio::time::sleep(Duration::from_millis(100)).await;
                if self.connected.load(Ordering::SeqCst) || self.closed.load(Ordering::SeqCst) {
                    break;
                }
            }
        }
        {
            let mut guard = self.tx.lock().await;
            let tx = guard
                .as_mut()
                .ok_or_else(|| Error::provider("Gemini Live WebSocket is not connected"))?;
            tx.send(payload.to_string()).await?;
        }
        *self.last_send_at.lock().unwrap() = Some(self.now());
        Ok(())
    }

    /// Answer `toolCall.functionCalls` (each: id, name, response).
    pub async fn send_tool_response(&self, responses: Vec<Value>) -> Result<()> {
        self.send_json(&json!({"toolResponse": {"functionResponses": responses}}))
            .await
    }

    /// Next server message for an always-on session (no turn boundaries).
    /// Reconnects with the saved handle when the socket drops, and rotates
    /// after `goAway` so the 10-minute socket cap never ends the session.
    pub async fn recv_message(&self) -> Result<Map<String, Value>> {
        loop {
            let rotate_now = {
                let st = self.state.lock().unwrap();
                st.go_away_received && st.valid_handle(self.now()).is_some()
            };
            if rotate_now {
                self.rotate().await;
            }
            let got = {
                let mut guard = self.rx.lock().await;
                let rx = guard
                    .as_mut()
                    .ok_or_else(|| Error::provider("Gemini Live WebSocket is not connected"))?;
                rx.recv().await?
            };
            match got {
                WsRecv::Text(raw) => {
                    let msg = decode_ws_message(&raw)?;
                    self.handle_control_fields(&msg);
                    return Ok(msg);
                }
                WsRecv::Closed(code) => {
                    let can = !self.closed.load(Ordering::SeqCst)
                        && self
                            .state
                            .lock()
                            .unwrap()
                            .valid_handle(self.now())
                            .is_some();
                    if can && self.rotate().await {
                        continue;
                    }
                    return Err(closed_error(code));
                }
            }
        }
    }

    /// Send one raw 16-bit little-endian mono PCM chunk.
    pub async fn send_audio(&self, pcm: &[u8], sample_rate: Option<u32>) -> Result<()> {
        if pcm.is_empty() {
            return Ok(());
        }
        let rate = sample_rate.unwrap_or(self.config.audio_sample_rate);
        self.state.lock().unwrap().audio_bytes_sent += pcm.len() as u64;
        let data = base64::engine::general_purpose::STANDARD.encode(pcm);
        self.send_json(&json!({"realtimeInput": {"audio": {"mimeType": format!("audio/pcm;rate={rate}"), "data": data}}})).await
    }

    /// Flush cached server audio at the end of an utterance or a mic pause.
    pub async fn send_audio_end(&self) -> Result<()> {
        self.send_json(&json!({"realtimeInput": {"audioStreamEnd": true}}))
            .await
    }

    /// Send a JPEG frame within the 1 fps cap. False when dropped for the
    /// cap; with `wait`, sleeps until the next slot instead.
    pub async fn send_frame(&self, frame: &Frame, wait: bool) -> Result<bool> {
        let min_interval = self.config.clamped_min_frame_interval();
        let mut now = self.now();
        let last = *self.last_frame_at.lock().unwrap();
        if let Some(last) = last {
            let elapsed = now - last;
            if elapsed < min_interval {
                if !wait {
                    self.state.lock().unwrap().frames_dropped_rate_limit += 1;
                    return Ok(false);
                }
                tokio::time::sleep(Duration::from_secs_f64(min_interval - elapsed)).await;
                now = self.now();
            }
        }
        *self.last_frame_at.lock().unwrap() = Some(now);
        self.state.lock().unwrap().frames_sent += 1;
        self.send_json(
            &json!({"realtimeInput": {"video": {"mimeType": frame.mime(), "data": frame.b64()}}}),
        )
        .await?;
        Ok(true)
    }

    pub async fn send_text(&self, text: &str) -> Result<()> {
        if text.is_empty() {
            return Ok(());
        }
        self.send_json(&json!({"realtimeInput": {"text": text}}))
            .await
    }

    /// Structured conversation turns via `clientContent`.
    pub async fn send_client_content(
        &self,
        messages: &[Message],
        turn_complete: bool,
    ) -> Result<()> {
        let turns: Vec<Value> = messages
            .iter()
            .filter(|m| m.role != Role::System)
            .map(|m| json!({"role": if m.role == Role::Assistant { "model" } else { "user" }, "parts": [{"text": m.content}]}))
            .collect();
        if turns.is_empty() && !turn_complete {
            return Ok(());
        }
        self.send_json(&json!({"clientContent": {"turns": turns, "turnComplete": turn_complete}}))
            .await
    }

    /// Barge-in: stop yielding the active turn and interrupt generation.
    pub async fn cancel(&self) {
        self.cancel.send_replace(true);
        if let Some(cb) = &self.callbacks.on_interrupt {
            cb();
        }
        if self.connected.load(Ordering::SeqCst) && !self.closed.load(Ordering::SeqCst) {
            let msg = if self.config.disable_automatic_vad {
                json!({"realtimeInput": {"activityStart": {}}})
            } else {
                // A clientContent message interrupts in-flight generation.
                json!({"clientContent": {"turns": [], "turnComplete": false}})
            };
            let _ = self.send_json(&msg).await;
        }
    }

    pub fn reset_cancel(&self) {
        self.cancel.send_replace(false);
    }

    fn handle_control_fields(&self, msg: &Map<String, Value>) {
        let now = self.now();
        let mut st = self.state.lock().unwrap();
        if let Some(Value::Object(update)) =
            either(msg, "sessionResumptionUpdate", "session_resumption_update")
        {
            st.resumable = truthy(update.get("resumable"));
            if let Some(h) = either(update, "newHandle", "new_handle").and_then(Value::as_str) {
                st.resumption_handle = Some(h.to_string());
                st.resumption_handle_at = Some(now);
            }
        }
        if let Some(Value::Object(go)) = either(msg, "goAway", "go_away") {
            st.go_away_received = true;
            if let Some(tl) = either(go, "timeLeft", "time_left") {
                st.go_away_time_left = Some(value_str(tl));
            }
        }
        if let Some(Value::Object(tc)) =
            either(msg, "toolCallCancellation", "tool_call_cancellation")
        {
            if let Some(Value::Array(ids)) = tc.get("ids") {
                st.cancelled_tool_ids.extend(ids.iter().map(value_str));
            }
        }
    }

    /// Text deltas of the active model turn until it completes or is
    /// cancelled. Reconnects with the saved handle when the server rotates
    /// the socket.
    pub fn receive_turn(self: &Arc<Self>, timing: Option<TimingCell>) -> TextStream {
        let s = self.clone();
        Box::pin(async_stream::try_stream! {
            s.cancel.send_replace(false);
            let mut cancel_rx = s.cancel.subscribe();
            let timeout = Duration::from_secs_f64(s.config.recv_timeout_s);
            loop {
                if *cancel_rx.borrow_and_update() {
                    return;
                }
                let got = {
                    let mut guard = s.rx.lock().await;
                    let rx = guard.as_mut().ok_or_else(|| Error::provider("Gemini Live WebSocket is not connected"))?;
                    tokio::select! {
                        r = rx.recv() => Got::Msg(r),
                        _ = cancel_rx.wait_for(|v| *v) => Got::Cancelled,
                        _ = tokio::time::sleep(timeout) => Got::TimedOut,
                    }
                };
                let raw = match got {
                    Got::Cancelled => return,
                    Got::TimedOut => Err(Error::provider("Gemini Live receive timed out"))?,
                    Got::Msg(r) => r?,
                };
                let raw = match raw {
                    WsRecv::Text(t) => t,
                    WsRecv::Closed(code) => {
                        if s.reconnect(timing.as_ref()).await? {
                            continue;
                        }
                        Err(closed_error(code))?
                    }
                };
                let msg = decode_ws_message(&raw)?;
                s.handle_control_fields(&msg);
                if let Some(err) = msg.get("error") {
                    Err(Error::provider(format!("Gemini Live error: {}", error_status(err))))?;
                }
                if let (Some(Value::Object(usage)), Some(t)) = (either(&msg, "usageMetadata", "usage_metadata"), &timing) {
                    let mut t = t.lock().unwrap();
                    if let Some(n) = usage.get("promptTokenCount").and_then(Value::as_i64) {
                        t.input_tokens = Some(n);
                    }
                    if let Some(n) = usage.get("responseTokenCount").and_then(Value::as_i64) {
                        t.output_tokens = Some(n);
                    }
                }
                let Some(Value::Object(sc)) = either(&msg, "serverContent", "server_content") else {
                    // Reconnect proactively on goAway between turns when we hold a handle.
                    let go = {
                        let st = s.state.lock().unwrap();
                        st.go_away_received && st.resumable && st.valid_handle(s.now()).is_some()
                    };
                    if go {
                        s.reconnect(timing.as_ref()).await?;
                    }
                    continue;
                };
                if let Some(Value::Object(tx)) = either(sc, "inputTranscription", "input_transcription") {
                    if let (Some(text), Some(cb)) = (tx.get("text").and_then(Value::as_str), &s.callbacks.on_input_transcription) {
                        if !text.is_empty() {
                            cb(text);
                        }
                    }
                }
                if truthy(sc.get("interrupted")) {
                    s.state.lock().unwrap().interrupted_count += 1;
                    if let Some(cb) = &s.callbacks.on_interrupt {
                        cb();
                    }
                    return;
                }
                if let Some(Value::Object(turn)) = either(sc, "modelTurn", "model_turn") {
                    for part in turn.get("parts").and_then(Value::as_array).cloned().unwrap_or_default() {
                        let Value::Object(part) = part else { continue };
                        if truthy(part.get("thought")) {
                            continue;
                        }
                        if let (Some(Value::Object(inline)), Some(cb)) = (either(&part, "inlineData", "inline_data"), &s.callbacks.on_audio) {
                            if let Some(b64) = inline.get("data").and_then(Value::as_str).filter(|d| !d.is_empty()) {
                                if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(b64) {
                                    cb(&bytes);
                                }
                            }
                        }
                        if let Some(text) = part.get("text").and_then(Value::as_str).filter(|t| !t.is_empty()) {
                            if let Some(t) = &timing {
                                t.lock().unwrap().mark_token();
                            }
                            yield text.to_string();
                        }
                    }
                }
                if let Some(Value::Object(out)) = either(sc, "outputTranscription", "output_transcription") {
                    if let Some(text) = out.get("text").and_then(Value::as_str).filter(|t| !t.is_empty()) {
                        if let Some(t) = &timing {
                            t.lock().unwrap().mark_token();
                        }
                        yield text.to_string();
                    }
                }
                let complete = truthy(either(sc, "turnComplete", "turn_complete"));
                let status = either(sc, "interactionStatus", "interaction_status").and_then(Value::as_str);
                if complete && status != Some("IN_PROGRESS") {
                    if let Some(t) = &timing {
                        t.lock().unwrap().mark_done();
                    }
                    return;
                }
            }
        })
    }
}

fn closed_error(code: Option<u16>) -> Error {
    Error::provider(format!(
        "Gemini Live WebSocket closed (code={})",
        code.unwrap_or(1006)
    ))
}

/// Extra inputs for one Live turn.
#[derive(Default)]
pub struct LiveTurnInput {
    /// mic PCM chunks for the utterance
    pub audio: Option<AudioStream>,
    /// live screen frames sent while the turn runs
    pub frames: Option<FrameStream>,
    /// wait for the next 1 fps slot instead of dropping `images`
    pub pace_images: bool,
}

/// `Provider` adapter for the Gemini Live API.
pub struct GeminiLiveProvider {
    pub model: String,
    key: Option<String>,
    pub base_url: String,
    pub config: LiveSessionConfig,
    pub persist_resumption: bool,
    pub callbacks: LiveCallbacks,
    pub clock: Clock,
    pub state: SharedState,
    pub timing: TimingCell,
    pub connector: Option<Arc<dyn WsConnector>>,
    active: Arc<Mutex<Option<Arc<GeminiLiveSession>>>>,
}

/// Aborts the frame pump and closes the session when a turn's stream ends
/// or is dropped.
struct TurnGuard {
    pump: Option<tokio::task::JoinHandle<()>>,
    active: Arc<Mutex<Option<Arc<GeminiLiveSession>>>>,
    session: Arc<GeminiLiveSession>,
}

impl Drop for TurnGuard {
    fn drop(&mut self) {
        if let Some(p) = self.pump.take() {
            p.abort();
        }
        *self.active.lock().unwrap() = None;
        self.session.closed.store(true, Ordering::SeqCst);
        self.session.connected.store(false, Ordering::SeqCst);
        if let Ok(mut tx) = self.session.tx.try_lock() {
            *tx = None;
        }
    }
}

impl GeminiLiveProvider {
    pub fn new(model: &str, key: Option<String>, base_url: &str) -> Self {
        let model = if model.is_empty() {
            DEFAULT_MODEL
        } else {
            model
        };
        let base = if base_url.is_empty() {
            DEFAULT_BASE_URL
        } else {
            base_url
        };
        GeminiLiveProvider {
            model: model.strip_prefix("models/").unwrap_or(model).to_string(),
            key,
            base_url: base.trim_end_matches('/').to_string(),
            config: LiveSessionConfig::default(),
            persist_resumption: true,
            callbacks: LiveCallbacks::default(),
            clock: monotonic(),
            state: SharedState::default(),
            timing: timing_cell(),
            connector: None,
            active: Arc::new(Mutex::new(None)),
        }
    }
    pub fn with_connector(mut self, c: Arc<dyn WsConnector>) -> Self {
        self.connector = Some(c);
        self
    }

    pub fn state(&self) -> LiveSessionState {
        self.state.lock().unwrap().clone()
    }

    /// A persistent session (call `connect`, then `close`).
    pub fn open_session(
        &self,
        system_instruction: &str,
        tools: &[ToolSpec],
        max_tokens: Option<u32>,
    ) -> Result<Arc<GeminiLiveSession>> {
        let key = self
            .key
            .clone()
            .ok_or_else(|| Error::provider("no Gemini API key (set GEMINI_API_KEY)"))?;
        let state = if self.persist_resumption {
            self.state.clone()
        } else {
            SharedState::default()
        };
        Ok(GeminiLiveSession::new(SessionOpts {
            model: self.model.clone(),
            api_key: key,
            base_url: self.base_url.clone(),
            config: self.config.clone(),
            system_instruction: system_instruction.into(),
            tools: tools.to_vec(),
            max_tokens,
            state: Some(state),
            callbacks: self.callbacks.clone(),
            clock: self.clock.clone(),
            connector: self.connector.clone(),
        }))
    }

    /// Cancel the active `stream()` turn (barge-in).
    pub async fn cancel(&self) {
        let s = self.active.lock().unwrap().clone();
        if let Some(s) = s {
            s.cancel().await;
        }
    }

    /// One Live turn: frames (<= 1 fps), messages and optional mic audio in,
    /// text deltas out as soon as they arrive.
    pub fn stream_live(&self, req: StreamRequest, input: LiveTurnInput) -> TextStream {
        let system: Vec<&str> = req
            .messages
            .iter()
            .filter(|m| m.role == Role::System && !m.content.is_empty())
            .map(|m| m.content.as_str())
            .collect();
        let session = self.open_session(&system.join("\n\n"), &req.tools, Some(req.max_tokens));
        let timing = self.timing.clone();
        let active = self.active.clone();
        Box::pin(async_stream::try_stream! {
            let session = session?;
            *timing.lock().unwrap() = StreamTiming::new();
            let non_system: Vec<Message> = req.messages.iter().filter(|m| m.role != Role::System).cloned().collect();
            *active.lock().unwrap() = Some(session.clone());
            let mut guard = TurnGuard { pump: None, active: active.clone(), session: session.clone() };
            session.connect(Some(&timing)).await?;
            for f in &req.images {
                session.send_frame(f, input.pace_images).await?;
            }
            if let Some(mut frames) = input.frames {
                let s = session.clone();
                guard.pump = Some(tokio::spawn(async move {
                    while let Some(f) = frames.next().await {
                        if s.send_frame(&f, false).await.is_err() {
                            break;
                        }
                    }
                }));
            }
            if let Some(mut audio) = input.audio {
                if !non_system.is_empty() {
                    session.send_client_content(&non_system, false).await?;
                }
                let mut sent = false;
                while let Some(chunk) = audio.next().await {
                    if !chunk.is_empty() {
                        sent = true;
                        session.send_audio(&chunk, None).await?;
                    }
                }
                if sent {
                    session.send_audio_end().await?;
                } else if !non_system.is_empty() {
                    session.send_client_content(&[], true).await?;
                }
            } else if !non_system.is_empty() {
                session.send_client_content(&non_system, true).await?;
            } else {
                session.send_text("Describe what is on screen and suggest the next step.").await?;
            }
            let mut turn = session.receive_turn(Some(timing.clone()));
            while let Some(delta) = turn.next().await {
                yield delta?;
            }
            if let Some(p) = guard.pump.take() {
                p.abort();
            }
            session.close().await;
        })
    }
}

impl Provider for GeminiLiveProvider {
    fn name(&self) -> String {
        format!("gemini-live:{}", self.model)
    }
    fn supports_audio_in(&self) -> bool {
        true
    }
    /// Gemini models point on a 0-1000 grid.
    fn coordinate_space(&self) -> &str {
        NORM1000
    }
    fn timing(&self) -> Option<StreamTiming> {
        Some(*self.timing.lock().unwrap())
    }
    fn stream(&self, req: StreamRequest) -> TextStream {
        self.stream_live(req, LiveTurnInput::default())
    }
}

pub fn create(model: &str, config: &Config) -> Result<GeminiLiveProvider> {
    Ok(GeminiLiveProvider::new(
        model,
        config.api_key("gemini"),
        &config.base_url("gemini")?,
    ))
}
