//! Scrub credentials from text before it is shown or logged.
//!
//! Provider gateways sometimes echo the request back in an error: the key in
//! a `?key=` query, an `Authorization: Bearer ...` header, or the raw key in
//! a message. `redact` replaces every configured key value (the env vars the
//! brain reads keys from) and common token shapes with `[redacted]`, and
//! keeps the rest (status codes, error types, plain messages).

use std::collections::BTreeSet;
use std::sync::{LazyLock, Mutex};

use regex::{Captures, Regex};

use crate::config::DEFAULT_KEY_ENVS;
use crate::env::{Env, ProcessEnv};

pub const MARK: &str = "[redacted]";

/// Env var names that hold keys, beyond the defaults (`--key-env`, config).
static EXTRA_ENVS: LazyLock<Mutex<BTreeSet<String>>> = LazyLock::new(|| Mutex::new(BTreeSet::new()));
const SECRET_SUFFIXES: &[&str] = &["_API_KEY", "_KEY", "_TOKEN", "_SECRET"];
/// shorter values are not keys and would scrub ordinary words
const MIN_SECRET_LEN: usize = 8;

const AUTH_SCHEMES: &str =
    r"(?:Token|ApiKey|API-Key|OAuth|Digest|Negotiate|Hawk|Mutual|HOBA|MAC|HMAC|AWS4-HMAC-SHA256|SCRAM-SHA-[0-9]+)";

static PATTERNS: LazyLock<Vec<(Regex, String)>> = LazyLock::new(|| {
    let p = |re: String, repl: String| (Regex::new(&re).expect("redact pattern"), repl);
    vec![
        // Authorization: Bearer <token>, Basic <token>
        p(r"(?i)\b(Bearer|Basic)\s+[A-Za-z0-9._~+/=\-]{6,}".into(), format!("$1 {MARK}")),
        // Authorization: <scheme> <token>: scrub the token, keep the scheme word.
        p(format!(r#"(?i)(authorization"?\s*[:=]\s*"?{AUTH_SCHEMES}\s+)[^\s"',;&}}]{{6,}}"#), format!("${{1}}{MARK}")),
        // ?key=... &api_key=... &access_token=...
        p(r#"(?i)([?&;](?:key|api[_-]?key|apikey|access[_-]?token|token|secret)=)[^&\s"'<>]+"#.into(), format!("${{1}}{MARK}")),
    ]
});

/// api-key: ..., x-api-key=..., "api_key": "...", Authorization: <raw token>.
/// A value that starts with an auth scheme word was handled above.
static RAW_KEY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)((?:x-goog-api-key|x-api-key|api[_-]?key|access[_-]?token|authorization)"?\s*[:=]\s*"?)([^\s"',;&}]{6,})"#)
        .expect("redact pattern")
});
static SCHEME_WORD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!(r"(?i)^(?:Bearer|Basic|{AUTH_SCHEMES})\b")).expect("redact pattern"));

static TOKEN_SHAPES: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    [
        // OpenAI, OpenRouter, Anthropic, DashScope style: sk-..., sk-or-v1-..., sk-ant-...
        r"\bsk-[A-Za-z0-9_\-]{8,}",
        // Google API keys
        r"\bAIza[0-9A-Za-z_\-]{30,}",
        // JWTs: three base64url segments, the first carrying the {"alg"... header
        r"\beyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{4,}\.[A-Za-z0-9_-]{4,}",
    ]
    .iter()
    .map(|re| Regex::new(re).expect("redact pattern"))
    .collect()
});

fn redact_raw_keys(text: &str) -> String {
    RAW_KEY
        .replace_all(text, |c: &Captures| {
            let (prefix, value) = (&c[1], &c[2]);
            match SCHEME_WORD.find(value) {
                // Not a raw key, but a later key name inside it still counts.
                Some(m) => format!("{prefix}{}{}", m.as_str(), redact_raw_keys(&value[m.end()..])),
                None => format!("{prefix}{MARK}"),
            }
        })
        .into_owned()
}

/// Treat env var `name` as holding a secret from now on.
pub fn remember_env(name: &str) {
    if !name.is_empty() {
        EXTRA_ENVS.lock().unwrap().insert(name.to_string());
    }
}

fn secret_env_names(env: &dyn Env) -> BTreeSet<String> {
    let mut names: BTreeSet<String> = DEFAULT_KEY_ENVS.iter().flat_map(|(_, v)| v.iter().map(|s| s.to_string())).collect();
    names.extend(EXTRA_ENVS.lock().unwrap().iter().cloned());
    for (k, _) in env.vars() {
        let up = k.to_uppercase();
        if SECRET_SUFFIXES.iter().any(|s| up.ends_with(s)) {
            names.insert(k);
        }
    }
    names
}

/// Values of every key env var that is set, longest first.
pub fn configured_secrets(env: &dyn Env) -> Vec<String> {
    let values: BTreeSet<String> =
        secret_env_names(env).iter().filter_map(|n| env.var(n)).filter(|v| v.chars().count() >= MIN_SECRET_LEN).collect();
    let mut v: Vec<String> = values.into_iter().collect();
    v.sort_by_key(|s| std::cmp::Reverse(s.chars().count()));
    v
}

