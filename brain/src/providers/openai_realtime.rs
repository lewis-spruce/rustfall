//! OpenAI Realtime: one explicit turn per WebSocket. Audio chunks are raw
//! mono PCM16LE at 24 kHz.

use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use futures_util::{Stream, StreamExt};
use serde_json::{Value, json};

use super::base::{Provider, StreamRequest, StreamTiming, TextStream, TimingCell, timing_cell};
use super::openai_responses::image_part;
use super::ws::{WsConnector, WsRecv, default_connector, ws_scheme};
use crate::config::Config;
use crate::error::{Error, Result};
use crate::types::Role;

pub const DEFAULT_MODEL: &str = "gpt-realtime-2.1";
pub const DEFAULT_BASE_URL: &str = "https://api.openai.com/v1";

/// Finite PCM chunks for one utterance.
pub type AudioStream = Pin<Box<dyn Stream<Item = Vec<u8>> + Send>>;

pub struct OpenAIRealtime {
    pub model: String,
    key: Option<String>,
    pub base_url: String,
    pub timing: TimingCell,
    pub connector: Option<Arc<dyn WsConnector>>,
}

/// `?model=...` query value (form-encoded like urlencode).
pub fn form_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

impl OpenAIRealtime {
    pub fn new(model: &str, key: Option<String>, base_url: &str) -> Self {
        OpenAIRealtime {
            model: if model.is_empty() {
                DEFAULT_MODEL.into()
            } else {
                model.into()
            },
            key,
            base_url: base_url.trim_end_matches('/').into(),
            timing: timing_cell(),
            connector: None,
        }
    }
    pub fn with_connector(mut self, c: Arc<dyn WsConnector>) -> Self {
        self.connector = Some(c);
        self
    }

    pub fn url(&self) -> String {
        format!(
            "{}/realtime?model={}",
            ws_scheme(&self.base_url),
            form_encode(&self.model)
        )
    }

    /// One turn; `audio` is a finite stream of PCM chunks for an utterance.
    pub fn stream_audio(&self, req: StreamRequest, audio: Option<AudioStream>) -> TextStream {
        let key = self.key.clone();
        let connector = self.connector.clone().unwrap_or_else(default_connector);
        let url = self.url();
        let timing = self.timing.clone();
        Box::pin(async_stream::try_stream! {
            *timing.lock().unwrap() = StreamTiming::new();
            let key = key.ok_or_else(|| Error::provider("no OpenAI API key (set OPENAI_API_KEY)"))?;
            let pair = connector.connect(&url, &[("Authorization".into(), format!("Bearer {key}"))], None).await?;
            let (mut tx, mut rx) = (pair.tx, pair.rx);
            timing.lock().unwrap().mark_headers();
            let mut session = json!({
                "type": "realtime",
                "output_modalities": ["text"],
                "max_output_tokens": req.max_tokens,
                "audio": {"input": {"turn_detection": null, "format": {"type": "audio/pcm", "rate": 24000}}},
            });
            if !req.tools.is_empty() {
                session["tools"] = Value::Array(
                    req.tools
                        .iter()
                        .map(|t| json!({"type": "function", "name": t.name, "description": t.description, "parameters": t.parameters}))
                        .collect(),
                );
            }
            let instructions: Vec<&str> = req.messages.iter().filter(|m| m.role == Role::System).map(|m| m.content.as_str()).collect();
            if !instructions.is_empty() {
                session["instructions"] = json!(instructions.join("\n"));
            }
            tx.send(json!({"type": "session.update", "session": session}).to_string()).await?;
            for m in req.messages.iter().filter(|m| m.role != Role::System) {
                let kind = if m.role == Role::Assistant { "output_text" } else { "input_text" };
                let item = json!({"type": "message", "role": m.role.as_str(), "content": [{"type": kind, "text": m.content}]});
                tx.send(json!({"type": "conversation.item.create", "item": item}).to_string()).await?;
            }
            for f in &req.images {
                let item = json!({"type": "message", "role": "user", "content": [image_part(f)]});
                tx.send(json!({"type": "conversation.item.create", "item": item}).to_string()).await?;
            }
            let mut size = 0usize;
            if let Some(mut audio) = audio {
                while let Some(chunk) = audio.next().await {
                    if chunk.is_empty() {
                        continue;
                    }
                    size += chunk.len();
                    let b64 = base64::engine::general_purpose::STANDARD.encode(&chunk);
                    tx.send(json!({"type": "input_audio_buffer.append", "audio": b64}).to_string()).await?;
                }
            }
            if size > 0 {
                tx.send(json!({"type": "input_audio_buffer.commit"}).to_string()).await?;
            }
            tx.send(json!({"type": "response.create"}).to_string()).await?;
            loop {
                let msg = tokio::time::timeout(Duration::from_secs(60), rx.recv())
                    .await
                    .map_err(|_| Error::new("TimeoutError", "Realtime receive timed out"))??;
                let text = match msg {
                    WsRecv::Text(t) => t,
                    WsRecv::Closed(code) => {
                        Err(Error::provider(format!("Realtime WebSocket closed (code={})", code.map_or("None".into(), |c| c.to_string()))))?;
                        unreachable!()
                    }
                };
                let event: Value = serde_json::from_str(&text).map_err(|e| Error::new("JSONDecodeError", e.to_string()))?;
                match event.get("type").and_then(Value::as_str).unwrap_or("") {
                    "response.output_text.delta" => {
                        timing.lock().unwrap().mark_token();
                        yield event.get("delta").and_then(Value::as_str).unwrap_or("").to_string();
                    }
                    "error" => {
                        let code = event.get("error").and_then(|e| e.get("code")).map(super::http::value_str).unwrap_or_else(|| "None".into());
                        Err(Error::provider(format!("Realtime error: {code}")))?;
                    }
                    "response.done" => {
                        timing.lock().unwrap().mark_done();
                        let status = event.get("response").and_then(|r| r.get("status")).map(super::http::value_str).unwrap_or_default();
                        if status != "completed" {
                            Err(Error::provider(format!("Realtime response: {status}")))?;
                        }
                        break;
                    }
                    _ => {}
                }
            }
            tx.close().await;
        })
    }
}

impl Provider for OpenAIRealtime {
    fn name(&self) -> String {
        format!("openai-realtime:{}", self.model)
    }
    fn supports_audio_in(&self) -> bool {
        true
    }
    fn timing(&self) -> Option<StreamTiming> {
        Some(*self.timing.lock().unwrap())
    }
    fn stream(&self, req: StreamRequest) -> TextStream {
        self.stream_audio(req, None)
    }
}

pub fn create(model: &str, config: &Config) -> Result<OpenAIRealtime> {
    let base = config.base_url("openai")?;
    let base = if base.is_empty() {
        DEFAULT_BASE_URL.to_string()
    } else {
        base
    };
    Ok(OpenAIRealtime::new(model, config.api_key("openai"), &base))
}
