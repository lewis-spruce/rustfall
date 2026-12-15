//! Scripted live backend for tests and offline benches (no network).
//!
//! It behaves like a realtime model from the outside: it listens to the audio
//! it is sent (energy VAD), and when an utterance ends (`silence_ms` of quiet
//! after speech) it waits `think_s` and calls the next scripted tool.
//! Everything around it is real: audio path, frame pacing, tools, resolver,
//! safety gate. Use it to measure Freefall's own overhead.
//!
//! Spec: `fake:fixture` (the FixtureApp request: search for Jev, then open
//! the second result) or `fake:<anything>` with a script passed in code.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use futures_util::future::BoxFuture;
use serde_json::{Map, Value, json};
use tokio::sync::mpsc;

use super::agent::{VOICED_THRESHOLD, voiced};
use super::base::{EventStream, LiveBackend, LiveEvent, Usage};
use crate::error::Result;
use crate::types::{Frame, ToolSpec};

/// One utterance's tool calls: (name, args).
pub type Script = Vec<Vec<(String, Map<String, Value>)>>;

pub fn fixture_script() -> Script {
    let obj = |v: Value| v.as_object().cloned().unwrap_or_default();
    vec![
        vec![(
            "act".into(),
            obj(json!({"lines": ["click @\"search field\"", "type \"Jev\"", "press enter"]})),
        )],
        vec![
            (
                "act".into(),
                obj(json!({"lines": ["click @\"second result\""]})),
            ),
            (
                "check".into(),
                obj(json!({"question": "Is the second result opened?"})),
            ),
        ],
    ]
}

#[derive(Default)]
struct Vad {
    speaking: bool,
    quiet_s: f64,
    utterance: usize,
}

pub struct FakeLiveBackend {
    pub model: String,
    pub script: Script,
    pub silence_s: f64,
    pub think_s: f64,
    pub results: Mutex<Vec<(String, Value)>>,
    pub system: Mutex<String>,
    pub tools: Mutex<Vec<String>>,
    tx: mpsc::UnboundedSender<LiveEvent>,
    rx: tokio::sync::Mutex<mpsc::UnboundedReceiver<LiveEvent>>,
    vad: Mutex<Vad>,
    calls: std::sync::Arc<AtomicU64>,
    frames: AtomicU64,
}

impl FakeLiveBackend {
    pub fn new(model: &str, script: Option<Script>, silence_ms: u64, think_s: f64) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        FakeLiveBackend {
            model: if model.is_empty() {
                "fixture".into()
            } else {
                model.into()
            },
            script: script.unwrap_or_else(fixture_script),
            silence_s: silence_ms as f64 / 1000.0,
            think_s,
            results: Mutex::new(Vec::new()),
            system: Mutex::new(String::new()),
            tools: Mutex::new(Vec::new()),
            tx,
            rx: tokio::sync::Mutex::new(rx),
            vad: Mutex::new(Vad::default()),
            calls: Default::default(),
            frames: AtomicU64::new(0),
        }
    }

    pub fn results(&self) -> Vec<(String, Value)> {
        self.results.lock().unwrap().clone()
    }
}

impl LiveBackend for FakeLiveBackend {
    fn name(&self) -> String {
        format!("fake:{}", self.model)
    }
    fn model(&self) -> String {
        self.model.clone()
    }
    fn max_fps(&self) -> f64 {
        1.0
    }
    fn audio_rate(&self) -> u32 {
        24_000
    }
    fn prefers_crops(&self) -> bool {
        false
    }
    fn frames_sent(&self) -> u64 {
        self.frames.load(Ordering::SeqCst)
    }
    fn connect<'a>(&'a self, system: &'a str, tools: &'a [ToolSpec]) -> BoxFuture<'a, Result<()>> {
        *self.system.lock().unwrap() = system.into();
        *self.tools.lock().unwrap() = tools.iter().map(|t| t.name.clone()).collect();
        Box::pin(async { Ok(()) })
    }
    fn send_audio<'a>(&'a self, pcm: &'a [u8], rate: u32) -> BoxFuture<'a, Result<()>> {
        let dur = pcm.len() as f64 / 2.0 / rate as f64;
        let mut v = self.vad.lock().unwrap();
        if voiced(pcm, VOICED_THRESHOLD) {
            if !v.speaking {
                v.speaking = true;
                let _ = self.tx.send(LiveEvent::activity(true));
            }
            v.quiet_s = 0.0;
        } else if v.speaking {
            v.quiet_s += dur;
            if v.quiet_s >= self.silence_s {
                v.speaking = false;
                let _ = self.tx.send(LiveEvent::activity(false));
                let mut e =
                    LiveEvent::text("transcript_in", format!("(utterance {})", v.utterance + 1));
                e.is_final = true;
                let _ = self.tx.send(e);
                if let Some(calls) = self.script.get(v.utterance).cloned() {
                    let (tx, think, counter) = (self.tx.clone(), self.think_s, self.calls.clone());
                    tokio::spawn(async move {
                        if think > 0.0 {
                            tokio::time::sleep(Duration::from_secs_f64(think)).await;
                        }
                        for (name, args) in calls {
                            let n = counter.fetch_add(1, Ordering::SeqCst) + 1;
                            let _ = tx.send(LiveEvent::tool_call(format!("call_{n}"), name, args));
                        }
                        let _ = tx.send(LiveEvent::new("turn_complete"));
                    });
                }
                v.utterance += 1;
            }
        }
        Box::pin(async { Ok(()) })
    }
    fn send_frame<'a>(&'a self, _frame: &'a Frame, _note: &'a str) -> BoxFuture<'a, Result<bool>> {
        self.frames.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Ok(true) })
    }
    fn send_text<'a>(&'a self, _text: &'a str) -> BoxFuture<'a, Result<()>> {
        let _ = self.tx.send(LiveEvent::text("transcript_out", "ok"));
        let _ = self.tx.send(LiveEvent::new("turn_complete"));
        Box::pin(async { Ok(()) })
    }
    fn send_tool_result<'a>(
        &'a self,
        _call_id: &'a str,
        name: &'a str,
        result: Value,
    ) -> BoxFuture<'a, Result<()>> {
        self.results
            .lock()
            .unwrap()
            .push((name.to_string(), result));
        let _ = self.tx.send(LiveEvent::usage(Usage::default()));
        Box::pin(async { Ok(()) })
    }
    fn events(&self) -> EventStream<'_> {
        Box::pin(async_stream::stream! {
            let mut rx = self.rx.lock().await;
            while let Some(ev) = rx.recv().await {
                let closed = ev.kind == "closed";
                yield ev;
                if closed {
                    return;
                }
            }
        })
    }
    fn close(&self) -> BoxFuture<'_, ()> {
        let _ = self.tx.send(LiveEvent::new("closed"));
        Box::pin(async {})
    }
}

pub fn create(model: &str) -> FakeLiveBackend {
    FakeLiveBackend::new(model, None, 300, 0.0)
}
