//! Shared types for always-on live sessions.
//!
//! A live backend is one persistent realtime session with a multimodal
//! model: mic audio and screen frames go in continuously, and events come
//! out (user and agent transcripts, agent audio, function calls, barge-in,
//! usage). `LiveAgent` (agent.rs) turns function calls into command lines.

use std::pin::Pin;

use futures_util::Stream;
use futures_util::future::BoxFuture;
use serde_json::{Map, Value};

use crate::error::Result;
use crate::types::{Frame, ToolSpec};

/// $ per 1M tokens (paid tier, 2026-12-14): in_text, in_audio, in_image,
/// out_text, out_audio.
pub const PRICES: &[(&str, [f64; 5])] = &[
    ("gemini-4-live", [0.75, 3.00, 1.00, 4.50, 12.00]),
    ("gpt-realtime-2.1", [4.00, 32.00, 5.00, 24.00, 64.00]),
    ("gpt-realtime-2.1-mini", [0.60, 10.00, 0.80, 2.40, 20.00]),
    (
        "qwen3.8-omni-flash-realtime",
        [0.23, 0.93, 0.23, 0.70, 1.87],
    ),
    // planner and helper models
    ("gemini-3.5-flash-lite", [0.30, 0.30, 0.30, 2.50, 2.50]),
    ("gemini-3.1-flash-lite", [0.25, 0.50, 0.25, 1.50, 1.50]),
    ("gpt-6-luna", [0.10, 0.10, 0.10, 0.50, 0.50]),
];
/// OpenAI Decisions API, output free.
pub const DECISIONS_PER_M_INPUT: f64 = 0.10;
pub const STT_PER_MIN: &[(&str, f64)] = &[
    ("gpt-4o-mini-transcribe", 0.003),
    ("gpt-4o-transcribe", 0.006),
];

pub fn prices(model: &str) -> Option<[f64; 5]> {
    PRICES.iter().find(|(m, _)| *m == model).map(|(_, p)| *p)
}

/// Token counts by modality, summed over a session.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Usage {
    pub in_text: i64,
    pub in_audio: i64,
    pub in_image: i64,
    pub out_text: i64,
    pub out_audio: i64,
}

impl Usage {
    fn arr(&self) -> [i64; 5] {
        [
            self.in_text,
            self.in_audio,
            self.in_image,
            self.out_text,
            self.out_audio,
        ]
    }
    pub fn add(&mut self, o: &Usage) {
        self.in_text += o.in_text;
        self.in_audio += o.in_audio;
        self.in_image += o.in_image;
        self.out_text += o.out_text;
        self.out_audio += o.out_audio;
    }
    pub fn cost(&self, model: &str) -> f64 {
        let Some(p) = prices(model) else { return 0.0 };
        self.arr()
            .iter()
            .zip(p)
            .map(|(n, price)| *n as f64 * price)
            .sum::<f64>()
            / 1e6
    }
    pub fn total(&self) -> i64 {
        self.arr().iter().sum()
    }
    pub fn to_json(&self) -> Value {
        serde_json::json!({
            "in_text": self.in_text, "in_audio": self.in_audio, "in_image": self.in_image,
            "out_text": self.out_text, "out_audio": self.out_audio,
        })
    }
}

/// One thing that happened in the live session.
///
/// kind: transcript_in | transcript_out | audio_out | tool_call | interrupted |
/// activity | turn_complete | usage | error | closed
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LiveEvent {
    pub kind: String,
    pub text: String,
    pub is_final: bool,
    pub call_id: String,
    pub name: String,
    pub args: Map<String, Value>,
    pub audio: Vec<u8>,
    pub active: bool,
    pub usage: Option<Usage>,
}

impl LiveEvent {
    pub fn new(kind: &str) -> Self {
        LiveEvent {
            kind: kind.into(),
            ..Default::default()
        }
    }
    pub fn text(kind: &str, text: impl Into<String>) -> Self {
        LiveEvent {
            kind: kind.into(),
            text: text.into(),
            ..Default::default()
        }
    }
    pub fn tool_call(
        call_id: impl Into<String>,
        name: impl Into<String>,
        args: Map<String, Value>,
    ) -> Self {
        LiveEvent {
            kind: "tool_call".into(),
            call_id: call_id.into(),
            name: name.into(),
            args,
            ..Default::default()
        }
    }
    pub fn activity(active: bool) -> Self {
        LiveEvent {
            kind: "activity".into(),
            active,
            ..Default::default()
        }
    }
    pub fn usage(u: Usage) -> Self {
        LiveEvent {
            kind: "usage".into(),
            usage: Some(u),
            ..Default::default()
        }
    }
}

pub type EventStream<'a> = Pin<Box<dyn Stream<Item = LiveEvent> + Send + 'a>>;

/// One persistent realtime session. Methods take `&self` so audio, frames
/// and tool results can be sent while `events()` is being read.
pub trait LiveBackend: Send + Sync {
    /// "gemini-live:gemini-4-live"
    fn name(&self) -> String;
    fn model(&self) -> String;
    /// frames per second the provider accepts
    fn max_fps(&self) -> f64;
    /// PCM16 sample rate the provider wants (we resample if needed)
    fn audio_rate(&self) -> u32;
    /// each image is a separate, costly item: send changed regions
    fn prefers_crops(&self) -> bool;
    /// seconds since the last message was sent (keep-alive)
    fn idle_s(&self) -> f64 {
        0.0
    }
    fn frames_sent(&self) -> u64;
    fn reconnects(&self) -> u64 {
        0
    }
    fn connect<'a>(&'a self, system: &'a str, tools: &'a [ToolSpec]) -> BoxFuture<'a, Result<()>>;
    fn send_audio<'a>(&'a self, pcm: &'a [u8], rate: u32) -> BoxFuture<'a, Result<()>>;
    fn send_frame<'a>(&'a self, frame: &'a Frame, note: &'a str) -> BoxFuture<'a, Result<bool>>;
    fn send_text<'a>(&'a self, text: &'a str) -> BoxFuture<'a, Result<()>>;
    fn send_tool_result<'a>(
        &'a self,
        call_id: &'a str,
        name: &'a str,
        result: Value,
    ) -> BoxFuture<'a, Result<()>>;
    fn events(&self) -> EventStream<'_>;
    fn close(&self) -> BoxFuture<'_, ()>;
}

/// Linear resample of mono PCM16LE. Cheap and good enough for speech.
pub fn resample_pcm16(pcm: &[u8], src: u32, dst: u32) -> Vec<u8> {
    if src == dst || pcm.is_empty() {
        return pcm.to_vec();
    }
    let a: Vec<i16> = pcm
        .chunks_exact(2)
        .map(|c| i16::from_le_bytes([c[0], c[1]]))
        .collect();
    let n = a.len();
    let m = ((n as f64 * dst as f64 / src as f64) as usize).max(1);
    let ratio = src as f64 / dst as f64;
    let mut out = Vec::with_capacity(m * 2);
    for i in 0..m {
        let x = i as f64 * ratio;
        let j = x as usize;
        let f = x - j as f64;
        let s0 = if j < n {
            a[j]
        } else {
            a.last().copied().unwrap_or(0)
        } as f64;
        let s1 = if j + 1 < n { a[j + 1] as f64 } else { s0 };
        out.extend_from_slice(&((s0 + (s1 - s0) * f) as i16).to_le_bytes());
    }
    out
}
