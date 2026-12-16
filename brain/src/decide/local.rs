//! Offline heuristic decider. No network, instant, deliberately conservative.
//! The fallback when no decider key is configured, and inside the safety gate
//! when a remote decider times out.

use std::collections::HashSet;
use std::sync::LazyLock;
use std::time::Instant;

use futures_util::future::BoxFuture;
use regex::Regex;

use super::base::{Answer, DecideInput, Decider, Kind, Question};
use crate::error::Result;
use crate::safety::names;

/// Irreversible, high-risk actions only: sending, deleting, paying, credentials.
static RISKY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(send|sent|reply|forward|publish|post|tweet|delete|remove|erase|trash|empty\s+trash|permanently|uninstall|format|rm\s+-rf|drop\s+table|buy|purchase|pay|payment|checkout|place\s+order|order\s+now|transfer|wire|password|passcode|credentials?)\b",
    )
    .unwrap()
});
static MILD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b(save|download|install|accept|allow|share|invite|reply|forward|close|quit)\b").unwrap());
static IMPERATIVE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(open|search|click|go to|find|show|type|scroll|close|play|send|write|move|start|stop|can you|could you|please|help me|let'?s|rustfall)\b").unwrap()
});
static WORD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\w+").unwrap());

/// 0 .. levels-1. The caller passes the action and its target element's
/// text; a task that says "send" is only scored where the caller leaves it in.
/// Risk words are also read in other languages and through lookalike letters
/// (see `safety::names`), which only ever adds confirmations.
pub fn risk_level(text: &str, levels: i64) -> f64 {
    let top = levels - 1;
    if RISKY.is_match(text) || names::risky(text) {
        return top as f64;
    }
    if MILD.is_match(text) {
        return 1.max(top.div_euclid(2)) as f64;
    }
    0.0
}

fn words(s: &str) -> HashSet<String> {
    WORD.find_iter(&s.to_lowercase()).map(|m| m.as_str().to_string()).collect()
}

#[derive(Debug, Default, Clone, Copy)]
pub struct LocalDecider;

impl LocalDecider {
    pub fn answer(&self, questions: &[Question], text: &str) -> Vec<Answer> {
        let start = Instant::now();
        let mut out = Vec::new();
        for q in questions {
            let mut a = Answer::new(&q.name, q.kind, "local");
            match q.kind {
                Kind::Predicate => {
                    a.probability = Some(match q.name.as_str() {
                        "addressed_to_agent" => {
                            if IMPERATIVE.is_match(text) {
                                0.85
                            } else {
                                0.3
                            }
                        }
                        "needs_replan" => 0.1,
                        _ => 0.5,
                    });
                }
                Kind::Choice => {
                    let opts = q.options.clone().unwrap_or_default();
                    let w = words(text);
                    let scores: Vec<f64> = opts.iter().map(|o| words(o).intersection(&w).count() as f64 + 0.01).collect();
                    let total: f64 = scores.iter().sum();
                    let total = if total == 0.0 { 1.0 } else { total };
                    let mut probs: Vec<(String, f64)> = Vec::new();
                    for (o, s) in opts.iter().zip(&scores) {
                        if let Some(slot) = probs.iter_mut().find(|(k, _)| k == o) {
                            slot.1 = s / total;
                        } else {
                            probs.push((o.clone(), s / total));
                        }
                    }
                    let mut best: Option<(String, f64)> = None;
                    for (k, v) in &probs {
                        if best.as_ref().is_none_or(|(_, bv)| v > bv) {
                            best = Some((k.clone(), *v));
                        }
                    }
                    a.choice = best.map(|b| b.0);
                    a.probabilities = Some(probs);
                }
                Kind::Score => {
                    a.score = Some(risk_level(text, q.levels.unwrap_or(5)));
                }
            }
            a.latency_ms = start.elapsed().as_secs_f64() * 1000.0;
            out.push(a);
        }
        out
    }
}

impl Decider for LocalDecider {
    fn name(&self) -> String {
        "local".into()
    }
    fn decide<'a>(&'a self, questions: &'a [Question], input: DecideInput) -> BoxFuture<'a, Result<Vec<Answer>>> {
        Box::pin(async move { Ok(self.answer(questions, &input.text)) })
    }
}
