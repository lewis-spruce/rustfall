//! Provider contract shared by every model adapter.
//!
//! A provider streams plain text. The brain parses complete command lines
//! out of that text while the model is still writing, so adapters must yield
//! text deltas as soon as they arrive and never buffer the whole reply.
//!
//! Adapter conventions:
//! - A `create(model, &Config)` constructor; use `config.api_key(vendor)` and
//!   `config.base_url(vendor)` instead of reading env vars directly.
//! - Reset the provider's `StreamTiming` at the start of every `stream()` so
//!   the brain can split transport time from inference time.
//! - Never log or return an error with the API key in the message
//!   (`Error::provider` scrubs as a backstop).
//! - Dropping the returned stream cancels the request.

use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use futures_util::Stream;

use crate::commands::PIXELS;
use crate::error::Result;
use crate::types::{Frame, Message, ToolSpec};

/// Text deltas from one model request.
pub type TextStream = Pin<Box<dyn Stream<Item = Result<String>> + Send + 'static>>;

/// Wall-clock marks (monotonic instants) for one streamed request.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StreamTiming {
    pub request_start: Instant,
    /// response headers received (transport done)
    pub headers_at: Option<Instant>,
    /// first non-empty text delta
    pub first_token_at: Option<Instant>,
    pub done_at: Option<Instant>,
    /// Uncached input tokens (Anthropic reports cached ones separately).
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    /// Input tokens served from the provider's prompt cache, when it says.
    pub cache_read_tokens: Option<i64>,
    /// Input tokens written to the prompt cache by this request.
    pub cache_write_tokens: Option<i64>,
}

impl Default for StreamTiming {
    fn default() -> Self {
        Self::new()
    }
}

impl StreamTiming {
    pub fn new() -> Self {
        StreamTiming {
            request_start: Instant::now(),
            headers_at: None,
            first_token_at: None,
            done_at: None,
            input_tokens: None,
            output_tokens: None,
            cache_read_tokens: None,
            cache_write_tokens: None,
        }
    }
    pub fn mark_headers(&mut self) {
        if self.headers_at.is_none() {
            self.headers_at = Some(Instant::now());
        }
    }
    pub fn mark_token(&mut self) {
        if self.first_token_at.is_none() {
            self.first_token_at = Some(Instant::now());
        }
    }
    pub fn mark_done(&mut self) {
        self.done_at = Some(Instant::now());
    }
}

/// Shared timing slot: the provider writes it while streaming, the brain
/// reads it.
pub type TimingCell = Arc<Mutex<StreamTiming>>;

pub fn timing_cell() -> TimingCell {
    Arc::new(Mutex::new(StreamTiming::new()))
}

/// One model request. New fields get defaults, so callers keep compiling.
#[derive(Debug, Clone)]
pub struct StreamRequest {
    pub messages: Vec<Message>,
    pub images: Vec<Frame>,
    pub tools: Vec<ToolSpec>,
    pub max_tokens: u32,
}

impl StreamRequest {
    pub fn new(messages: Vec<Message>) -> Self {
        StreamRequest { messages, images: Vec::new(), tools: Vec::new(), max_tokens: 800 }
    }
    pub fn images(mut self, images: Vec<Frame>) -> Self {
        self.images = images;
        self
    }
    pub fn max_tokens(mut self, n: u32) -> Self {
        self.max_tokens = n;
        self
    }
}

pub trait Provider: Send + Sync {
    /// "openai:gpt-6.1-terra"
    fn name(&self) -> String;
    fn supports_images(&self) -> bool {
        true
    }
    fn supports_audio_in(&self) -> bool {
        false
    }
    /// How this model writes X Y: "pixels" or "norm1000".
    fn coordinate_space(&self) -> &str {
        PIXELS
    }
    /// The timing of the current or last `stream()` call.
    fn timing(&self) -> Option<StreamTiming> {
        None
    }
    /// Yield text deltas. Errors arrive as stream items.
    fn stream(&self, req: StreamRequest) -> TextStream;
}

/// Collect a whole reply (tests, structured decider, doctor ping).
pub async fn collect(p: &dyn Provider, req: StreamRequest) -> Result<String> {
    use futures_util::StreamExt;
    let mut s = p.stream(req);
    let mut out = String::new();
    while let Some(chunk) = s.next().await {
        out.push_str(&chunk?);
    }
    Ok(out)
}
