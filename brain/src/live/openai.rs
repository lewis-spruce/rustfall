//! OpenAI Realtime backend for the always-on session (gpt-realtime-2.1),
//! and the Qwen Omni flavour of the same event protocol.
//!
//! One persistent WebSocket with server VAD (barge-in cancels the reply),
//! audio in at 24 kHz, screen frames as still `input_image` items, and
//! function calling. Realtime has no video input, so each frame is a
//! separate image item that stays in the context: changed regions are sent
//! when they are small and old image items are deleted.
//!
//! Qwen (EXPERIMENTAL, untested against the live API): DashScope follows
//! the OpenAI Realtime event shape, but images go in with
//! `input_image_buffer.append` and audio at 16 kHz.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use futures_util::future::BoxFuture;
use serde_json::{Map, Value, json};

use super::base::{EventStream, LiveBackend, LiveEvent, Usage, resample_pcm16};
use crate::config::Config;
use crate::error::{Error, Result};
use crate::providers::http::value_str;
use crate::providers::openai_realtime::form_encode;
use crate::providers::ws::{
    WsConnector, WsReceiver, WsRecv, WsSender, default_connector, ws_scheme,
};
use crate::types::{Frame, ToolSpec};

pub const QWEN_BASE_URL: &str = "https://dashscope-intl.aliyuncs.com/api-ws/v1";

fn int(v: Option<&Value>) -> i64 {
    v.and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)))
        .unwrap_or(0)
}

