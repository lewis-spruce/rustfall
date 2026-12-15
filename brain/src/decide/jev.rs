//! Opt-in TypeSafe System One adapter. No network access until decide().
//!
//! Talks to TypeSafe directly (`jev[:<model>]`, POST /systemone) or to the
//! same model through OpenRouter's Decisions API
//! (`jev:openrouter:typesafe/jev-1.14`, POST /decisions).

use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine as _;
use futures_util::future::BoxFuture;
use serde_json::{Map, Value, json};

use super::base::{Answer, DecideInput, Decider, Kind, Question};
use super::structured::{answers, levels, validate};
use crate::config::Config;
use crate::error::{Error, Result};
use crate::providers::http::{Transport, default_transport, post_json};

pub struct JevDecider {
    pub model: String,
    key: Option<String>,
    pub base_url: String,
    /// OpenRouter serves Jev as "typesafe/jev-x.y" on POST /decisions.
    pub openrouter: bool,
    pub transport: Option<Arc<dyn Transport>>,
}

impl JevDecider {
    pub fn new(model: &str, key: Option<String>, base_url: &str, openrouter: bool) -> Self {
        JevDecider { model: model.into(), key, base_url: base_url.trim_end_matches('/').into(), openrouter, transport: None }
    }
}

fn uuid4() -> String {
    let h = crate::telemetry::random_hex(32);
    format!("{}-{}-4{}-a{}-{}", &h[0..8], &h[8..12], &h[13..16], &h[17..20], &h[20..32])
}

impl Decider for JevDecider {
    fn name(&self) -> String {
        if self.openrouter { format!("openrouter:{}", self.model) } else { format!("typesafe:{}", self.model) }
    }
    fn decide<'a>(&'a self, questions: &'a [Question], input: DecideInput) -> BoxFuture<'a, Result<Vec<Answer>>> {
        Box::pin(async move {
            if questions.is_empty() {
                return Ok(vec![]);
            }
            validate(questions)?;
            let var = if self.openrouter { "OPENROUTER_API_KEY" } else { "TYPESAFE_API_KEY" };
            let key = self.key.clone().ok_or_else(|| Error::new("KeyError", format!("'{var}'")))?;
            let start = Instant::now();
            let mut items = Map::new();
            for q in questions {
                let mut item = json!({"instructions": q.instructions, "type": q.kind.as_str()});
                match q.kind {
                    Kind::Predicate => item["type"] = json!("noul"),
                    Kind::Choice => {
                        let crit: Map<String, Value> =
                            q.options.iter().flatten().map(|o| (o.clone(), Value::String(o.clone()))).collect();
                        item["criteria"] = Value::Object(crit);
                    }
                    Kind::Score => item["criteria"] = json!(levels(q)),
                }
                items.insert(q.name.clone(), item);
            }
            let mut evidence = json!({"text": input.text, "context": input.state.clone().unwrap_or(json!({}))});
            let b64 = |f: &crate::types::Frame| base64::engine::general_purpose::STANDARD.encode(f.jpeg.as_slice());
            let mut body = json!({"model": self.model, "state": evidence, "questions": items});
            let mut path = "systemone";
            if self.openrouter {
                // OpenRouter takes inline image parts in a `state` array.
                path = "decisions";
                let mut state = vec![Value::String(evidence.to_string())];
                state.extend(
                    input.images.iter().map(
                        |f| json!({"type": "image_url", "image_url": {"url": format!("data:image/jpeg;base64,{}", b64(f))}}),
                    ),
                );
                body["state"] = Value::Array(state);
            } else if !input.images.is_empty() {
                let mut assets = Map::new();
                for f in &input.images {
                    assets.insert(uuid4(), json!({"type": "image", "format": "jpg", "data_base64": b64(f)}));
                }
                evidence["frames"] = Value::Array(assets.keys().cloned().map(Value::String).collect());
                body["state"] = evidence;
                body["assets"] = Value::Object(assets);
            }
            let transport = match &self.transport {
                Some(t) => t.clone(),
                None => default_transport()?,
            };
            let resp = post_json(
                transport.as_ref(),
                &format!("{}/{path}", self.base_url),
                vec![("authorization".into(), format!("Bearer {key}")), ("content-type".into(), "application/json".into())],
                &body,
                Some(Duration::from_secs(30)),
            )
            .await?;
            let Some(Value::Object(ans)) = resp.get("answers") else {
                return Err(Error::new("KeyError", "'answers'"));
            };
            let mut rows = Vec::new();
            for (name, row) in ans {
                let mut row = row.clone();
                if row.get("type").and_then(Value::as_str) == Some("noul") {
                    row = json!({"type": "predicate", "probability": row.get("noul").cloned().unwrap_or(Value::Null)});
                }
                if let Value::Object(m) = &mut row {
                    m.insert("name".into(), Value::String(name.clone()));
                }
                rows.push(row);
            }
            answers(questions, &Value::Array(rows), &self.name(), start)
        })
    }
}

pub fn create(model: &str, config: &Config) -> Result<JevDecider> {
    if let Some(rest) = model.strip_prefix("openrouter:") {
        let base = config.base_url("openrouter")?;
        let base = if base.is_empty() { "https://openrouter.ai/api/v1".to_string() } else { base };
        return Ok(JevDecider::new(rest, config.api_key("openrouter"), &base, true));
    }
    let base = config.base_url("typesafe")?;
    let base = if base.is_empty() { "https://api.typesafe.ai/v1".to_string() } else { base };
    Ok(JevDecider::new(if model.is_empty() { "jev-latest" } else { model }, config.api_key("typesafe"), &base, false))
}
