//! Stream text commands from the OpenAI Responses SSE endpoint.

use std::sync::Arc;

use base64::Engine as _;
use futures_util::StreamExt;
use serde_json::{Value, json};

use super::base::{Provider, StreamRequest, StreamTiming, TextStream, TimingCell, timing_cell};
use super::http::{HttpRequest, Transport, default_transport, lines};
use crate::config::Config;
use crate::error::{Error, Result};
use crate::types::{Frame, Message};

pub fn image_part(frame: &Frame) -> Value {
    let data = base64::engine::general_purpose::STANDARD.encode(frame.jpeg.as_slice());
    json!({"type": "input_image", "image_url": format!("data:image/jpeg;base64,{data}")})
}

pub fn inputs(messages: &[Message], images: &[Frame]) -> Vec<Value> {
    let mut items: Vec<Value> = messages.iter().map(|m| json!({"role": m.role.as_str(), "content": m.content})).collect();
    if !images.is_empty() {
        if items.last().is_none_or(|m| m["role"] != "user") {
            items.push(json!({"role": "user", "content": ""}));
        }
        let last = items.last_mut().unwrap();
        let text = last["content"].as_str().unwrap_or("").to_string();
        let mut parts: Vec<Value> = if text.is_empty() { vec![] } else { vec![json!({"type": "input_text", "text": text})] };
        parts.extend(images.iter().map(image_part));
        last["content"] = Value::Array(parts);
    }
    items
}

pub struct OpenAIResponses {
    pub model: String,
    key: Option<String>,
    pub base_url: String,
    pub timing: TimingCell,
    pub transport: Option<Arc<dyn Transport>>,
    /// Sent as reasoning.effort to reasoning models only; "" = model default.
    pub reasoning_effort: String,
}

/// OpenAI's reasoning families take `reasoning.effort`; others reject it.
fn reasons(model: &str) -> bool {
    model.starts_with("gpt-5")
        || model.starts_with("gpt-6")
        || (model.starts_with('o') && model[1..].starts_with(|c: char| c.is_ascii_digit()))
}

impl OpenAIResponses {
    pub fn new(model: &str, key: Option<String>, base_url: &str) -> Self {
        OpenAIResponses {
            model: model.into(),
            key,
            base_url: base_url.trim_end_matches('/').into(),
            timing: timing_cell(),
            transport: None,
            reasoning_effort: String::new(),
        }
    }
    pub fn with_reasoning_effort(mut self, effort: &str) -> Self {
        self.reasoning_effort = effort.trim().to_string();
        self
    }
    pub fn with_transport(mut self, t: Arc<dyn Transport>) -> Self {
        self.transport = Some(t);
        self
    }
}

impl Provider for OpenAIResponses {
    fn name(&self) -> String {
        format!("openai:{}", self.model)
    }
    fn timing(&self) -> Option<StreamTiming> {
        Some(*self.timing.lock().unwrap())
    }
    fn stream(&self, req: StreamRequest) -> TextStream {
        *self.timing.lock().unwrap() = StreamTiming::new();
        let mut body = json!({
            "model": self.model,
            "input": inputs(&req.messages, &req.images),
            "stream": true,
            "store": false,
            "max_output_tokens": req.max_tokens,
        });
        if !self.reasoning_effort.is_empty() && reasons(&self.model) {
            body["reasoning"] = json!({"effort": self.reasoning_effort});
        }
        if !req.tools.is_empty() {
            body["tools"] = Value::Array(
                req.tools
                    .iter()
                    .map(
                        |t| json!({"type": "function", "name": t.name, "description": t.description, "parameters": t.parameters}),
                    )
                    .collect(),
            );
        }
        let setup = (|| -> Result<_> {
            let key = self.key.clone().ok_or_else(|| Error::provider("no OpenAI API key (set OPENAI_API_KEY)"))?;
            let transport = match &self.transport {
                Some(t) => t.clone(),
                None => default_transport()?,
            };
            Ok((key, transport))
        })();
        let url = format!("{}/responses", self.base_url);
        let timing = self.timing.clone();
        Box::pin(async_stream::try_stream! {
            let (key, transport) = setup?;
            let resp = transport
                .send(HttpRequest {
                    method: "POST",
                    url,
                    headers: vec![
                        ("authorization".into(), format!("Bearer {key}")),
                        ("content-type".into(), "application/json".into()),
                    ],
                    body: serde_json::to_vec(&body).unwrap_or_default(),
                    timeout: None,
                })
                .await?;
            timing.lock().unwrap().mark_headers();
            if !(200..300).contains(&resp.status) {
                Err(Error::provider(format!("OpenAI Responses: HTTP {}", resp.status)))?;
            }
            let mut ls = lines(resp.body);
            let mut finished = false;
            while let Some(line) = ls.next().await {
                let line = line?;
                let Some(rest) = line.strip_prefix("data:") else { continue };
                let data = rest.trim();
                if data == "[DONE]" {
                    timing.lock().unwrap().mark_done();
                    finished = true;
                    break;
                }
                let event: Value = serde_json::from_str(data).map_err(|e| Error::new("JSONDecodeError", e.to_string()))?;
                let kind = event.get("type").and_then(Value::as_str).unwrap_or("");
                match kind {
                    "response.output_text.delta" => {
                        timing.lock().unwrap().mark_token();
                        yield event.get("delta").and_then(Value::as_str).unwrap_or("").to_string();
                    }
                    "response.completed" => {
                        let usage = event.get("response").and_then(|r| r.get("usage")).cloned().unwrap_or(Value::Null);
                        let mut t = timing.lock().unwrap();
                        t.mark_done();
                        t.input_tokens = usage.get("input_tokens").and_then(Value::as_i64);
                        t.output_tokens = usage.get("output_tokens").and_then(Value::as_i64);
                        finished = true;
                        break;
                    }
                    "error" | "response.failed" | "response.incomplete" | "response.refusal.done" => {
                        Err(Error::provider(format!("OpenAI Responses: {kind}")))?;
                    }
                    _ => {}
                }
            }
            if !finished {
                Err(Error::provider("Responses stream ended prematurely"))?;
            }
        })
    }
}

pub fn create(model: &str, config: &Config) -> Result<OpenAIResponses> {
    let base = config.base_url("openai")?;
    let base = if base.is_empty() { "https://api.openai.com/v1".to_string() } else { base };
    Ok(OpenAIResponses::new(model, config.api_key("openai"), &base).with_reasoning_effort(&config.reasoning_effort))
}

#[cfg(test)]
mod tests {
    use super::reasons;

    #[test]
    fn only_reasoning_models_get_an_effort() {
        for m in ["gpt-6-luna", "gpt-5.1", "o3", "o4-mini"] {
            assert!(reasons(m), "{m}");
        }
        for m in ["gpt-4.1", "gpt-4o", "omni-moderation", "o"] {
            assert!(!reasons(m), "{m}");
        }
    }
}
