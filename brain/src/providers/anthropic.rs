//! Anthropic Messages API (streaming SSE).

use std::sync::Arc;

use futures_util::StreamExt;
use serde_json::{Value, json};

use super::base::{Provider, StreamRequest, StreamTiming, TextStream, TimingCell, timing_cell};
use super::http::{Transport, default_transport, sse_json};
use crate::config::Config;
use crate::error::{Error, Result};
use crate::types::{Frame, Message, Role};

pub const API_VERSION: &str = "2023-06-01";

pub fn build_payload(model: &str, messages: &[Message], images: &[Frame], max_tokens: u32) -> Value {
    let system: Vec<&str> = messages.iter().filter(|m| m.role == Role::System).map(|m| m.content.as_str()).collect();
    let system = system.join("\n\n");
    let mut convo: Vec<Value> = messages
        .iter()
        .filter(|m| m.role != Role::System)
        .map(|m| json!({"role": m.role.as_str(), "content": [{"type": "text", "text": m.content}]}))
        .collect();
    if !images.is_empty() {
        if convo.last().is_none_or(|m| m["role"] != "user") {
            convo.push(json!({"role": "user", "content": []}));
        }
        let mut blocks: Vec<Value> = images
            .iter()
            .map(|f| json!({"type": "image", "source": {"type": "base64", "media_type": f.mime(), "data": f.b64()}}))
            .collect();
        // Images before the text of the last user turn, as Anthropic recommends.
        let last = convo.last_mut().unwrap();
        if let Some(existing) = last["content"].as_array() {
            blocks.extend(existing.iter().cloned());
        }
        last["content"] = Value::Array(blocks);
    }
    let mut payload = json!({"model": model, "max_tokens": max_tokens, "messages": convo, "stream": true});
    if !system.is_empty() {
        // The system prompt is byte-stable for a session: mark it as a cache
        // breakpoint so every later turn reads it from the prompt cache.
        payload["system"] = json!([{"type": "text", "text": system, "cache_control": {"type": "ephemeral"}}]);
    }
    payload
}

pub struct AnthropicProvider {
    pub model: String,
    key: Option<String>,
    pub base_url: String,
    pub timing: TimingCell,
    pub transport: Option<Arc<dyn Transport>>,
}

impl AnthropicProvider {
    pub fn new(model: &str, key: Option<String>, base_url: &str) -> Self {
        AnthropicProvider { model: model.into(), key, base_url: base_url.into(), timing: timing_cell(), transport: None }
    }
    pub fn with_transport(mut self, t: Arc<dyn Transport>) -> Self {
        self.transport = Some(t);
        self
    }
}

impl Provider for AnthropicProvider {
    fn name(&self) -> String {
        format!("anthropic:{}", self.model)
    }
    fn timing(&self) -> Option<StreamTiming> {
        Some(*self.timing.lock().unwrap())
    }
    fn stream(&self, req: StreamRequest) -> TextStream {
        let setup = (|| -> Result<_> {
            let key = self.key.clone().ok_or_else(|| Error::provider("no Anthropic API key (set ANTHROPIC_API_KEY)"))?;
            let transport = match &self.transport {
                Some(t) => t.clone(),
                None => default_transport()?,
            };
            Ok((key, transport))
        })();
        if setup.is_ok() {
            *self.timing.lock().unwrap() = StreamTiming::new();
        }
        let payload = build_payload(&self.model, &req.messages, &req.images, req.max_tokens);
        let url = format!("{}/messages", self.base_url);
        let timing = self.timing.clone();
        Box::pin(async_stream::try_stream! {
            let (key, transport) = setup?;
            let headers = vec![
                ("x-api-key".to_string(), key),
                ("anthropic-version".to_string(), API_VERSION.to_string()),
                ("content-type".to_string(), "application/json".to_string()),
            ];
            let mut events = sse_json(transport, url, headers, payload, Some(timing.clone()));
            let mut stopped = false;
            while let Some(ev) = events.next().await {
                let ev = ev?;
                match ev.get("type").and_then(Value::as_str) {
                    Some("content_block_delta") => {
                        let delta = ev.get("delta");
                        let is_text = delta.and_then(|d| d.get("type")).and_then(Value::as_str) == Some("text_delta");
                        if let Some(text) = delta.and_then(|d| d.get("text")).and_then(Value::as_str).filter(|_| is_text) {
                            if !text.is_empty() {
                                timing.lock().unwrap().mark_token();
                                yield text.to_string();
                            }
                        }
                    }
                    Some("message_start") => {
                        let usage = ev.get("message").and_then(|m| m.get("usage"));
                        let n = |k: &str| usage.and_then(|u| u.get(k)).and_then(Value::as_i64);
                        let mut t = timing.lock().unwrap();
                        t.input_tokens = n("input_tokens");
                        t.cache_read_tokens = n("cache_read_input_tokens");
                        t.cache_write_tokens = n("cache_creation_input_tokens");
                    }
                    Some("message_delta") => {
                        let n = ev.get("usage").and_then(|u| u.get("output_tokens")).and_then(Value::as_i64);
                        timing.lock().unwrap().output_tokens = n;
                    }
                    Some("error") => {
                        let kind = ev.get("error").and_then(|e| e.get("type")).and_then(Value::as_str).unwrap_or("unknown");
                        Err(Error::provider(format!("Anthropic error: {kind}")))?;
                    }
                    Some("message_stop") => {
                        timing.lock().unwrap().mark_done();
                        stopped = true;
                        break;
                    }
                    _ => {}
                }
            }
            if !stopped {
                Err(Error::provider("Anthropic stream ended before message_stop"))?;
            }
        })
    }
}

pub fn create(model: &str, config: &Config) -> Result<AnthropicProvider> {
    Ok(AnthropicProvider::new(model, config.api_key("anthropic"), &config.base_url("anthropic")?))
}
