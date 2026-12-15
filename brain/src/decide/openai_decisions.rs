//! One Decisions request per shared observation (OpenAI `/decisions`).

use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::future::BoxFuture;
use serde_json::{Value, json};

use super::base::{Answer, DecideInput, Decider, Kind, Question};
use super::structured::{answers, levels, validate};
use crate::config::Config;
use crate::error::{Error, Result};
use crate::providers::http::{Transport, default_transport, post_json};
use crate::providers::openai_responses::image_part;

pub fn question(q: &Question) -> Value {
    let mut item = json!({"name": q.name, "type": q.kind.as_str(), "instructions": q.instructions});
    match q.kind {
        Kind::Choice => {
            item["choices"] = Value::Array(q.options.iter().flatten().map(|o| json!({"value": o})).collect());
        }
        Kind::Score => {
            item["levels"] = Value::Array(
                levels(q).into_iter().enumerate().map(|(i, l)| json!({"label": i.to_string(), "description": l})).collect(),
            );
        }
        Kind::Predicate => {}
    }
    item
}

pub struct OpenAIDecisions {
    key: Option<String>,
    pub base_url: String,
    pub transport: Option<Arc<dyn Transport>>,
}

impl OpenAIDecisions {
    pub fn new(key: Option<String>, base_url: &str) -> Self {
        OpenAIDecisions { key, base_url: base_url.trim_end_matches('/').into(), transport: None }
    }
}

impl Decider for OpenAIDecisions {
    fn name(&self) -> String {
        "openai:gpt-6-luna".into()
    }
    fn decide<'a>(&'a self, questions: &'a [Question], input: DecideInput) -> BoxFuture<'a, Result<Vec<Answer>>> {
        Box::pin(async move {
            if questions.is_empty() {
                return Ok(vec![]);
            }
            validate(questions)?;
            let start = Instant::now();
            let mut parts: Vec<Value> = Vec::new();
            if !input.text.is_empty() {
                parts.push(json!({"type": "input_text", "text": input.text}));
            }
            if let Some(state) = &input.state {
                parts.push(json!({"type": "input_json", "data": state}));
            }
            parts.extend(input.images.iter().map(image_part));
            let body = json!({
                "model": "gpt-6-luna",
                "input": [{"role": "user", "content": parts}],
                "questions": questions.iter().map(question).collect::<Vec<_>>(),
            });
            let key = self.key.clone().ok_or_else(|| Error::new("KeyError", "'OPENAI_API_KEY'"))?;
            let transport = match &self.transport {
                Some(t) => t.clone(),
                None => default_transport()?,
            };
            let resp = post_json(
                transport.as_ref(),
                &format!("{}/decisions", self.base_url),
                vec![("authorization".into(), format!("Bearer {key}")), ("content-type".into(), "application/json".into())],
                &body,
                Some(Duration::from_secs(30)),
            )
            .await?;
            let rows = resp.get("answers").ok_or_else(|| Error::new("KeyError", "'answers'"))?;
            answers(questions, rows, &self.name(), start)
        })
    }
}

pub fn create(model: &str, config: &Config) -> Result<OpenAIDecisions> {
    if !model.is_empty() && model != "gpt-6-luna" {
        return Err(Error::value("Decisions requires gpt-6-luna"));
    }
    let base = config.base_url("openai")?;
    let base = if base.is_empty() { "https://api.openai.com/v1".to_string() } else { base };
    Ok(OpenAIDecisions::new(config.api_key("openai"), &base))
}