/// `text` with configured key values and token shapes scrubbed.
pub fn redact(text: &str) -> String {
    redact_env(text, &[], &ProcessEnv)
}

/// `redact` plus `extra` secret values.
pub fn redact_extra(text: &str, extra: &[&str]) -> String {
    redact_env(text, extra, &ProcessEnv)
}

pub fn redact_env(text: &str, extra: &[&str], env: &dyn Env) -> String {
    if text.is_empty() {
        return String::new();
    }
    // Longest first across BOTH sources: replacing a short prefix value
    // first would leave the tail of a longer secret it prefixes visible.
    let mut values: BTreeSet<String> = configured_secrets(env).into_iter().collect();
    values.extend(extra.iter().filter(|v| v.chars().count() >= MIN_SECRET_LEN).map(|v| v.to_string()));
    let mut values: Vec<String> = values.into_iter().collect();
    values.sort_by_key(|s| std::cmp::Reverse(s.chars().count()));
    let mut text = text.to_string();
    for v in &values {
        if text.contains(v.as_str()) {
            text = text.replace(v.as_str(), MARK);
        }
    }
    for (re, repl) in PATTERNS.iter() {
        text = re.replace_all(&text, repl.as_str()).into_owned();
    }
    text = redact_raw_keys(&text);
    for re in TOKEN_SHAPES.iter() {
        text = re.replace_all(&text, MARK).into_owned();
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::env::MapEnv;

    fn or_key() -> String {
        format!("sk-or-v1-{}", "0a".repeat(16))
    }
    const ODD_KEY: &str = "zz9plural-z-alpha-synthetic-777";
    fn google_key() -> String {
        format!("AIza{}", "S".repeat(35))
    }
    fn keys_env() -> MapEnv {
        MapEnv::new(&[("OPENROUTER_API_KEY", &or_key()), ("OPENAI_COMPATIBLE_API_KEY", ODD_KEY)])
    }

    #[test]
    fn plain_text_headers_and_query() {
        let body = format!(
            "502 Bad Gateway\nGET /v1/chat?key={}&alt=sse\nAuthorization: Bearer {}\nx-api-key: {ODD_KEY}\n",
            google_key(),
            or_key()
        );
        let out = redact_env(&body, &[], &keys_env());
        for s in [or_key(), ODD_KEY.to_string(), google_key()] {
            assert!(!out.contains(&s), "{out}");
        }
        assert!(out.contains("502 Bad Gateway") && out.contains("alt=sse"));
        assert!(out.contains("key=[redacted]"), "{out}");
    }

    #[test]
    fn redact_shapes_and_custom_key_env() {
        let env = MapEnv::new(&[("MY_CLAUDE", "plain-value-without-shape-42")]);
        remember_env("MY_CLAUDE");
        let body = format!(
            "{{\"api_key\": \"{}\", \"note\": \"plain-value-without-shape-42 sk-ant-api03-{}\"}}",
            "ab".repeat(6),
            "a".repeat(8)
        );
        let out = redact_env(&body, &[], &env);
        assert!(!out.contains(&"ab".repeat(6)) && !out.contains("plain-value-without-shape-42") && !out.contains("sk-ant"));
        assert!(out.contains("\"note\""));
        assert_eq!(redact_env("model not found (404), retry later", &[], &env), "model not found (404), retry later");
        assert_eq!(redact_env("Bearer", &[], &env), "Bearer");
    }

    #[test]
    fn authorization_other_schemes_scrub_the_token_not_the_scheme() {
        for scheme in ["ApiKey", "Token", "OAuth", "Digest"] {
            let token = "abcdef1234567890secret";
            let out = redact_env(&format!("upstream said Authorization: {scheme} {token} (401)"), &[], &MapEnv::default());
            assert!(!out.contains(token), "{out}");
            assert!(out.contains(&format!("{scheme} {MARK}")), "{out}");
        }
    }

    #[test]
    fn jwt_is_scrubbed() {
        let jwt =
            ["eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9", "eyJzdWIiOiJ0ZXN0LXN1YmplY3QifQ", "dGVzdHNpZ25hdHVyZWR1bW15"].join(".");
        let out = redact_env(&format!("token rejected: {jwt} retry later"), &[], &MapEnv::default());
        assert!(!out.contains(&jwt));
        assert!(out.contains("token rejected:") && out.contains("retry later"));
    }

    #[test]
    fn longest_extra_secret_wins_over_its_prefix() {
        let long = "secret1234567890";
        let out = redact_env(&format!("a {long} b"), &[&long[..9], long], &MapEnv::default());
        assert_eq!(out, format!("a {MARK} b"));
    }

    #[test]
    fn bearer_header() {
        let out = redact_env(&format!("Authorization: Bearer {}", "x".repeat(20)), &[], &MapEnv::default());
        assert_eq!(out, format!("Authorization: Bearer {MARK}"));
    }
}
