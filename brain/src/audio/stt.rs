//! Pluggable speech-to-text. Specs:
//!
//!   openai:<model>      OpenAI /v1/audio/transcriptions (e.g. gpt-4o-mini-transcribe)
//!   groq:<model>        any OpenAI-compatible transcription endpoint via base_urls
//!   gemini:<model>      Google Gemini generateContent with inline WAV audio
//!   fake:<text>         returns fixed text (tests)

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use base64::Engine as _;
use futures_util::future::BoxFuture;
use serde_json::{Value, json};

use super::sources::pcm_to_wav;
use crate::config::{Config, split_spec};
use crate::error::{Error, Result};
use crate::providers::http::{HttpRequest, Transport, default_transport, safe_error_text};
use crate::pyfmt::{py_repr, take_chars};

const TIMEOUT: Duration = Duration::from_secs(30);

pub trait Stt: Send + Sync {
    fn name(&self) -> String;
    fn transcribe<'a>(&'a self, pcm: &'a [u8], rate: u32) -> BoxFuture<'a, Result<String>>;
}

fn transport(t: &Option<Arc<dyn Transport>>) -> Result<Arc<dyn Transport>> {
    match t {
        Some(t) => Ok(t.clone()),
        None => default_transport(),
    }
}

async fn send(t: Arc<dyn Transport>, req: HttpRequest) -> Result<(u16, Vec<u8>)> {
    let resp = t.send(req).await?;
    let status = resp.status;
    Ok((status, resp.bytes().await?))
}

fn json_body(body: &[u8]) -> Result<Value> {
    serde_json::from_slice(body).map_err(|e| Error::new("JSONDecodeError", e.to_string()))
}

pub struct OpenAITranscription {
    pub model: String,
    vendor: String,
    key: Option<String>,
    pub base_url: String,
    pub transport: Option<Arc<dyn Transport>>,
}

impl OpenAITranscription {
    pub fn new(model: &str, key: Option<String>, base_url: &str, vendor: &str) -> Self {
        OpenAITranscription {
            model: model.into(),
            vendor: vendor.into(),
            key,
            base_url: base_url.into(),
            transport: None,
        }
    }
}

/// A multipart/form-data body: text fields, then one file.
fn multipart(boundary: &str, fields: &[(&str, &str)], file: (&str, &str, &str, &[u8])) -> Vec<u8> {
    let mut out = Vec::new();
    for (k, v) in fields {
        out.extend_from_slice(
            format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{k}\"\r\n\r\n{v}\r\n")
                .as_bytes(),
        );
    }
    let (name, filename, mime, data) = file;
    out.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"; filename=\"{filename}\"\r\nContent-Type: {mime}\r\n\r\n"
        )
        .as_bytes(),
    );
    out.extend_from_slice(data);
    out.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    out
}

impl Stt for OpenAITranscription {
    fn name(&self) -> String {
        format!("{}:{}", self.vendor, self.model)
    }
    fn transcribe<'a>(&'a self, pcm: &'a [u8], rate: u32) -> BoxFuture<'a, Result<String>> {
        Box::pin(async move {
            let key = self
                .key
                .clone()
                .ok_or_else(|| Error::runtime(format!("no API key for STT {}", self.name())))?;
            let boundary = format!("rustfall-{}", crate::telemetry::random_hex(16));
            let body = multipart(
                &boundary,
                &[("model", &self.model), ("response_format", "json")],
                ("file", "audio.wav", "audio/wav", &pcm_to_wav(pcm, rate)),
            );
            let req = HttpRequest {
                method: "POST",
                url: format!("{}/audio/transcriptions", self.base_url),
                headers: vec![
                    ("authorization".into(), format!("Bearer {key}")),
                    (
                        "content-type".into(),
                        format!("multipart/form-data; boundary={boundary}"),
                    ),
                ],
                body,
                timeout: Some(TIMEOUT),
            };
            let (status, body) = send(transport(&self.transport)?, req).await?;
            if status >= 400 {
                let text = crate::redact::redact(&String::from_utf8_lossy(&body));
                return Err(Error::runtime(format!(
                    "STT HTTP {status}: {}",
                    take_chars(&text, 200)
                )));
            }
            let data = json_body(&body)?;
            Ok(data
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string())
        })
    }
}

pub struct GeminiTranscription {
    pub model: String,
    key: Option<String>,
    pub base_url: String,
    pub transport: Option<Arc<dyn Transport>>,
}

const GEMINI_PROMPT: &str = "Transcribe this audio verbatim. Return only the spoken words, or an empty string if there is no speech.";

