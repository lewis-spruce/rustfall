//! The cases of tests/test_redact.py that are not in src/redact.rs: provider
//! failures that echo a credential never show it. Every key is synthetic.
//! (The test_elements.py cases not in src/elements.rs all drive the app
//! server over a websocket, which is not ported.)

use std::sync::Once;

use freefall_brain::config::Config;
use freefall_brain::error::Error;
use freefall_brain::providers::base::{Provider, StreamRequest};
use freefall_brain::providers::http::{MockTransport, safe_error_text};
use freefall_brain::providers::openai_compatible;
use freefall_brain::redact::MARK;
use freefall_brain::types::{Frame, Message};
use futures_util::StreamExt;
use serde_json::json;

fn or_key() -> String {
    format!("sk-or-v1-{}", "0a".repeat(16))
}
/// No known shape: only caught as a configured value.
const ODD_KEY: &str = "zz9plural-z-alpha-synthetic-777";
fn google_key() -> String {
    format!("AIza{}", "S".repeat(35))
}

static KEYS: Once = Once::new();

/// Provider errors redact against the process environment (as the Python
/// brain reads os.environ). Every test calls this first; `Once` blocks the
/// others until the variables are set, so nothing reads them mid-write.
fn keys() {
    KEYS.call_once(|| {
        // SAFETY: runs once, before any test in this binary reads the
        // environment (all of them wait on this Once).
        unsafe {
            for name in ["OPENAI_API_KEY", "ANTHROPIC_API_KEY", "CLAUDE_API_KEY", "GEMINI_API_KEY", "GOOGLE_API_KEY"] {
                std::env::remove_var(name);
            }
            std::env::set_var("OPENROUTER_API_KEY", or_key());
            std::env::set_var("OPENAI_COMPATIBLE_API_KEY", ODD_KEY);
        }
    });
}

async fn fail_with(status: u16, body: Vec<u8>) -> String {
    let mock = MockTransport::new(move |_| (status, body.clone()));
    let p = openai_compatible::create_openrouter("x/y", &Config::default()).unwrap().with_transport(mock);
    let mut s = p.stream(StreamRequest::new(vec![Message::user("hi")]).images(vec![Frame::new(b"j".to_vec(), 4, 2, 0.0)]));
    while let Some(c) = s.next().await {
        if let Err(e) = c {
            assert_eq!(e.kind, "ProviderError");
            return e.described();
        }
    }
    panic!("expected a provider error");
}

#[tokio::test(flavor = "current_thread")]
async fn json_message_echoing_the_key_is_scrubbed() {
    keys();
    let body = json!({"error": {"message": format!("Invalid API key: {}", or_key()), "code": 401}, "user_id": "u_123"});
    let msg = fail_with(401, body.to_string().into_bytes()).await;
    assert!(!msg.contains(&or_key()) && !msg.contains("sk-or") && !msg.contains("u_123"), "{msg}");
    assert!(msg.contains("HTTP 401") && msg.contains("Invalid API key") && msg.contains(MARK), "{msg}");
}

#[tokio::test(flavor = "current_thread")]
async fn plain_text_body_echoing_headers_and_query_is_scrubbed() {
    keys();
    let body = format!(
        "502 Bad Gateway\nGET /v1/chat?key={}&alt=sse\nAuthorization: Bearer {}\nx-api-key: {ODD_KEY}\n",
        google_key(),
        or_key()
    );
    let msg = fail_with(502, body.into_bytes()).await;
    for secret in [or_key(), ODD_KEY.to_string(), google_key()] {
        assert!(!msg.contains(&secret), "{msg}");
    }
    assert!(msg.contains("HTTP 502") && msg.contains("502 Bad Gateway") && msg.contains("alt=sse"), "{msg}");
    assert!(msg.contains("Bearer [redacted]") && msg.contains("key=[redacted]"), "{msg}");
}

#[tokio::test(flavor = "current_thread")]
async fn configured_value_without_a_known_shape_is_scrubbed() {
    keys();
    let body = json!({"error": {"message": format!("bad token {ODD_KEY}"), "type": "auth_error"}});
    let msg = fail_with(400, body.to_string().into_bytes()).await;
    assert!(!msg.contains(ODD_KEY) && msg.contains("bad token"), "{msg}");
}

#[test]
fn key_at_the_cut_off_is_not_left_half_visible() {
    keys();
    let body = json!({"error": {"message": format!("{}{}", "x".repeat(380), or_key())}}).to_string();
    let text = safe_error_text(body.as_bytes(), 400);
    assert!(text.chars().count() <= 400 && !text.contains("sk-or") && !text.contains(&or_key()[..12]), "{text}");
}

#[tokio::test(flavor = "current_thread")]
async fn stream_error_event_is_scrubbed() {
    keys();
    let events = format!("data: {}\n\n", json!({"error": {"message": format!("upstream said {}", or_key())}}));
    let msg = fail_with(200, events.into_bytes()).await;
    assert!(!msg.contains(&or_key()) && msg.contains("upstream said"), "{msg}");
}

#[test]
fn error_codes_survive() {
    keys();
    let a = json!({"error": {"message": "quota", "code": "rate_limited"}}).to_string();
    assert_eq!(safe_error_text(a.as_bytes(), 400), "rate_limited: quota");
    assert_eq!(
        safe_error_text(br#"[{"error": {"message": "model not found", "status": "NOT_FOUND"}}]"#, 400),
        "NOT_FOUND: model not found"
    );
}

#[test]
fn provider_error_scrubs_its_own_message() {
    keys();
    let e = Error::provider(format!("boom {}", or_key()));
    assert!(!e.described().contains(&or_key()) && !e.message.contains(&or_key()));
}
