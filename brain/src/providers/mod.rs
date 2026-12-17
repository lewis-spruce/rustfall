//! Provider registry: "vendor:model" -> Provider instance.
//!
//! Vendors that are listed but not built into this binary yet (the realtime,
//! live, computer-use and ChatGPT adapters) fail with "not available in this
//! build", so a later adapter only adds a match arm in `get_provider`.

pub mod anthropic;
pub mod base;
pub mod chatgpt;
pub mod fake;
pub mod gemini;
pub mod gemini_computer_use;
pub mod gemini_live;
pub mod http;
pub mod openai_compatible;
pub mod openai_realtime;
pub mod openai_responses;
pub mod ws;

use std::sync::Arc;

pub use base::{Provider, StreamRequest, StreamTiming, TextStream};

use crate::config::{Config, split_spec};
use crate::error::{Error, Result};
use crate::pyfmt::py_repr;

/// vendor alias -> adapter module
pub const VENDORS: &[(&str, &str)] = &[
    ("openai", "openai_responses"),
    ("openai-responses", "openai_responses"),
    ("openai-realtime", "openai_realtime"),
    ("realtime", "openai_realtime"),
    ("anthropic", "anthropic"),
    ("claude", "anthropic"),
    ("gemini", "gemini"),
    ("google", "gemini"),
    ("gemini-live", "gemini_live"),
    ("gemini-computer-use", "gemini_computer_use"),
    ("openrouter", "openrouter"),
    ("openai-compatible", "openai_compatible"),
    ("ollama", "openai_compatible"),
    ("lmstudio", "openai_compatible"),
    ("vllm", "openai_compatible"),
    ("chatgpt", "chatgpt"),
    ("codex", "chatgpt"),
    ("fake", "fake"),
];

pub fn vendor_module(vendor: &str) -> Option<&'static str> {
    VENDORS.iter().find(|(v, _)| *v == vendor).map(|(_, m)| *m)
}

pub fn get_provider(spec: &str, config: &Config) -> Result<Arc<dyn Provider>> {
    let (vendor, model) = split_spec(spec);
    // A realtime model under plain `openai:` (as Settings' custom model
    // gives it) speaks the Realtime WebSocket, not Responses (a 404 there).
    let realtime = vendor == "openai" && model.starts_with("gpt-realtime");
    let Some(module) = (if realtime { Some("openai_realtime") } else { vendor_module(&vendor) }) else {
        let mut known: Vec<&str> = VENDORS.iter().map(|(v, _)| *v).collect();
        known.sort();
        return Err(Error::value(format!("unknown provider vendor {}; known: {}", py_repr(&vendor), known.join(", "))));
    };
    // chatgpt: = Codex's default model
    if model.is_empty() && !matches!(vendor.as_str(), "fake" | "chatgpt" | "codex") {
        return Err(Error::value(format!("provider spec {} needs a model, e.g. {vendor}:<model>", py_repr(spec))));
    }
    Ok(match module {
        "fake" => Arc::new(fake::create(&model, config.env.as_ref())?),
        "openai_responses" => Arc::new(openai_responses::create(&model, config)?),
        "anthropic" => Arc::new(anthropic::create(&model, config)?),
        "gemini" => Arc::new(gemini::create(&model, config)?),
        "openrouter" => Arc::new(openai_compatible::create_openrouter(&model, config)?),
        "openai_compatible" => Arc::new(openai_compatible::create(&model, config, &vendor)?),
        "chatgpt" => Arc::new(chatgpt::create(&model, config)?),
        "gemini_computer_use" => Arc::new(gemini_computer_use::create(&model, config)?),
        "gemini_live" => Arc::new(gemini_live::create(&model, config)?),
        "openai_realtime" => Arc::new(openai_realtime::create(&model, config)?),
        other => {
            return Err(Error::value(format!("provider {} is not available in this build ({other})", py_repr(&vendor))));
        }
    })
}
