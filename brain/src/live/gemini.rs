//! Gemini Live backend for the always-on session (default gemini-4-live).
//!
//! Audio and video go in through `realtimeInput`; function calls come back
//! as `toolCall` and are answered with `toolResponse`. Built on
//! `GeminiLiveSession`, which handles the 1 fps video cap, context window
//! compression and session resumption.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use futures_util::future::BoxFuture;
use serde_json::{Map, Value, json};

use super::base::{EventStream, LiveBackend, LiveEvent, Usage};
use crate::config::Config;
use crate::error::{Error, Result};
use crate::providers::gemini_live::{
    DEFAULT_BASE_URL, GeminiLiveSession, LiveSessionConfig, SessionOpts,
};
use crate::providers::http::value_str;
use crate::providers::ws::WsConnector;
use crate::types::{Frame, ToolSpec};

fn int(v: Option<&Value>) -> i64 {
    v.and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)))
        .unwrap_or(0)
}

fn nonempty_array(v: Option<&Value>) -> Option<&Vec<Value>> {
    v.and_then(Value::as_array).filter(|a| !a.is_empty())
}

/// `usageMetadata` -> Usage. Each turn bills the whole context window.
pub fn usage_from(meta: &Map<String, Value>) -> Usage {
    let mut u = Usage::default();
    match nonempty_array(meta.get("promptTokensDetails")) {
        Some(details) => {
            for d in details {
                let n = int(d.get("tokenCount"));
                match d.get("modality").and_then(Value::as_str) {
                    Some("AUDIO") => u.in_audio += n,
                    Some("IMAGE" | "VIDEO") => u.in_image += n,
                    _ => u.in_text += n,
                }
            }
        }
        None => u.in_text += int(meta.get("promptTokenCount")),
    }
    match nonempty_array(meta.get("responseTokensDetails")) {
        Some(details) => {
            for d in details {
                let n = int(d.get("tokenCount"));
                if d.get("modality").and_then(Value::as_str) == Some("AUDIO") {
                    u.out_audio += n;
                } else {
                    u.out_text += n;
                }
            }
        }
        None => u.out_text += int(meta.get("responseTokenCount")),
    }
    u.out_text += int(meta.get("thoughtsTokenCount"));
    u
}

/// Where a backend reads server messages from (the session, or a test stub).
pub trait MessageSource: Send + Sync {
    fn recv_message(&self) -> BoxFuture<'_, Result<Map<String, Value>>>;
}

impl MessageSource for GeminiLiveSession {
    fn recv_message(&self) -> BoxFuture<'_, Result<Map<String, Value>>> {
        Box::pin(GeminiLiveSession::recv_message(self))
    }
}

pub struct GeminiLiveBackend {
    pub model: String,
    key: String,
    pub base_url: String,
    pub config: LiveSessionConfig,
    pub connector: Option<Arc<dyn WsConnector>>,
    pub session: Mutex<Option<Arc<GeminiLiveSession>>>,
    /// Overrides the session as the event source (tests).
    pub source: Mutex<Option<Arc<dyn MessageSource>>>,
    frames: AtomicU64,
}

/// Options for `GeminiLiveBackend::new`.
#[derive(Debug, Clone)]
pub struct GeminiLiveOpts {
    pub silence_ms: Option<i64>,
    pub proactive_video: bool,
    pub thinking_level: Option<String>,
    pub media_resolution: Option<String>,
}

impl Default for GeminiLiveOpts {
    fn default() -> Self {
        GeminiLiveOpts {
            silence_ms: Some(300),
            proactive_video: false,
            thinking_level: None,
            media_resolution: Some("MEDIA_RESOLUTION_LOW".into()),
        }
    }
}

