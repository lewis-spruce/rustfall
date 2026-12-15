//! Google Gemini `streamGenerateContent` (SSE).

use std::sync::{Arc, LazyLock, Mutex};

use futures_util::StreamExt;
use regex::Regex;
use serde_json::{Value, json};

use super::base::{Provider, StreamRequest, StreamTiming, TextStream, TimingCell, timing_cell};
use super::http::{Transport, default_transport, sse_json};
use crate::commands::NORM1000;
use crate::config::Config;
use crate::error::{Error, Result};
use crate::types::{Frame, Message, Role};

static MAJOR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"gemini-(\d+)").unwrap());

/// Lowest-latency thinking setting for a control loop. Gemini 2.x Flash
/// takes `thinkingBudget: 0`; Gemini 3+ uses `thinkingLevel`. Pro models
/// keep defaults.
pub fn default_thinking(model: &str) -> Option<Value> {
    if !model.contains("flash") {
        return None;
    }
    let major: i64 = MAJOR.captures(model).and_then(|m| m[1].parse().ok()).unwrap_or(2);
    Some(if major < 3 { json!({"thinkingBudget": 0}) } else { json!({"thinkingLevel": "minimal"}) })
}

pub fn build_payload(messages: &[Message], images: &[Frame], max_tokens: u32, thinking: Option<&Value>) -> Value {
    let system: Vec<&str> = messages.iter().filter(|m| m.role == Role::System).map(|m| m.content.as_str()).collect();
    let system = system.join("\n\n");
    let mut contents: Vec<Value> = messages
        .iter()
        .filter(|m| m.role != Role::System)
        .map(|m| {
            let role = if m.role == Role::Assistant { "model" } else { "user" };
            json!({"role": role, "parts": [{"text": m.content}]})
        })
        .collect();
    if !images.is_empty() {
        if contents.last().is_none_or(|c| c["role"] != "user") {
            contents.push(json!({"role": "user", "parts": []}));
        }
        let mut parts: Vec<Value> =
            images.iter().map(|f| json!({"inline_data": {"mime_type": f.mime(), "data": f.b64()}})).collect();
        let last = contents.last_mut().unwrap();
        if let Some(existing) = last["parts"].as_array() {
            parts.extend(existing.iter().cloned());
        }
        last["parts"] = Value::Array(parts);
    }
    let mut gen_cfg = json!({"maxOutputTokens": max_tokens, "temperature": 0.2});
    if let Some(t) = thinking {
        gen_cfg["thinkingConfig"] = t.clone();
    }
    let mut payload = json!({"contents": contents, "generationConfig": gen_cfg});
    if !system.is_empty() {
        payload["systemInstruction"] = json!({"parts": [{"text": system}]});
    }
    payload
}

pub struct GeminiProvider {
    pub model: String,
    key: Option<String>,
    pub base_url: String,
    /// Flash models think by default; for a control loop latency matters more.
    pub thinking: Arc<Mutex<Option<Value>>>,
    pub timing: TimingCell,
    pub transport: Option<Arc<dyn Transport>>,
}

impl GeminiProvider {
    pub fn new(model: &str, key: Option<String>, base_url: &str) -> Self {
        let model = model.strip_prefix("models/").unwrap_or(model).to_string();
        let thinking = default_thinking(&model);
        GeminiProvider {
            model,
            key,
            base_url: base_url.into(),
            thinking: Arc::new(Mutex::new(thinking)),
            timing: timing_cell(),
            transport: None,
        }
    }
    pub fn with_transport(mut self, t: Arc<dyn Transport>) -> Self {
        self.transport = Some(t);
        self
    }
}

impl Provider for GeminiProvider {
    fn name(&self) -> String {
        format!("gemini:{}", self.model)
    }
    fn supports_audio_in(&self) -> bool {
        true
    }
    /// Gemini writes points on a 0-1000 grid whatever the prompt asks.
    fn coordinate_space(&self) -> &str {
        NORM1000
    }
    fn timing(&self) -> Option<StreamTiming> {
        Some(*self.timing.lock().unwrap())
    }
    fn stream(&self, req: StreamRequest) -> TextStream {
        let setup = (|| -> Result<_> {
            let key = self.key.clone().ok_or_else(|| Error::provider("no Gemini API key (set GEMINI_API_KEY)"))?;
            let transport = match &self.transport {
                Some(t) => t.clone(),
                None => default_transport()?,
            };
            Ok((key, transport))
        })();
        let url = format!("{}/models/{}:streamGenerateContent?alt=sse", self.base_url, self.model);
        let timing = self.timing.clone();
        let thinking = self.thinking.clone();
        Box::pin(async_stream::try_stream! {
            let (key, transport) = setup?;
            let headers = vec![("x-goog-api-key".to_string(), key), ("content-type".to_string(), "application/json".to_string())];
            loop {
                *timing.lock().unwrap() = StreamTiming::new();
                let think = thinking.lock().unwrap().clone();
                let payload = build_payload(&req.messages, &req.images, req.max_tokens, think.as_ref());
                let mut yielded = false;
                let mut retry = false;
                let mut events = sse_json(transport.clone(), url.clone(), headers.clone(), payload, Some(timing.clone()));
                while let Some(ev) = events.next().await {
                    let ev = match ev {
                        Ok(ev) => ev,
                        Err(e) => {
                            // Some models reject a thinking setting with HTTP 400; drop it once and retry.
                            if think.is_some() && !yielded && e.message.contains("HTTP 400") {
                                *thinking.lock().unwrap() = None;
                                retry = true;
                                break;
                            }
                            Err(e)?
                        }
                    };
                    if let Some(err) = ev.get("error") {
                        let status = err.get("status").and_then(Value::as_str).unwrap_or("unknown");
                        Err(Error::provider(format!("Gemini error: {status}")))?;
                    }
                    if let Some(Value::Array(cands)) = ev.get("candidates") {
                        for cand in cands {
                            if let Some(Value::Array(parts)) = cand.get("content").and_then(|c| c.get("parts")) {
                                for part in parts {
                                    let thought = part.get("thought").is_some_and(|t| t.as_bool().unwrap_or(!t.is_null()));
                                    if let Some(text) = part.get("text").and_then(Value::as_str) {
                                        if !text.is_empty() && !thought {
                                            timing.lock().unwrap().mark_token();
                                            yielded = true;
                                            yield text.to_string();
                                        }
                                    }
                                }
                            }
                        }
                    }
                    if let Some(usage) = ev.get("usageMetadata").filter(|u| u.as_object().is_some_and(|m| !m.is_empty())) {
                        let mut t = timing.lock().unwrap();
                        t.input_tokens = usage.get("promptTokenCount").and_then(Value::as_i64);
                        t.output_tokens = usage.get("candidatesTokenCount").and_then(Value::as_i64);
                    }
                }
                if retry {
                    continue;
                }
                timing.lock().unwrap().mark_done();
                break;
            }
        })
    }
}

pub fn create(model: &str, config: &Config) -> Result<GeminiProvider> {
    Ok(GeminiProvider::new(model, config.api_key("gemini"), &config.base_url("gemini")?))
}
