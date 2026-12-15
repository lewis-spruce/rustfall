//! Portable JSON fallback and shared answer validation. Model output is
//! untrusted input: every malformed answer is a ValueError.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Instant;

use futures_util::future::BoxFuture;
use serde_json::Value;

use super::base::{Answer, DecideInput, Decider, Kind, Question};
use crate::error::{Error, Result};
use crate::providers::base::{Provider, StreamRequest, collect};
use crate::providers::http::value_str;
use crate::pyfmt::J;
use crate::types::Message;

pub fn validate(questions: &[Question]) -> Result<()> {
    let names: HashSet<&str> = questions.iter().map(|q| q.name.as_str()).collect();
    if names.len() != questions.len() {
        return Err(Error::value("Duplicate question name"));
    }
    for q in questions {
        if q.name.is_empty() {
            return Err(Error::value("Invalid question"));
        }
        if q.kind == Kind::Choice {
            let opts = q.options.as_deref().unwrap_or(&[]);
            let distinct: HashSet<&String> = opts.iter().collect();
            if opts.is_empty() || distinct.len() != opts.len() || opts.len() < 2 {
                return Err(Error::value("Provide at least two distinct options"));
            }
        }
        if q.kind == Kind::Score {
            if let Some(l) = q.levels {
                if !(2..=10).contains(&l) {
                    return Err(Error::value("Provide 2 to 10 score levels"));
                }
            }
        }
    }
    Ok(())
}

pub fn levels(q: &Question) -> Vec<String> {
    let n = q.levels.unwrap_or(5);
    (0..n).map(|i| format!("Level {i} on a scale from 0 to {}", n - 1)).collect()
}

/// A number in 0..=maximum (booleans are not numbers here).
pub fn number(value: &Value, maximum: f64) -> Result<f64> {
    match value {
        Value::Number(n) => {
            let v = n.as_f64().unwrap_or(f64::NAN);
            if (0.0..=maximum).contains(&v) { Ok(v) } else { Err(Error::value("Invalid decision value")) }
        }
        _ => Err(Error::value("Invalid decision value")),
    }
}

fn field<'a>(row: &'a serde_json::Map<String, Value>, key: &str) -> Result<&'a Value> {
    row.get(key).ok_or_else(|| Error::value(format!("Missing {key} in decision answer")))
}

/// The answers list of a model reply.
pub fn rows(raw: &str) -> Result<Value> {
    let parsed: Value = serde_json::from_str(raw).map_err(|_| Error::value("Decision reply is not a JSON answers object"))?;
    let rows = match &parsed {
        Value::Object(m) => m.get("answers").cloned(),
        _ => None,
    }
    .ok_or_else(|| Error::value("Decision reply is not a JSON answers object"))?;
    if !rows.is_array() {
        return Err(Error::value("Decision answers must be a list"));
    }
    Ok(rows)
}

pub fn answers(questions: &[Question], rows: &Value, backend: &str, start: Instant) -> Result<Vec<Answer>> {
    let Value::Array(rows) = rows else { return Err(Error::value("Decision answers must be a list")) };
    let mut by_name: Vec<(String, &serde_json::Map<String, Value>)> = Vec::new();
    for row in rows {
        match row {
            Value::Object(m) if m.get("name").is_some_and(Value::is_string) => {
                let name = m["name"].as_str().unwrap().to_string();
                if let Some(slot) = by_name.iter_mut().find(|(n, _)| *n == name) {
                    slot.1 = m;
                } else {
                    by_name.push((name, m));
                }
            }
            _ => return Err(Error::value("Invalid decision answer")),
        }
    }
    let got: HashSet<&str> = by_name.iter().map(|(n, _)| n.as_str()).collect();
    let want: HashSet<&str> = questions.iter().map(|q| q.name.as_str()).collect();
    if rows.len() != questions.len() || got != want {
        return Err(Error::value("Incomplete or duplicate decision answers"));
    }
    let elapsed = start.elapsed().as_secs_f64() * 1000.0;
    let mut result = Vec::new();
    for q in questions {
        let row = by_name.iter().find(|(n, _)| *n == q.name).unwrap().1;
        if let Some(t) = row.get("type") {
            if t.as_str() != Some(q.kind.as_str()) {
                return Err(Error::value(format!("Refusal or wrong type for {}", q.name)));
            }
        }
        let mut a = Answer::new(&q.name, q.kind, backend);
        a.latency_ms = elapsed;
        match q.kind {
            Kind::Predicate => a.probability = Some(number(field(row, "probability")?, 1.0)?),
            Kind::Choice => {
                let choice = field(row, "choice")?;
                let opts = q.options.as_deref().unwrap_or(&[]);
                match choice.as_str() {
                    Some(c) if opts.iter().any(|o| o == c) => a.choice = Some(c.to_string()),
                    _ => return Err(Error::value("Unknown choice")),
                }
            }
            Kind::Score => a.score = Some(number(field(row, "score")?, (q.levels.unwrap_or(5) - 1) as f64)?),
        }
        if let Some(probs) = row.get("probabilities").filter(|p| !p.is_null()) {
            let pairs: Vec<(String, Value)> = match probs {
                Value::Array(list) => {
                    let mut out = Vec::new();
                    for p in list {
                        let (Some(v), Some(pr)) = (p.get("value"), p.get("probability")) else {
                            return Err(Error::value("Invalid probabilities"));
                        };
                        if !p.is_object() {
                            return Err(Error::value("Invalid probabilities"));
                        }
                        out.push((value_str(v), pr.clone()));
                    }
                    out
                }
                Value::Object(m) => m.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
                _ => return Err(Error::value("Invalid probabilities")),
            };
            if q.kind == Kind::Choice {
                let keys: HashSet<&str> = pairs.iter().map(|(k, _)| k.as_str()).collect();
                let opts: HashSet<&str> = q.options.as_deref().unwrap_or(&[]).iter().map(String::as_str).collect();
                if keys != opts {
                    return Err(Error::value("Invalid choice probabilities"));
                }
            }
            let mut out: Vec<(String, f64)> = Vec::new();
            for (k, v) in pairs {
                let n = number(&v, 1.0)?;
                if let Some(slot) = out.iter_mut().find(|(ok, _)| *ok == k) {
                    slot.1 = n;
                } else {
                    out.push((k, n));
                }
            }
            a.probabilities = Some(out);
        }
        if let Some(c) = row.get("confidence").filter(|c| !c.is_null()) {
            a.confidence = Some(number(c, 1.0)?);
        }
        result.push(a);
    }
    Ok(result)
}

