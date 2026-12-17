//! Retries on the initial request only: connect errors, 429 and 5xx, with
//! backoff, honouring a capped Retry-After. All offline, scripted transport.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use futures_util::StreamExt;
use futures_util::future::BoxFuture;
use rustfall_brain::error::{Error, Result};
use rustfall_brain::providers::http::{
    ByteStream, HttpRequest, HttpResponse, RetryPolicy, Transport, post_json, sse_body, sse_json_with,
};
use serde_json::{Value, json};

enum Step {
    Status(u16, Option<Duration>),
    ConnectError,
    Sse,
    /// 200, one event, then the connection breaks.
    BrokenStream,
}

struct Scripted {
    steps: Mutex<VecDeque<Step>>,
    sent: Mutex<usize>,
}

impl Scripted {
    fn new(steps: Vec<Step>) -> Arc<Self> {
        Arc::new(Scripted { steps: Mutex::new(steps.into()), sent: Mutex::new(0) })
    }
    fn sent(&self) -> usize {
        *self.sent.lock().unwrap()
    }
}

fn body(bytes: Vec<u8>) -> ByteStream {
    Box::pin(futures_util::stream::iter(vec![Ok(Bytes::from(bytes))]))
}

impl Transport for Scripted {
    fn send(&self, _req: HttpRequest) -> BoxFuture<'static, Result<HttpResponse>> {
        *self.sent.lock().unwrap() += 1;
        let step = self.steps.lock().unwrap().pop_front().unwrap_or(Step::Status(500, None));
        Box::pin(async move {
            match step {
                Step::ConnectError => Err(Error::new("ConnectError", "connection refused")),
                Step::Status(status, retry_after) => {
                    Ok(HttpResponse { status, body: body(br#"{"error":{"message":"busy"}}"#.to_vec()), retry_after })
                }
                Step::Sse => Ok(HttpResponse { status: 200, body: body(sse_body(&[json!({"n": 1})])), retry_after: None }),
                Step::BrokenStream => {
                    let items: Vec<Result<Bytes>> =
                        vec![Ok(Bytes::from("data: {\"n\": 1}\n\n")), Err(Error::new("ReadError", "reset"))];
                    Ok(HttpResponse { status: 200, body: Box::pin(futures_util::stream::iter(items)), retry_after: None })
                }
            }
        })
    }
}

async fn events(t: &Arc<Scripted>, policy: RetryPolicy) -> Result<Vec<Value>> {
    let transport: Arc<dyn Transport> = t.clone();
    let mut s = sse_json_with(transport, "https://example.test/v1".into(), vec![], json!({}), None, policy);
    let mut out = vec![];
    while let Some(ev) = s.next().await {
        out.push(Value::Object(ev?));
    }
    Ok(out)
}

#[tokio::test]
async fn server_errors_and_429_are_retried_until_one_works() {
    let t = Scripted::new(vec![Step::Status(503, None), Step::Status(429, None), Step::Sse]);
    let got = events(&t, RetryPolicy::immediate(3)).await.unwrap();
    assert_eq!(got, vec![json!({"n": 1})]);
    assert_eq!(t.sent(), 3);
}

#[tokio::test]
async fn connect_errors_are_retried() {
    let t = Scripted::new(vec![Step::ConnectError, Step::Sse]);
    assert_eq!(events(&t, RetryPolicy::immediate(3)).await.unwrap().len(), 1);
    assert_eq!(t.sent(), 2);
}

#[tokio::test]
async fn three_attempts_then_the_real_error() {
    let t = Scripted::new(vec![Step::Status(429, None), Step::Status(429, None), Step::Status(429, None), Step::Sse]);
    let e = events(&t, RetryPolicy::immediate(3)).await.unwrap_err();
    assert!(e.message.contains("HTTP 429") && e.message.contains("busy"), "{}", e.message);
    assert_eq!(t.sent(), 3);
}

#[tokio::test]
async fn client_errors_are_not_retried() {
    let t = Scripted::new(vec![Step::Status(400, None), Step::Sse]);
    assert!(events(&t, RetryPolicy::immediate(3)).await.is_err());
    assert_eq!(t.sent(), 1);
}

#[tokio::test]
async fn a_broken_stream_is_never_retried() {
    let t = Scripted::new(vec![Step::BrokenStream, Step::Sse]);
    let e = events(&t, RetryPolicy::immediate(3)).await.unwrap_err();
    assert_eq!(e.kind, "ReadError");
    assert_eq!(t.sent(), 1, "a token was already yielded, so a retry could repeat output");
}

#[tokio::test]
async fn retry_after_is_honoured_and_capped() {
    let policy = RetryPolicy {
        attempts: 2,
        base: Duration::ZERO,
        max_backoff: Duration::ZERO,
        max_retry_after: Duration::from_millis(120),
    };
    // The server asks for an hour: the wait is cut to the cap, not skipped.
    let t = Scripted::new(vec![Step::Status(429, Some(Duration::from_secs(3600))), Step::Sse]);
    let t0 = Instant::now();
    events(&t, policy).await.unwrap();
    let took = t0.elapsed();
    assert!(took >= Duration::from_millis(100) && took < Duration::from_secs(2), "{took:?}");
}

#[test]
fn delay_grows_with_jitter_and_retry_after_wins() {
    let p = RetryPolicy::default();
    for retry in 0..4u32 {
        let full = (p.base * 2u32.pow(retry)).min(p.max_backoff);
        for _ in 0..20 {
            let d = p.delay(retry, None);
            assert!(d >= full / 2 && d <= full, "retry {retry}: {d:?} not in [{:?}, {full:?}]", full / 2);
        }
    }
    assert_eq!(p.delay(0, Some(Duration::from_secs(2))), Duration::from_secs(2));
    assert_eq!(p.delay(0, Some(Duration::from_secs(600))), p.max_retry_after);
}

#[tokio::test]
async fn post_json_retries_too() {
    let t = Scripted::new(vec![Step::Status(502, None), Step::Status(200, None)]);
    // 200 with the busy body is not valid JSON of our shape but parses as an object.
    let v = post_json(t.as_ref(), "https://example.test/x", vec![], &json!({}), None).await;
    assert!(v.is_ok(), "{v:?}");
    assert_eq!(t.sent(), 2);
}
