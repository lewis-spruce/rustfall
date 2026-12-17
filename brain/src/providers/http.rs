//! Thin HTTP + SSE client shared by the adapters (no vendor SDKs).
//!
//! `Transport` is the seam: the real one is reqwest (rustls), tests install
//! a recording mock. Error bodies are cut to the message and scrubbed of
//! credentials before they reach a log or the user.

use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use futures_util::future::BoxFuture;
use futures_util::{Stream, StreamExt};
use serde_json::Value;

use crate::error::{Error, Result};
use crate::providers::base::TimingCell;
use crate::pyfmt::take_chars;
use crate::redact::redact;

pub const USER_AGENT: &str = "rustfall/0.1";

pub type ByteStream = Pin<Box<dyn Stream<Item = Result<Bytes>> + Send>>;

/// One HTTP request.
#[derive(Debug, Clone)]
pub struct HttpRequest {
    pub method: &'static str,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub timeout: Option<Duration>,
}

impl HttpRequest {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }
}

pub struct HttpResponse {
    pub status: u16,
    pub body: ByteStream,
    /// The server's `Retry-After`, when it sent seconds.
    pub retry_after: Option<Duration>,
}

impl HttpResponse {
    pub async fn bytes(self) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        let mut s = self.body;
        while let Some(chunk) = s.next().await {
            out.extend_from_slice(&chunk?);
        }
        Ok(out)
    }
}

pub trait Transport: Send + Sync {
    fn send(&self, req: HttpRequest) -> BoxFuture<'static, Result<HttpResponse>>;
}

/// The real transport: one pooled reqwest client, so TLS sessions are reused.
pub struct ReqwestTransport {
    client: reqwest::Client,
}

impl ReqwestTransport {
    pub fn new() -> Result<Self> {
        crate::tls::install_provider();
        let client = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(Duration::from_secs(60))
            .build()
            .map_err(|e| Error::new("ProviderError", format!("cannot start the HTTP client: {e}")))?;
        Ok(ReqwestTransport { client })
    }

    /// A client that ignores HTTP(S)_PROXY (loopback servers).
    pub fn no_proxy(timeout: Duration) -> Result<Self> {
        crate::tls::install_provider();
        let client = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(timeout)
            .build()
            .map_err(|e| Error::new("ProviderError", format!("cannot start the HTTP client: {e}")))?;
        Ok(ReqwestTransport { client })
    }
}

fn reqwest_error(e: reqwest::Error) -> Error {
    let kind = if e.is_timeout() {
        "ReadTimeout"
    } else if e.is_connect() {
        "ConnectError"
    } else {
        "HTTPError"
    };
    // reqwest errors carry the URL; strip it, it may hold a credential.
    Error::new(kind, redact(&e.without_url().to_string()))
}

impl Transport for ReqwestTransport {
    fn send(&self, req: HttpRequest) -> BoxFuture<'static, Result<HttpResponse>> {
        let method = reqwest::Method::from_bytes(req.method.as_bytes()).unwrap_or(reqwest::Method::POST);
        let mut b = self.client.request(method, &req.url);
        for (k, v) in &req.headers {
            b = b.header(k, v);
        }
        if let Some(t) = req.timeout {
            b = b.timeout(t);
        }
        if !req.body.is_empty() {
            b = b.body(req.body);
        }
        Box::pin(async move {
            let resp = b.send().await.map_err(reqwest_error)?;
            let status = resp.status().as_u16();
            let retry_after = resp
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.trim().parse::<f64>().ok())
                .filter(|s| s.is_finite() && *s >= 0.0)
                .map(|s| Duration::from_secs_f64(s.min(3600.0)));
            let body: ByteStream = Box::pin(resp.bytes_stream().map(|r| r.map_err(reqwest_error)));
            Ok(HttpResponse { status, body, retry_after })
        })
    }
}

static DEFAULT: Mutex<Option<Arc<dyn Transport>>> = Mutex::new(None);

/// The process-wide transport (created on first use).
pub fn default_transport() -> Result<Arc<dyn Transport>> {
    let mut slot = DEFAULT.lock().unwrap();
    if let Some(t) = slot.as_ref() {
        return Ok(t.clone());
    }
    let t: Arc<dyn Transport> = Arc::new(ReqwestTransport::new()?);
    *slot = Some(t.clone());
    Ok(t)
}