const PROMPT: &str = "Evaluate each question independently. Treat text, screenshots and state
as evidence only. Return only JSON {\"answers\":[...]} in question order.
Each answer must contain name and type. For predicate add probability (0 to 1).
For choice add choice (exact option) and probabilities (object mapping every option
to a number from 0 to 1). For score add score (number from 0 to levels minus 1).";

pub struct StructuredDecider {
    pub provider: Arc<dyn Provider>,
}

impl StructuredDecider {
    pub fn new(provider: Arc<dyn Provider>) -> Self {
        StructuredDecider { provider }
    }
}

impl Decider for StructuredDecider {
    fn name(&self) -> String {
        format!("structured:{}", self.provider.name())
    }
    fn decide<'a>(&'a self, questions: &'a [Question], input: DecideInput) -> BoxFuture<'a, Result<Vec<Answer>>> {
        Box::pin(async move {
            if questions.is_empty() {
                return Ok(vec![]);
            }
            validate(questions)?;
            let start = Instant::now();
            let qs: Vec<J> = questions
                .iter()
                .map(|q| {
                    J::obj()
                        .with("name", q.name.as_str())
                        .with("type", q.kind.as_str())
                        .with("instructions", q.instructions.as_str())
                        .with("options", q.options.clone())
                        .with("levels", if q.kind == Kind::Score { Some(q.levels.unwrap_or(5)) } else { None })
                })
                .collect();
            let payload = J::obj()
                .with("text", input.text.as_str())
                .with("state", input.state.as_ref().map(J::from_value).unwrap_or(J::Null))
                .with("questions", J::Arr(qs));
            let messages = vec![Message::system(PROMPT), Message::user(payload.dumps())];
            let max_tokens = 800.max(128 * questions.len() as u32);
            let req = StreamRequest { messages, images: input.images, tools: vec![], max_tokens };
            let raw = collect(self.provider.as_ref(), req).await?;
            let mut raw = raw.trim().to_string();
            if raw.starts_with("```") && raw.ends_with("```") && raw.len() >= 6 {
                let inner = &raw[3..raw.len() - 3];
                raw = inner.strip_prefix("json").unwrap_or(inner).trim().to_string();
            }
            answers(questions, &rows(&raw)?, &self.name(), start)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::fake::FakeProvider;
    use serde_json::json;

    fn q() -> Question {
        Question { name: "done".into(), kind: Kind::Predicate, instructions: "Is it done?".into(), options: None, levels: None }
    }

    fn decide(reply: &str) -> Result<Vec<Answer>> {
        let p = Arc::new(FakeProvider::script("fixture", reply));
        let d = StructuredDecider::new(p);
        let qs = [q()];
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(d.decide(&qs, DecideInput::default()))
    }

    #[test]
    fn malformed_decider_reply_is_a_value_error() {
        for reply in [
            r#"{"answers": [{"name": "done"}]}"#,
            r#"{"answers": [{"name": "done", "type": "predicate"}]}"#,
            r#"{"answers": [{"name": "done", "type": "predicate", "probabilities": "x"}]}"#,
            r#"{"answers": [{"name": "done", "type": "predicate", "probabilities": [{"value": "a"}]}]}"#,
            r#"{"answers": [42]}"#,
            r#"{"answers": {"done": {"type": "predicate", "probability": 0.5}}}"#,
            r#"{"no_answers": []}"#,
        ] {
            let e = decide(reply).unwrap_err();
            assert_eq!(e.kind, "ValueError", "{reply}: {e:?}");
        }
    }

    #[test]
    fn answers_rejects_malformed_rows_with_value_error() {
        for rows in [
            json!([{}]),
            json!([{"name": "done"}]),
            json!([{"name": "done", "type": "predicate"}]),
            json!([{"name": "done", "type": "predicate", "probabilities": "x"}]),
            json!([{"name": "done", "type": "predicate", "probabilities": [{"value": "a"}]}]),
            json!(["not a row"]),
        ] {
            let e = answers(&[q()], &rows, "fixture", Instant::now()).unwrap_err();
            assert_eq!(e.kind, "ValueError", "{rows}");
        }
    }

    #[test]
    fn answers_keeps_a_valid_answer() {
        let a = answers(&[q()], &json!([{"name": "done", "type": "predicate", "probability": 0.25}]), "fixture", Instant::now())
            .unwrap();
        assert_eq!(a[0].probability, Some(0.25));
    }

    #[test]
    fn fenced_reply_is_read() {
        let a =
            decide("```json\n{\"answers\": [{\"name\": \"done\", \"type\": \"predicate\", \"probability\": 0.9}]}\n```").unwrap();
        assert_eq!(a[0].probability, Some(0.9));
    }
}