impl GeminiTranscription {
    pub fn new(model: &str, key: Option<String>, base_url: &str) -> Self {
        let model = if model.is_empty() {
            "gemini-3.5-flash-lite"
        } else {
            model
        };
        GeminiTranscription {
            model: model.strip_prefix("models/").unwrap_or(model).to_string(),
            key,
            base_url: base_url.into(),
            transport: None,
        }
    }
}

impl Stt for GeminiTranscription {
    fn name(&self) -> String {
        format!("gemini:{}", self.model)
    }
    fn transcribe<'a>(&'a self, pcm: &'a [u8], rate: u32) -> BoxFuture<'a, Result<String>> {
        Box::pin(async move {
            let key = self
                .key
                .clone()
                .ok_or_else(|| Error::runtime(format!("no API key for STT {}", self.name())))?;
            let audio = base64::engine::general_purpose::STANDARD.encode(pcm_to_wav(pcm, rate));
            let payload = json!({
                "contents": [{
                    "role": "user",
                    "parts": [
                        {"inline_data": {"mime_type": "audio/wav", "data": audio}},
                        {"text": GEMINI_PROMPT},
                    ],
                }],
                "generationConfig": {"temperature": 0.0, "maxOutputTokens": 256},
            });
            let req = HttpRequest {
                method: "POST",
                url: format!("{}/models/{}:generateContent", self.base_url, self.model),
                headers: vec![
                    ("x-goog-api-key".into(), key),
                    ("content-type".into(), "application/json".into()),
                ],
                body: serde_json::to_vec(&payload).unwrap_or_default(),
                timeout: Some(TIMEOUT),
            };
            let (status, body) = send(transport(&self.transport)?, req).await?;
            if status >= 400 {
                return Err(Error::runtime(format!(
                    "STT HTTP {status}: {}",
                    safe_error_text(&body, 200)
                )));
            }
            let data = json_body(&body)?;
            let mut text = String::new();
            for cand in data
                .get("candidates")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                let parts = cand
                    .get("content")
                    .and_then(|c| c.get("parts"))
                    .and_then(Value::as_array);
                for part in parts.into_iter().flatten() {
                    let thought = part
                        .get("thought")
                        .is_some_and(|t| t.as_bool().unwrap_or(!t.is_null()));
                    if let Some(t) = part.get("text").and_then(Value::as_str) {
                        if !t.is_empty() && !thought {
                            text.push_str(t);
                        }
                    }
                }
            }
            Ok(text.trim().to_string())
        })
    }
}

/// Fixed text for tests. Partial transcripts grow with audio length, like a
/// real recognizer.
#[derive(Debug, Default)]
pub struct FakeStt {
    pub text: String,
    pub calls: AtomicUsize,
}

impl FakeStt {
    pub fn new(text: &str) -> Self {
        FakeStt {
            text: text.into(),
            calls: AtomicUsize::new(0),
        }
    }
}

impl Stt for FakeStt {
    fn name(&self) -> String {
        "fake".into()
    }
    fn transcribe<'a>(&'a self, pcm: &'a [u8], rate: u32) -> BoxFuture<'a, Result<String>> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let words: Vec<&str> = self.text.split_whitespace().collect();
            let secs = pcm.len() as f64 / 2.0 / rate as f64;
            let n = ((secs * 3.0) as usize).min(words.len()).max(1);
            Ok(words.iter().take(n).copied().collect::<Vec<_>>().join(" "))
        })
    }
}

pub fn make_stt(spec: &str, config: &Config) -> Result<Arc<dyn Stt>> {
    make_stt_with(spec, config, None)
}

/// `make_stt` with an explicit HTTP transport (tests).
pub fn make_stt_with(
    spec: &str,
    config: &Config,
    t: Option<Arc<dyn Transport>>,
) -> Result<Arc<dyn Stt>> {
    let (vendor, model) = split_spec(spec);
    Ok(match vendor.as_str() {
        "fake" => Arc::new(FakeStt::new(&model)),
        "openai" | "groq" | "openai-compatible" => {
            let mut s = OpenAITranscription::new(
                &model,
                config.api_key(&vendor),
                &config.base_url(&vendor)?,
                &vendor,
            );
            s.transport = t;
            Arc::new(s)
        }
        "gemini" => {
            let mut s = GeminiTranscription::new(
                &model,
                config.api_key("gemini"),
                &config.base_url("gemini")?,
            );
            s.transport = t;
            Arc::new(s)
        }
        _ => return Err(Error::value(format!("unknown STT {}", py_repr(spec)))),
    })
}