pub fn usage_from(u: &Map<String, Value>) -> Usage {
    let empty = Map::new();
    let i = u
        .get("input_token_details")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let o = u
        .get("output_token_details")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let mut out = Usage {
        in_text: int(i.get("text_tokens")),
        in_audio: int(i.get("audio_tokens")),
        in_image: int(i.get("image_tokens")),
        out_text: int(o.get("text_tokens")),
        out_audio: int(o.get("audio_tokens")),
    };
    if i.is_empty() && int(u.get("input_tokens")) != 0 {
        out.in_text = int(u.get("input_tokens"));
    }
    if o.is_empty() && int(u.get("output_tokens")) != 0 {
        out.out_text = int(u.get("output_tokens"));
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flavor {
    OpenAI,
    Qwen,
}

#[derive(Default)]
struct Images {
    ids: Vec<String>,
    crops_since_full: usize,
    seq: u64,
}

pub struct OpenAIRealtimeBackend {
    pub flavor: Flavor,
    pub model: String,
    key: String,
    pub base_url: String,
    pub silence_ms: i64,
    pub speak: bool,
    pub transcribe: Option<String>,
    /// image items kept in the conversation
    pub keep_images: usize,
    pub connector: Arc<dyn WsConnector>,
    tx: tokio::sync::Mutex<Option<Box<dyn WsSender>>>,
    rx: tokio::sync::Mutex<Option<Box<dyn WsReceiver>>>,
    images: Mutex<Images>,
    prefers_crops: Mutex<bool>,
    frames: AtomicU64,
}

impl OpenAIRealtimeBackend {
    pub fn new(
        flavor: Flavor,
        model: &str,
        api_key: Option<String>,
        base_url: &str,
    ) -> Result<Self> {
        let vendor = match flavor {
            Flavor::OpenAI => "openai",
            Flavor::Qwen => "qwen",
        };
        let key = api_key
            .filter(|k| !k.is_empty())
            .ok_or_else(|| Error::provider(format!("no {vendor} API key")))?;
        let default_model = if flavor == Flavor::Qwen {
            "qwen3.8-omni-flash-realtime"
        } else {
            "gpt-realtime-2.1"
        };
        Ok(OpenAIRealtimeBackend {
            flavor,
            model: if model.is_empty() {
                default_model.into()
            } else {
                model.into()
            },
            key,
            base_url: base_url.trim_end_matches('/').into(),
            silence_ms: 300,
            speak: false,
            transcribe: Some("gpt-4o-mini-transcribe".into()),
            keep_images: 2,
            connector: default_connector(),
            tx: tokio::sync::Mutex::new(None),
            rx: tokio::sync::Mutex::new(None),
            images: Mutex::new(Images::default()),
            prefers_crops: Mutex::new(flavor == Flavor::OpenAI),
            frames: AtomicU64::new(0),
        })
    }

    pub fn with_connector(mut self, c: Arc<dyn WsConnector>) -> Self {
        self.connector = c;
        self
    }

    pub fn url(&self) -> String {
        match self.flavor {
            Flavor::OpenAI => format!(
                "{}/realtime?model={}",
                ws_scheme(&self.base_url),
                form_encode(&self.model)
            ),
            Flavor::Qwen => format!(
                "{}/realtime?model={}",
                ws_scheme(&self.base_url),
                self.model
            ),
        }
    }

    fn tool_list(tools: &[ToolSpec]) -> Vec<Value> {
        tools
            .iter()
            .map(|t| json!({"type": "function", "name": t.name, "description": t.description, "parameters": t.parameters}))
            .collect()
    }

    pub fn session_update(&self, system: &str, tools: &[ToolSpec]) -> Value {
        if self.flavor == Flavor::Qwen {
            let mut session = json!({
                "modalities": if self.speak { json!(["text", "audio"]) } else { json!(["text"]) },
                "instructions": system,
                "input_audio_format": "pcm16",
                "turn_detection": {"type": "server_vad", "silence_duration_ms": self.silence_ms},
                "input_audio_transcription": {"model": "gummy-realtime-v1"},
            });
            if !tools.is_empty() {
                session["tools"] = Value::Array(Self::tool_list(tools));
            }
            return json!({"type": "session.update", "session": session});
        }
        let mut audio_in = json!({
            "format": {"type": "audio/pcm", "rate": 24000},
            "turn_detection": {
                "type": "server_vad",
                "silence_duration_ms": self.silence_ms,
                "create_response": true,
                "interrupt_response": true,
            },
        });
        if let Some(m) = self.transcribe.as_deref().filter(|m| !m.is_empty()) {
            audio_in["transcription"] = json!({"model": m});
        }
        json!({"type": "session.update", "session": {
            "type": "realtime",
            "instructions": system,
            "output_modalities": if self.speak { json!(["audio"]) } else { json!(["text"]) },
            "audio": {"input": audio_in},
            "tools": Self::tool_list(tools),
            "tool_choice": "auto",
        }})
    }

    async fn send(&self, payload: Value) -> Result<()> {
        let mut g = self.tx.lock().await;
        let tx = g
            .as_mut()
            .ok_or_else(|| Error::provider("Realtime WebSocket is not connected"))?;
        tx.send(payload.to_string()).await
    }

    pub fn image_content(frame: &Frame) -> Value {
        json!({"type": "input_image", "image_url": frame.data_url()})
    }

    async fn send_frame_openai(&self, frame: &Frame, note: &str) -> Result<bool> {
        let crop = frame.meta.contains_key("crop");
        let item_id = {
            let mut im = self.images.lock().unwrap();
            if crop && (im.ids.is_empty() || !*self.prefers_crops.lock().unwrap()) {
                return Ok(false);
            }
            im.seq += 1;
            format!("img_{:06}", im.seq)
        };
        let mut content = vec![Self::image_content(frame)];
        if !note.is_empty() {
            content.insert(0, json!({"type": "input_text", "text": note}));
        }
        self.send(json!({"type": "conversation.item.create", "item": {"id": item_id, "type": "message", "role": "user", "content": content}}))
            .await?;
        // Crops are relative to the previous update: keep the whole chain from
        // its full screen, then replace it with a fresh full screen.
        let rebase = !crop && self.images.lock().unwrap().crops_since_full > 0;
        loop {
            let victim = {
                let mut im = self.images.lock().unwrap();
                if im.ids.is_empty() || !(rebase || im.ids.len() >= self.keep_images) {
                    break;
                }
                // retire dependent crops before their base
                if rebase {
                    im.ids.pop()
                } else {
                    Some(im.ids.remove(0))
                }
            };
            if let Some(id) = victim {
                self.send(json!({"type": "conversation.item.delete", "item_id": id}))
                    .await?;
            }
        }
        let mut im = self.images.lock().unwrap();
        im.ids.push(item_id);
        im.crops_since_full = if crop { im.crops_since_full + 1 } else { 0 };
        *self.prefers_crops.lock().unwrap() = im.crops_since_full + 1 < self.keep_images;
        self.frames.fetch_add(1, Ordering::SeqCst);
        Ok(true)
    }
}

/// One Realtime server event -> live events.
pub fn events_from(ev: &Value) -> Vec<LiveEvent> {
    let s = |k: &str| ev.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    match ev.get("type").and_then(Value::as_str).unwrap_or("") {
        "response.output_text.delta" | "response.output_audio_transcript.delta" => {
            vec![LiveEvent::text("transcript_out", s("delta"))]
        }
        "response.output_audio.delta" => {
            let mut e = LiveEvent::new("audio_out");
            e.audio = base64::engine::general_purpose::STANDARD
                .decode(s("delta"))
                .unwrap_or_default();
            vec![e]
        }
        "conversation.item.input_audio_transcription.delta" => {
            vec![LiveEvent::text("transcript_in", s("delta"))]
        }
        "conversation.item.input_audio_transcription.completed" => {
            let mut e = LiveEvent::text("transcript_in", s("transcript"));
            e.is_final = true;
            vec![e]
        }
        "input_audio_buffer.speech_started" => vec![LiveEvent::activity(true)],
        "input_audio_buffer.speech_stopped" => vec![LiveEvent::activity(false)],
        "response.function_call_arguments.done" => {
            let raw = ev
                .get("arguments")
                .and_then(Value::as_str)
                .filter(|a| !a.is_empty())
                .unwrap_or("{}");
            let args = match serde_json::from_str::<Value>(raw) {
                Ok(Value::Object(m)) => m,
                _ => {
                    let mut m = Map::new();
                    m.insert(
                        "_raw".into(),
                        ev.get("arguments").cloned().unwrap_or(Value::Null),
                    );
                    m
                }
            };
            vec![LiveEvent::tool_call(s("call_id"), s("name"), args)]
        }
        "response.done" => {
            let resp = ev.get("response").cloned().unwrap_or(Value::Null);
            let mut out = vec![];
            if resp.get("status").and_then(Value::as_str) == Some("cancelled") {
                out.push(LiveEvent::new("interrupted"));
            }
            if let Some(Value::Object(u)) = resp
                .get("usage")
                .filter(|u| u.as_object().is_some_and(|m| !m.is_empty()))
            {
                out.push(LiveEvent::usage(usage_from(u)));
            }
            out.push(LiveEvent::new("turn_complete"));
            out
        }
        "error" => {
            let err = ev.get("error").cloned().unwrap_or(Value::Null);
            let text = [err.get("code"), err.get("message")]
                .into_iter()
                .flatten()
                .find(|v| !v.is_null() && v.as_str() != Some(""))
                .map(value_str)
                .unwrap_or_else(|| "error".into());
            vec![LiveEvent::text("error", text)]
        }
        _ => vec![],
    }
}

impl LiveBackend for OpenAIRealtimeBackend {
    fn name(&self) -> String {
        let vendor = if self.flavor == Flavor::Qwen {
            "qwen"
        } else {
            "openai"
        };
        format!("{vendor}-realtime:{}", self.model)
    }
    fn model(&self) -> String {
        self.model.clone()
    }
    /// OpenAI bills every image on each reply; Qwen takes 2/s.
    fn max_fps(&self) -> f64 {
        if self.flavor == Flavor::Qwen {
            1.0
        } else {
            0.5
        }
    }
    fn audio_rate(&self) -> u32 {
        if self.flavor == Flavor::Qwen {
            16_000
        } else {
            24_000
        }
    }
    fn prefers_crops(&self) -> bool {
        *self.prefers_crops.lock().unwrap()
    }
    fn frames_sent(&self) -> u64 {
        self.frames.load(Ordering::SeqCst)
    }
    fn connect<'a>(&'a self, system: &'a str, tools: &'a [ToolSpec]) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let headers = [("Authorization".to_string(), format!("Bearer {}", self.key))];
            let pair = self
                .connector
                .connect(&self.url(), &headers, Some(16 << 20))
                .await?;
            *self.tx.lock().await = Some(pair.tx);
            *self.rx.lock().await = Some(pair.rx);
            self.send(self.session_update(system, tools)).await?;
            {
                let mut im = self.images.lock().unwrap();
                im.ids.clear();
                im.crops_since_full = 0;
            }
            if self.flavor == Flavor::OpenAI {
                *self.prefers_crops.lock().unwrap() = false; // no full screen in the new conversation yet
            }
            Ok(())
        })
    }
    fn send_audio<'a>(&'a self, pcm: &'a [u8], rate: u32) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let pcm = resample_pcm16(pcm, rate, self.audio_rate());
            let b64 = base64::engine::general_purpose::STANDARD.encode(pcm);
            self.send(json!({"type": "input_audio_buffer.append", "audio": b64}))
                .await
        })
    }
    fn send_frame<'a>(&'a self, frame: &'a Frame, note: &'a str) -> BoxFuture<'a, Result<bool>> {
        Box::pin(async move {
            if self.flavor == Flavor::Qwen {
                self.send(json!({"type": "input_image_buffer.append", "image": frame.b64()}))
                    .await?;
                self.frames.fetch_add(1, Ordering::SeqCst);
                return Ok(true);
            }
            self.send_frame_openai(frame, note).await
        })
    }
    fn send_text<'a>(&'a self, text: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let item = json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": text}]});
            self.send(json!({"type": "conversation.item.create", "item": item}))
                .await?;
            self.send(json!({"type": "response.create"})).await
        })
    }
    fn send_tool_result<'a>(
        &'a self,
        call_id: &'a str,
        _name: &'a str,
        result: Value,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let item = json!({"type": "function_call_output", "call_id": call_id, "output": result.to_string()});
            self.send(json!({"type": "conversation.item.create", "item": item}))
                .await?;
            self.send(json!({"type": "response.create"})).await
        })
    }
    fn events(&self) -> EventStream<'_> {
        Box::pin(async_stream::stream! {
            loop {
                let got = {
                    let mut g = self.rx.lock().await;
                    match g.as_mut() {
                        Some(rx) => rx.recv().await,
                        None => Ok(WsRecv::Closed(None)),
                    }
                };
                let text = match got {
                    Ok(WsRecv::Text(t)) => t,
                    Ok(WsRecv::Closed(code)) => {
                        yield LiveEvent::text("error", format!("closed ({})", code.unwrap_or(1006)));
                        yield LiveEvent::new("closed");
                        return;
                    }
                    Err(e) => {
                        yield LiveEvent::text("error", e.message);
                        yield LiveEvent::new("closed");
                        return;
                    }
                };
                let Ok(ev) = serde_json::from_str::<Value>(&text) else { continue };
                for e in events_from(&ev) {
                    yield e;
                }
            }
        })
    }
    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            if let Some(mut tx) = self.tx.lock().await.take() {
                tx.close().await;
            }
            if let Ok(mut rx) = self.rx.try_lock() {
                *rx = None;
            }
        })
    }
}

pub fn create(model: &str, config: &Config) -> Result<OpenAIRealtimeBackend> {
    let base = config.base_url("openai")?;
    let base = if base.is_empty() {
        "https://api.openai.com/v1".to_string()
    } else {
        base
    };
    OpenAIRealtimeBackend::new(Flavor::OpenAI, model, config.api_key("openai"), &base)
}

pub fn create_qwen(model: &str, config: &Config) -> Result<OpenAIRealtimeBackend> {
    let base = config.base_url("dashscope")?;
    let base = if base.is_empty() {
        QWEN_BASE_URL.to_string()
    } else {
        base
    };
    OpenAIRealtimeBackend::new(Flavor::Qwen, model, config.api_key("dashscope"), &base)
}