impl GeminiLiveBackend {
    pub fn new(
        model: &str,
        api_key: Option<String>,
        base_url: &str,
        o: GeminiLiveOpts,
    ) -> Result<Self> {
        let key = api_key
            .filter(|k| !k.is_empty())
            .ok_or_else(|| Error::provider("no Gemini API key (set GEMINI_API_KEY)"))?;
        let model = if model.is_empty() {
            "gemini-4-live"
        } else {
            model
        };
        Ok(GeminiLiveBackend {
            model: model.strip_prefix("models/").unwrap_or(model).to_string(),
            key,
            base_url: if base_url.is_empty() {
                DEFAULT_BASE_URL.into()
            } else {
                base_url.into()
            },
            config: LiveSessionConfig {
                input_audio_transcription: true,
                silence_duration_ms: o.silence_ms,
                proactive_video: o.proactive_video,
                thinking_level: o.thinking_level,
                media_resolution: o.media_resolution,
                max_reconnects: 1_000_000,
                ..Default::default()
            },
            connector: None,
            session: Mutex::new(None),
            source: Mutex::new(None),
            frames: AtomicU64::new(0),
        })
    }

    fn session(&self) -> Result<Arc<GeminiLiveSession>> {
        self.session
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| Error::provider("Gemini Live WebSocket is not connected"))
    }
}

/// Server messages -> live events.
pub fn events_from(msg: &Map<String, Value>) -> Vec<LiveEvent> {
    let mut out = Vec::new();
    if let Some(err) = msg.get("error") {
        let text = [err.get("status"), err.get("code")]
            .into_iter()
            .flatten()
            .find(|v| !v.is_null() && v.as_str() != Some(""))
            .map(value_str)
            .unwrap_or_else(|| "error".into());
        out.push(LiveEvent::text("error", text));
        return out;
    }
    if let Some(Value::Object(call)) = msg.get("toolCall") {
        for fc in call
            .get("functionCalls")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
        {
            let id = fc.get("id").map(value_str).unwrap_or_default();
            let name = fc
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let args = fc
                .get("args")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            out.push(LiveEvent::tool_call(id, name, args));
        }
    }
    if let Some(Value::Object(va)) = msg.get("voiceActivity") {
        out.push(LiveEvent::activity(
            va.get("type").and_then(Value::as_str) == Some("ACTIVITY_START"),
        ));
    }
    if let Some(Value::Object(sc)) = msg.get("serverContent") {
        if let Some(Value::Object(tx)) = sc.get("inputTranscription") {
            if let Some(t) = tx
                .get("text")
                .and_then(Value::as_str)
                .filter(|t| !t.is_empty())
            {
                let mut e = LiveEvent::text("transcript_in", t);
                e.is_final = tx.get("finished").and_then(Value::as_bool).unwrap_or(false);
                out.push(e);
            }
        }
        if sc
            .get("interrupted")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            out.push(LiveEvent::new("interrupted"));
        }
        if let Some(Value::Object(turn)) = sc.get("modelTurn") {
            for part in turn
                .get("parts")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
            {
                let Value::Object(part) = part else { continue };
                if part
                    .get("thought")
                    .is_some_and(|t| t.as_bool().unwrap_or(!t.is_null()))
                {
                    continue;
                }
                if let Some(data) = part
                    .get("inlineData")
                    .and_then(|i| i.get("data"))
                    .and_then(Value::as_str)
                    .filter(|d| !d.is_empty())
                {
                    let mut e = LiveEvent::new("audio_out");
                    e.audio = base64::engine::general_purpose::STANDARD
                        .decode(data)
                        .unwrap_or_default();
                    out.push(e);
                }
                if let Some(t) = part
                    .get("text")
                    .and_then(Value::as_str)
                    .filter(|t| !t.is_empty())
                {
                    out.push(LiveEvent::text("transcript_out", t));
                }
            }
        }
        if let Some(t) = sc
            .get("outputTranscription")
            .and_then(|o| o.get("text"))
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
        {
            out.push(LiveEvent::text("transcript_out", t));
        }
        if sc
            .get("turnComplete")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            out.push(LiveEvent::new("turn_complete"));
        }
    }
    if let Some(Value::Object(meta)) = msg.get("usageMetadata") {
        out.push(LiveEvent::usage(usage_from(meta)));
    }
    out
}

