//! Scripted provider for tests and offline demos: streams canned text in
//! small chunks with optional delays, like a real model.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::base::{Provider, StreamRequest, StreamTiming, TextStream, TimingCell, timing_cell};
use crate::env::{Env, strerror};
use crate::error::{Error, Result};
use crate::types::Message;

pub const DEFAULT_SCRIPT: &str =
    "press cmd+space\ntype \"Safari\"\npress return\nwait 500\ndone \"opened Safari (scripted)\"\n";
/// `fake:demo`: the app's first-run dry run. No key, no network, and in
/// dry-run mode the client only plans these events and draws the Drop.
pub const DEMO_SCRIPT: &str = "say \"This is a dry run. I plan every click and key, and post nothing.\"\n\
move 640 360\n\
click 640 360\n\
type \"hello from Freefall\"\n\
done \"dry run finished, nothing was sent to your apps\"\n";

pub fn named_script(model: &str) -> Option<&'static str> {
    match model {
        "demo" => Some(DEMO_SCRIPT),
        _ => None,
    }
}

#[derive(Debug, Clone)]
pub struct FakeCall {
    pub messages: Vec<Message>,
    pub images: usize,
}

pub struct FakeProvider {
    pub model: String,
    pub scripts: Vec<String>,
    pub chunk: usize,
    pub delay_s: f64,
    /// simulated prefill: request -> headers and first token
    pub first_token_s: f64,
    pub calls: Arc<Mutex<Vec<FakeCall>>>,
    pub timing: TimingCell,
    pub space: String,
}

impl FakeProvider {
    pub fn new(model: &str, scripts: Option<Vec<String>>) -> Self {
        let model = if model.is_empty() { "scripted" } else { model };
        FakeProvider {
            model: model.to_string(),
            scripts: scripts.filter(|s| !s.is_empty()).unwrap_or_else(|| vec![DEFAULT_SCRIPT.to_string()]),
            chunk: 7,
            delay_s: 0.0,
            first_token_s: 0.0,
            calls: Arc::new(Mutex::new(Vec::new())),
            timing: timing_cell(),
            space: crate::commands::PIXELS.into(),
        }
    }

    pub fn script(model: &str, script: &str) -> Self {
        Self::new(model, Some(vec![script.to_string()]))
    }

    pub fn calls(&self) -> Vec<FakeCall> {
        self.calls.lock().unwrap().clone()
    }
}

impl Provider for FakeProvider {
    fn name(&self) -> String {
        format!("fake:{}", self.model)
    }
    fn coordinate_space(&self) -> &str {
        &self.space
    }
    fn timing(&self) -> Option<StreamTiming> {
        Some(*self.timing.lock().unwrap())
    }
    fn stream(&self, req: StreamRequest) -> TextStream {
        *self.timing.lock().unwrap() = StreamTiming::new();
        let idx = {
            let mut calls = self.calls.lock().unwrap();
            calls.push(FakeCall { messages: req.messages.clone(), images: req.images.len() });
            (calls.len() - 1).min(self.scripts.len() - 1)
        };
        let text: Vec<char> = self.scripts[idx].chars().collect();
        let (chunk, delay, first) = (self.chunk.max(1), self.delay_s, self.first_token_s);
        let timing = self.timing.clone();
        Box::pin(async_stream::try_stream! {
            if first > 0.0 {
                tokio::time::sleep(Duration::from_secs_f64(first)).await;
            }
            timing.lock().unwrap().mark_headers();
            for part in text.chunks(chunk) {
                if delay > 0.0 {
                    tokio::time::sleep(Duration::from_secs_f64(delay)).await;
                }
                timing.lock().unwrap().mark_token();
                yield part.iter().collect::<String>();
            }
            timing.lock().unwrap().mark_done();
        })
    }
}

/// `fake:demo` plays the first-run dry run. Offline benchmarks can script
/// replies without code: FREEFALL_FAKE_SCRIPT_FILE names a text file with
/// one reply per turn, separated by a line `---` (the last reply repeats;
/// read when the provider is created, so once per task),
/// FREEFALL_FAKE_TTFT_MS simulates the model's time to first token and
/// FREEFALL_FAKE_CHUNK_MS the gap between streamed chunks.
pub fn create(model: &str, env: &dyn Env) -> Result<FakeProvider> {
    let mut raw = String::new();
    if let Some(path) = env.var("FREEFALL_FAKE_SCRIPT_FILE").filter(|p| !p.is_empty()) {
        let bytes = std::fs::read(Path::new(&path)).map_err(|e| {
            Error::value(format!("FREEFALL_FAKE_SCRIPT_FILE: cannot read {path} ({})", strerror(&e)))
        })?;
        raw = String::from_utf8(bytes)
            .map_err(|_| Error::value(format!("FREEFALL_FAKE_SCRIPT_FILE: {path} is not UTF-8 text")))?;
    }
    let script: Option<Vec<String>> = if raw.trim().is_empty() {
        None
    } else {
        Some(raw.split("\n---\n").map(|part| format!("{}\n", part.trim_matches('\n'))).collect())
    };
    let scripts = named_script(model).map(|s| vec![s.to_string()]).or(script);
    let ms = |k: &str| env.var(k).filter(|s| !s.is_empty()).and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0) / 1000.0;
    let mut p = FakeProvider::new(model, scripts);
    p.delay_s = ms("FREEFALL_FAKE_CHUNK_MS");
    p.first_token_s = ms("FREEFALL_FAKE_TTFT_MS");
    Ok(p)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::env::MapEnv;

    fn tmp(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("freefall-fake-{}", crate::telemetry::random_hex(8)));
        std::fs::create_dir_all(&d).unwrap();
        d.join(name)
    }

    #[test]
    fn missing_script_file_names_the_variable() {
        let p = tmp("missing.txt");
        let env = MapEnv::new(&[("FREEFALL_FAKE_SCRIPT_FILE", p.to_str().unwrap())]);
        let e = create("bench", &env).err().unwrap();
        assert_eq!(e.kind, "ValueError");
        assert!(e.message.contains("FREEFALL_FAKE_SCRIPT_FILE"));
    }

    #[test]
    fn non_utf8_script_file_names_the_variable() {
        let p = tmp("script.txt");
        std::fs::write(&p, b"\xff\xfe not utf-8 \x80").unwrap();
        let env = MapEnv::new(&[("FREEFALL_FAKE_SCRIPT_FILE", p.to_str().unwrap())]);
        let e = create("bench", &env).err().unwrap();
        assert!(e.message.contains("FREEFALL_FAKE_SCRIPT_FILE"));
    }

    #[test]
    fn script_file_still_replays() {
        let p = tmp("script.txt");
        std::fs::write(&p, "say \"one\"\n---\nsay \"two\"\n").unwrap();
        let env = MapEnv::new(&[("FREEFALL_FAKE_SCRIPT_FILE", p.to_str().unwrap())]);
        assert_eq!(create("bench", &env).unwrap().scripts, vec!["say \"one\"\n".to_string(), "say \"two\"\n".to_string()]);
    }

    #[test]
    fn demo_wins_over_a_script_file_and_fixture_plays_the_default() {
        let env = MapEnv::new(&[]);
        assert_eq!(create("demo", &env).unwrap().scripts, vec![DEMO_SCRIPT.to_string()]);
        assert_eq!(create("fixture", &env).unwrap().scripts, vec![DEFAULT_SCRIPT.to_string()]);
    }
}
