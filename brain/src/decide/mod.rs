//! Decider registry.
//!
//! Specs:
//!   local                          offline heuristics (default, no network)
//!   openai:gpt-6-luna              OpenAI Decisions API
//!   structured:<provider spec>     JSON answers from any provider
//!   jev[:<model>]                  TypeSafe Jev (optional)
//!   jev:openrouter:<model>         Jev through OpenRouter's Decisions API

pub mod base;
pub mod fake;
pub mod jev;
pub mod local;
pub mod openai_decisions;
pub mod structured;

use std::sync::Arc;

pub use base::{Answer, DecideInput, Decider, Kind, Question};

use crate::config::{Config, split_spec};
use crate::error::{Error, Result};
use crate::providers::get_provider;
use crate::pyfmt::py_repr;

pub const DECIDERS: &[(&str, &str)] = &[
    ("local", "local"),
    ("heuristic", "local"),
    ("none", "local"),
    ("fake", "fake"),
    ("openai", "openai_decisions"),
    ("openai-decisions", "openai_decisions"),
    ("decisions", "openai_decisions"),
    ("structured", "structured"),
    ("jev", "jev"),
    ("typesafe", "jev"),
];

pub fn get_decider(spec: &str, config: &Config) -> Result<Arc<dyn Decider>> {
    let (kind, rest) = split_spec(spec);
    let Some((_, module)) = DECIDERS.iter().find(|(k, _)| *k == kind) else {
        let mut known: Vec<&str> = DECIDERS.iter().map(|(k, _)| *k).collect();
        known.sort();
        return Err(Error::value(format!("unknown decider {}; known: {}", py_repr(&kind), known.join(", "))));
    };
    Ok(match *module {
        "local" => Arc::new(local::LocalDecider),
        "fake" => Arc::new(fake::FakeDecider::from_env(&|k| config.env.var(k))?),
        "openai_decisions" => Arc::new(openai_decisions::create(&rest, config)?),
        "structured" => Arc::new(structured::StructuredDecider::new(get_provider(&rest, config)?)),
        _ => Arc::new(jev::create(&rest, config)?),
    })
}