impl LiveBackend for GeminiLiveBackend {
    fn name(&self) -> String {
        format!("gemini-live:{}", self.model)
    }
    fn model(&self) -> String {
        self.model.clone()
    }
    fn max_fps(&self) -> f64 {
        1.0
    }
    /// native rate; the API also resamples other rates
    fn audio_rate(&self) -> u32 {
        16_000
    }
    /// frames are a video stream: keep them whole
    fn prefers_crops(&self) -> bool {
        false
    }
    fn idle_s(&self) -> f64 {
        let Ok(s) = self.session() else { return 0.0 };
        let last = *s.last_send_at.lock().unwrap();
        last.map(|t| (s.clock)() - t).unwrap_or(0.0)
    }
    fn frames_sent(&self) -> u64 {
        self.frames.load(Ordering::SeqCst)
    }
    fn reconnects(&self) -> u64 {
        self.session()
            .map(|s| s.state.lock().unwrap().reconnect_count)
            .unwrap_or(0)
    }
    fn connect<'a>(&'a self, system: &'a str, tools: &'a [ToolSpec]) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let mut o = SessionOpts::new(&self.model, &self.key);
            o.base_url = self.base_url.clone();
            o.config = self.config.clone();
            o.system_instruction = system.into();
            o.tools = tools.to_vec();
            o.connector = self.connector.clone();
            let s = GeminiLiveSession::new(o);
            *self.session.lock().unwrap() = Some(s.clone());
            s.connect(None).await
        })
    }
    fn send_audio<'a>(&'a self, pcm: &'a [u8], rate: u32) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move { self.session()?.send_audio(pcm, Some(rate)).await })
    }
    fn send_frame<'a>(&'a self, frame: &'a Frame, _note: &'a str) -> BoxFuture<'a, Result<bool>> {
        Box::pin(async move {
            let ok = self.session()?.send_frame(frame, false).await?;
            if ok {
                self.frames.fetch_add(1, Ordering::SeqCst);
            }
            Ok(ok)
        })
    }
    fn send_text<'a>(&'a self, text: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move { self.session()?.send_text(text).await })
    }
    fn send_tool_result<'a>(
        &'a self,
        call_id: &'a str,
        name: &'a str,
        result: Value,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            self.session()?
                .send_tool_response(vec![
                    json!({"id": call_id, "name": name, "response": result}),
                ])
                .await
        })
    }
    fn events(&self) -> EventStream<'_> {
        Box::pin(async_stream::stream! {
            let source: Option<Arc<dyn MessageSource>> = match self.source.lock().unwrap().clone() {
                Some(s) => Some(s),
                None => self.session.lock().unwrap().clone().map(|s| s as Arc<dyn MessageSource>),
            };
            let Some(source) = source else {
                yield LiveEvent::text("error", "Gemini Live WebSocket is not connected");
                yield LiveEvent::new("closed");
                return;
            };
            loop {
                match source.recv_message().await {
                    Ok(msg) => {
                        for e in events_from(&msg) {
                            yield e;
                        }
                    }
                    Err(e) => {
                        yield LiveEvent::text("error", e.message);
                        yield LiveEvent::new("closed");
                        return;
                    }
                }
            }
        })
    }
    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let s = self.session.lock().unwrap().clone();
            if let Some(s) = s {
                s.close().await;
            }
        })
    }
}

pub fn create(model: &str, config: &Config) -> Result<GeminiLiveBackend> {
    GeminiLiveBackend::new(
        model,
        config.api_key("gemini"),
        &config.base_url("gemini")?,
        GeminiLiveOpts::default(),
    )
}