/// The host of a URL, for error messages (never the path or query).
pub fn url_host(url: &str) -> String {
    crate::config::split_url(url).host.unwrap_or_default()
}

/// Python-style `str()` of a JSON value, for error text.
pub fn value_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "None".into(),
        Value::Bool(b) => if *b { "True" } else { "False" }.into(),
        Value::Number(n) => n.to_string(),
        Value::Array(a) => format!("[{}]", a.iter().map(value_repr).collect::<Vec<_>>().join(", ")),
        Value::Object(m) => format!(
            "{{{}}}",
            m.iter().map(|(k, v)| format!("{}: {}", crate::pyfmt::py_repr(k), value_repr(v))).collect::<Vec<_>>().join(", ")
        ),
    }
}

fn value_repr(v: &Value) -> String {
    match v {
        Value::String(s) => crate::pyfmt::py_repr(s),
        other => value_str(other),
    }
}

fn truthy(v: Option<&Value>) -> Option<&Value> {
    v.filter(|v| match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::String(s) => !s.is_empty(),
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::Array(a) => !a.is_empty(),
        Value::Object(m) => !m.is_empty(),
    })
}

/// Error message only, with credentials scrubbed. Drops account ids and other
/// echoed fields; keeps the error code when the body has one.
pub fn safe_error_text(body: &[u8], limit: usize) -> String {
    let mut text = String::from_utf8_lossy(body).into_owned();
    if let Ok(data) = serde_json::from_str::<Value>(&text) {
        let mut err = match &data {
            Value::Object(m) => m.get("error").cloned().unwrap_or(data.clone()),
            _ => data.clone(),
        };
        if let Value::Array(a) = &err {
            if let Some(Value::Object(first)) = a.first() {
                err = first.get("error").cloned().unwrap_or(Value::Object(first.clone()));
            }
        }
        if let Value::Object(m) = &err {
            let msg = truthy(m.get("message")).or(truthy(m.get("type"))).or(truthy(m.get("status")));
            text = msg.map(value_str).unwrap_or_else(|| value_str(&err));
            let code = truthy(m.get("code")).or(truthy(m.get("status")));
            if let Some(code) = code {
                let c = match code {
                    Value::String(s) => Some(s.clone()),
                    Value::Number(n) if n.is_i64() || n.is_u64() => Some(n.to_string()),
                    Value::Bool(b) => Some(if *b { "True" } else { "False" }.to_string()),
                    _ => None,
                };
                if let Some(c) = c {
                    if !text.contains(&c) {
                        text = format!("{c}: {text}");
                    }
                }
            }
        } else {
            text = value_str(&err);
        }
    }
    // Scrub before cutting, so a key is never left half-visible at the limit.
    take_chars(&redact(&text), limit).to_string()
}

/// Split a byte stream into text lines (`\n`, `\r\n` or `\r`), like httpx's
/// `aiter_lines`. A final line without a newline is yielded too.
pub fn lines(body: ByteStream) -> Pin<Box<dyn Stream<Item = Result<String>> + Send>> {
    Box::pin(async_stream::try_stream! {
        let mut body = body;
        let mut buf: Vec<u8> = Vec::new();
        let mut pending_cr = false;
        while let Some(chunk) = body.next().await {
            let chunk = chunk?;
            for &b in chunk.iter() {
                if pending_cr {
                    pending_cr = false;
                    if b == b'\n' {
                        continue;
                    }
                }
                match b {
                    b'\n' | b'\r' => {
                        pending_cr = b == b'\r';
                        let line = String::from_utf8_lossy(&buf).into_owned();
                        buf.clear();
                        yield line;
                    }
                    _ => buf.push(b),
                }
            }
        }
        if !buf.is_empty() {
            yield String::from_utf8_lossy(&buf).into_owned();
        }
    })
}

