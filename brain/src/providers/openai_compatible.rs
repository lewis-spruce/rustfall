//! OpenAI-compatible Chat Completions streaming: Ollama, LM Studio, vLLM, any
//! server that speaks /v1/chat/completions. OpenRouter builds on this.

use std::sync::Arc;

use futures_util::StreamExt;
use serde_json::{Value, json};

use super::base::{Provider, StreamRequest, StreamTiming, TextStream, TimingCell, timing_cell};
use super::http::{Transport, default_transport, sse_json};
use crate::commands::model_space;
use crate::config::Config;
use crate::error::{Error, Result};
use crate::pyfmt::take_chars;
use crate::redact::redact;
use crate::types::{Frame, Message};

pub fn build_payload(model: &str, messages: &[Message], images: &[Frame], max_tokens: u32) -> Value {
    let mut out: Vec<Value> = messages.iter().map(|m| json!({"role": m.role.as_str(), "content": m.content})).collect();
    if !images.is_empty() {
        if out.last().is_none_or(|m| m["role"] != "user") {
            out.push(json!({"role": "user", "content": ""}));
        }
        let last = out.last_mut().unwrap();
        let text = last["content"].as_str().unwrap_or("").to_string();
        let mut parts: Vec<Value> =
            images.iter().map(|f| json!({"type": "image_url", "image_url": {"url": f.data_url()}})).collect();
        if !text.is_empty() {
            parts.push(json!({"type": "text", "text": text}));
        }
        last["content"] = Value::Array(parts);
    }
    json!({
        "model": model,
        "messages": out,
        "stream": true,
        "max_tokens": max_tokens,
        "temperature": 0.2,
        "stream_options": {"include_usage": true},
    })
}

/// OpenRouter: one key, most models.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flavor {
    Compatible,
    OpenRouter,
}

pub struct OpenAICompatibleProvider {
    pub vendor: String,
    pub model: String,
    key: Option<String>,
    pub base_url: String,
    pub timing: TimingCell,
    /// Gemini models (e.g. OpenRouter's google/gemini-*) point on a 0-1000
    /// grid, the rest in pixels.
    pub space: &'static str,
    pub flavor: Flavor,
    pub transport: Option<Arc<dyn Transport>>,
}

impl OpenAICompatibleProvider {
    pub fn new(model: &str, key: Option<String>, base_url: &str, vendor: &str, flavor: Flavor) -> Self {
        OpenAICompatibleProvider {
            vendor: vendor.to_string(),
            model: model.to_string(),
            key,
            base_url: base_url.to_string(),
            timing: timing_cell(),
            space: model_space(model),
            flavor,
            transport: None,
        }
    }

    pub fn with_transport(mut self, t: Arc<dyn Transport>) -> Self {
        self.transport = Some(t);
        self
    }

    fn headers(&self) -> Result<Vec<(String, String)>> {
        if self.flavor == Flavor::OpenRouter && self.key.is_none() {
            return Err(Error::provider("no OpenRouter API key (set OPENROUTER_API_KEY)"));
        }
        let mut h = vec![("content-type".to_string(), "application/json".to_string())];
        if let Some(k) = &self.key {
            h.push(("authorization".into(), format!("Bearer {k}")));
        }
        if self.flavor == Flavor::OpenRouter {
            h.push(("x-title".into(), "Freefall".into()));
        }
        Ok(h)
    }

    fn payload(&self, req: &StreamRequest) -> Value {
        let mut p = build_payload(&self.model, &req.messages, &req.images, req.max_tokens);
        if self.flavor == Flavor::OpenRouter {
            // Keep latency low: no reasoning tokens unless the model requires them.
            p["reasoning"] = json!({"enabled": false});
            p["usage"] = json!({"include": true});
        }
        p
    }
}

impl Provider for OpenAICompatibleProvider {
    fn name(&self) -> String {
        format!("{}:{}", self.vendor, self.model)
    }
    fn coordinate_space(&self) -> &str {
        self.space
    }
    fn timing(&self) -> Option<StreamTiming> {
        Some(*self.timing.lock().unwrap())
    }
    fn stream(&self, req: StreamRequest) -> TextStream {
        let setup = (|| -> Result<_> {
            if self.base_url.is_empty() {
                return Err(Error::provider(format!("no base URL for {}", self.vendor)));
            }
            let headers = self.headers()?;
            let transport = match &self.transport {
                Some(t) => t.clone(),
                None => default_transport()?,
            };
            Ok((headers, transport))
        })();
        *self.timing.lock().unwrap() = StreamTiming::new();
        let payload = self.payload(&req);
        let url = format!("{}/chat/completions", self.base_url);
        let timing = self.timing.clone();
        let vendor = self.vendor.clone();
        Box::pin(async_stream::try_stream! {
            let (headers, transport) = setup?;
            let mut events = sse_json(transport, url, headers, payload, Some(timing.clone()));
            while let Some(ev) = events.next().await {
                let ev = ev?;
                if let Some(err) = ev.get("error") {
                    let msg = match err {
                        Value::Object(m) => m.get("message").and_then(Value::as_str).unwrap_or("").to_string(),
                        other => super::http::value_str(other),
                    };
                    Err(Error::provider(format!("{vendor} error: {}", take_chars(&redact(&msg), 200))))?;
                }
                if let Some(Value::Array(choices)) = ev.get("choices") {
                    for choice in choices {
                        if let Some(text) = choice.get("delta").and_then(|d| d.get("content")).and_then(Value::as_str) {
                            if !text.is_empty() {
                                timing.lock().unwrap().mark_token();
                                yield text.to_string();
                            }
                        }
                    }
                }
                if let Some(usage) = ev.get("usage").filter(|u| u.as_object().is_some_and(|m| !m.is_empty())) {
                    let mut t = timing.lock().unwrap();
                    t.input_tokens = usage.get("prompt_tokens").and_then(Value::as_i64);
                    t.output_tokens = usage.get("completion_tokens").and_then(Value::as_i64);
                }
            }
            timing.lock().unwrap().mark_done();
        })
    }
}

pub fn create(model: &str, config: &Config, vendor: &str) -> Result<OpenAICompatibleProvider> {
    let key_vendor = if config.key_envs.contains_key(vendor) { vendor } else { "openai-compatible" };
    Ok(OpenAICompatibleProvider::new(model, config.api_key(key_vendor), &config.base_url(vendor)?, vendor, Flavor::Compatible))
}

pub fn create_openrouter(model: &str, config: &Config) -> Result<OpenAICompatibleProvider> {
    Ok(OpenAICompatibleProvider::new(
        model,
        config.api_key("openrouter"),
        &config.base_url("openrouter")?,
        "openrouter",
        Flavor::OpenRouter,
    ))
}
