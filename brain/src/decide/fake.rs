//! Scripted decider for tests: answers come from a map, calls are recorded.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use futures_util::future::BoxFuture;
use serde_json::Value;

use super::base::{Answer, DecideInput, Decider, Kind, Question};
use crate::error::{Error, Result};

#[derive(Debug, Clone, PartialEq)]
pub struct FakeCall {
    pub questions: Vec<String>,
    pub text: String,
    pub images: usize,
}

#[derive(Debug, Default)]
pub struct FakeDecider {
    /// name -> probability (predicate) | choice str (choice) | score (score)
    pub answers: HashMap<String, Value>,
    pub delay_s: f64,
    pub calls: Mutex<Vec<FakeCall>>,
}

impl FakeDecider {
    pub fn new(answers: HashMap<String, Value>) -> Self {
        FakeDecider { answers, delay_s: 0.0, calls: Mutex::new(Vec::new()) }
    }

    pub fn with(pairs: &[(&str, Value)]) -> Self {
        Self::new(pairs.iter().map(|(k, v)| (k.to_string(), v.clone())).collect())
    }

    pub fn calls(&self) -> Vec<FakeCall> {
        self.calls.lock().unwrap().clone()
    }

    /// Offline benchmarks can set FREEFALL_FAKE_ANSWERS (JSON, question name
    /// -> answer) and FREEFALL_FAKE_DECIDE_MS (simulated latency).
    pub fn from_env(env: &dyn Fn(&str) -> Option<String>) -> Result<Self> {
        let raw = env("FREEFALL_FAKE_ANSWERS").filter(|s| !s.is_empty()).unwrap_or_else(|| "{}".into());
        let answers: HashMap<String, Value> =
            serde_json::from_str(&raw).map_err(|e| Error::value(format!("FREEFALL_FAKE_ANSWERS: {e}")))?;
        let ms: f64 = env("FREEFALL_FAKE_DECIDE_MS").filter(|s| !s.is_empty()).map(|s| s.parse().unwrap_or(0.0)).unwrap_or(0.0);
        Ok(FakeDecider { answers, delay_s: ms / 1000.0, calls: Mutex::new(Vec::new()) })
    }
}

impl Decider for FakeDecider {
    fn name(&self) -> String {
        "fake".into()
    }
    fn decide<'a>(&'a self, questions: &'a [Question], input: DecideInput) -> BoxFuture<'a, Result<Vec<Answer>>> {
        Box::pin(async move {
            self.calls.lock().unwrap().push(FakeCall {
                questions: questions.iter().map(|q| q.name.clone()).collect(),
                text: input.text.clone(),
                images: input.images.len(),
            });
            if self.delay_s > 0.0 {
                tokio::time::sleep(Duration::from_secs_f64(self.delay_s)).await;
            }
            let mut out = Vec::new();
            for q in questions {
                let v = self.answers.get(&q.name);
                let mut a = Answer::new(&q.name, q.kind, "fake");
                match q.kind {
                    Kind::Predicate => a.probability = Some(v.and_then(Value::as_f64).unwrap_or(0.5)),
                    Kind::Choice => {
                        a.choice = match v {
                            Some(Value::String(s)) => Some(s.clone()),
                            _ => q.options.as_ref().and_then(|o| o.first().cloned()),
                        }
                    }
                    Kind::Score => a.score = Some(v.and_then(Value::as_f64).unwrap_or(0.0)),
                }
                out.push(a);
            }
            Ok(out)
        })
    }
}