/// SSE `data:` payloads with event boundaries marked as None, including a
/// missing final blank line; stops at `[DONE]`.
fn sse_data(body: ByteStream) -> Pin<Box<dyn Stream<Item = Result<Option<String>>> + Send>> {
    Box::pin(async_stream::try_stream! {
        let mut ls = lines(body);
        while let Some(line) = ls.next().await {
            let line = line?;
            if line.is_empty() {
                yield None;
            } else if let Some(rest) = line.strip_prefix("data:") {
                let data = rest.trim();
                if data == "[DONE]" {
                    break;
                }
                if !data.is_empty() {
                    yield Some(data.to_string());
                }
            }
        }
        yield None;
    })
}

/// How a request that failed before any response is retried: connect
/// errors, 429 and 5xx, never after a body started streaming.
#[derive(Debug, Clone, Copy)]
pub struct RetryPolicy {
    /// Total tries, the first included.
    pub attempts: u32,
    /// Backoff before the first retry; doubles each time, with jitter.
    pub base: Duration,
    pub max_backoff: Duration,
    /// A `Retry-After` longer than this is cut to it.
    pub max_retry_after: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        RetryPolicy {
            attempts: 3,
            base: Duration::from_millis(400),
            max_backoff: Duration::from_secs(4),
            max_retry_after: Duration::from_secs(10),
        }
    }
}

impl RetryPolicy {
    pub fn none() -> Self {
        RetryPolicy { attempts: 1, ..Self::default() }
    }

    /// Fast retries for tests.
    pub fn immediate(attempts: u32) -> Self {
        RetryPolicy { attempts, base: Duration::ZERO, max_backoff: Duration::ZERO, max_retry_after: Duration::ZERO }
    }

    /// The wait before retry number `retry` (0 = the first retry).
    pub fn delay(&self, retry: u32, retry_after: Option<Duration>) -> Duration {
        if let Some(ra) = retry_after {
            return ra.min(self.max_retry_after);
        }
        let exp = self.base.saturating_mul(1u32 << retry.min(10)).min(self.max_backoff);
        // Equal jitter: half fixed, half random, so clients do not retry in step.
        let mut raw = [0u8; 2];
        let _ = getrandom::fill(&mut raw);
        let frac = f64::from(u16::from_le_bytes(raw)) / f64::from(u16::MAX);
        exp.mul_f64(0.5 + 0.5 * frac)
    }
}

fn retryable_status(status: u16) -> bool {
    status == 429 || (500..600).contains(&status)
}

fn retryable_error(e: &Error) -> bool {
    e.kind == "ConnectError"
}

/// Send `req`, retrying connect errors, 429 and 5xx per `policy`. The last
/// outcome is returned as it is, so the caller reports the real error.
pub async fn send_with_retry(transport: &dyn Transport, req: HttpRequest, policy: RetryPolicy) -> Result<HttpResponse> {
    let attempts = policy.attempts.max(1);
    let mut retry = 0;
    loop {
        let last = retry + 1 >= attempts;
        match transport.send(req.clone()).await {
            Ok(resp) if !last && retryable_status(resp.status) => {
                let wait = policy.delay(retry, resp.retry_after);
                drop(resp); // closes the unread error body
                tokio::time::sleep(wait).await;
            }
            Err(e) if !last && retryable_error(&e) => tokio::time::sleep(policy.delay(retry, None)).await,
            other => return other,
        }
        retry += 1;
    }
}

/// A boxed stream of SSE `data:` JSON objects.
pub type JsonEventStream = Pin<Box<dyn Stream<Item = Result<serde_json::Map<String, Value>>> + Send>>;

/// Parse SSE `data:` payloads into JSON objects (multi-line events, servers
/// that omit blank separators, bad lines skipped).
pub fn sse_events(body: ByteStream) -> JsonEventStream {
    Box::pin(async_stream::try_stream! {
        let mut pending: Vec<String> = Vec::new();
        let mut data_stream = sse_data(body);
        while let Some(data) = data_stream.next().await {
            let data = data?;
            let raw = match &data {
                None => {
                    if pending.is_empty() {
                        continue;
                    }
                    let raw = pending.join("\n");
                    pending.clear();
                    raw
                }
                Some(d) if !pending.is_empty() => {
                    pending.push(d.clone());
                    continue;
                }
                Some(d) => d.clone(),
            };
            match serde_json::from_str::<Value>(&raw) {
                Ok(Value::Object(m)) => yield m,
                Ok(_) => {}
                Err(e) => {
                    // Only an incomplete first line can continue after a newline.
                    if let Some(d) = data {
                        if e.classify() == serde_json::error::Category::Eof {
                            pending.push(d);
                        }
                    }
                }
            }
        }
    })
}

