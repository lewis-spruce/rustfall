//! Live mode: one always-on realtime session (voice + screen) that acts
//! through rustfall line commands (tools act/find/check/say/task).

pub mod agent;
pub mod base;
pub mod fake;
pub mod gemini;
pub mod openai;
pub mod resolve;

use std::sync::Arc;

pub use agent::{LiveAgent, LiveFrames, LiveHost, live_prompt, tools};
pub use base::{LiveBackend, LiveEvent, PRICES, Usage};
pub use resolve::{Found, ProviderGrounder, Resolver, match_ax};

use crate::config::{Config, split_spec};
use crate::error::{Error, Result};
use crate::pyfmt::py_repr;

pub const DEFAULT_LIVE: &str = "gemini-live:gemini-4-live";

/// live vendor alias -> backend module
pub const LIVE_VENDORS: &[(&str, &str)] = &[
    ("gemini-live", "gemini"),
    ("gemini", "gemini"),
    ("openai-realtime", "openai"),
    ("realtime", "openai"),
    ("openai", "openai"),
    ("qwen", "qwen"),
    ("qwen-omni", "qwen"),
    ("dashscope", "qwen"),
    ("fake", "fake"),
];

pub fn make_backend(spec: Option<&str>, config: &Config) -> Result<Arc<dyn LiveBackend>> {
    let (vendor, model) = split_spec(spec.filter(|s| !s.is_empty()).unwrap_or(DEFAULT_LIVE));
    let Some((_, module)) = LIVE_VENDORS.iter().find(|(v, _)| *v == vendor) else {
        let mut known: Vec<&str> = LIVE_VENDORS.iter().map(|(v, _)| *v).collect();
        known.sort();
        return Err(Error::value(format!(
            "unknown live provider {}; known: {}",
            py_repr(&vendor),
            known.join(", ")
        )));
    };
    Ok(match *module {
        "gemini" => Arc::new(gemini::create(&model, config)?),
        "openai" => Arc::new(openai::create(&model, config)?),
        "qwen" => Arc::new(openai::create_qwen(&model, config)?),
        _ => Arc::new(fake::create(&model)),
    })
}