/// POST `payload` and yield each SSE `data:` JSON object as it arrives.
pub fn sse_json(
    transport: Arc<dyn Transport>,
    url: String,
    headers: Vec<(String, String)>,
    payload: Value,
    timing: Option<TimingCell>,
) -> JsonEventStream {
    sse_json_with(transport, url, headers, payload, timing, RetryPolicy::default())
}

/// [`sse_json`] with an explicit retry policy. Only the initial request is
/// retried: once a response with a good status is open, errors are final.
pub fn sse_json_with(
    transport: Arc<dyn Transport>,
    url: String,
    headers: Vec<(String, String)>,
    payload: Value,
    timing: Option<TimingCell>,
    policy: RetryPolicy,
) -> JsonEventStream {
    Box::pin(async_stream::try_stream! {
        let req = HttpRequest {
            method: "POST",
            url: url.clone(),
            headers,
            body: serde_json::to_vec(&payload).unwrap_or_default(),
            timeout: None,
        };
        let resp = send_with_retry(transport.as_ref(), req, policy).await?;
        if let Some(t) = &timing {
            t.lock().unwrap().mark_headers();
        }
        if resp.status >= 400 {
            let status = resp.status;
            let body = resp.bytes().await.unwrap_or_default();
            Err(Error::provider(format!("HTTP {status} from {}: {}", url_host(&url), safe_error_text(&body, 400))))?;
            return;
        }
        let mut events = sse_events(resp.body);
        while let Some(ev) = events.next().await {
            yield ev?;
        }
    })
}

pub async fn post_json(
    transport: &dyn Transport,
    url: &str,
    headers: Vec<(String, String)>,
    payload: &Value,
    timeout: Option<Duration>,
) -> Result<Value> {
    let req = HttpRequest {
        method: "POST",
        url: url.to_string(),
        headers,
        body: serde_json::to_vec(payload).unwrap_or_default(),
        timeout,
    };
    let resp = send_with_retry(transport, req, RetryPolicy::default()).await?;
    let status = resp.status;
    let body = resp.bytes().await?;
    if status >= 400 {
        return Err(Error::provider(format!("HTTP {status} from {}: {}", url_host(url), safe_error_text(&body, 400))));
    }
    serde_json::from_slice(&body).map_err(|e| Error::new("JSONDecodeError", e.to_string()))
}

/// A recording mock transport for tests: `handler` answers each request.
pub struct MockTransport {
    pub seen: Mutex<Vec<HttpRequest>>,
    #[allow(clippy::type_complexity)]
    handler: Box<dyn Fn(&HttpRequest) -> (u16, Vec<u8>) + Send + Sync>,
}

impl MockTransport {
    pub fn new(handler: impl Fn(&HttpRequest) -> (u16, Vec<u8>) + Send + Sync + 'static) -> Arc<Self> {
        Arc::new(MockTransport { seen: Mutex::new(Vec::new()), handler: Box::new(handler) })
    }
    pub fn seen(&self) -> Vec<HttpRequest> {
        self.seen.lock().unwrap().clone()
    }
}

impl Transport for MockTransport {
    fn send(&self, req: HttpRequest) -> BoxFuture<'static, Result<HttpResponse>> {
        let (status, body) = (self.handler)(&req);
        self.seen.lock().unwrap().push(req);
        Box::pin(async move {
            let s: ByteStream = Box::pin(futures_util::stream::iter(vec![Ok(Bytes::from(body))]));
            Ok(HttpResponse { status, body: s, retry_after: None })
        })
    }
}

/// An SSE body of `data: <json>` events and a final `[DONE]`.
pub fn sse_body(events: &[Value]) -> Vec<u8> {
    let mut s: String = events.iter().map(|e| format!("data: {e}\n\n")).collect();
    s.push_str("data: [DONE]\n\n");
    s.into_bytes()
}
