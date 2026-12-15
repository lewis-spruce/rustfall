//! The macOS client's session against the real Python brain with the
//! scripted fake model (`fake:demo`), over a loopback WebSocket, with the
//! core's fake OS backends: nothing on this machine is captured or touched,
//! and no event tap is installed (`listen: false`).
//!
//! Every frame the client sends is recorded: text frames are validated
//! against `protocol/freefall-protocol.v1.json` with the brain venv's
//! jsonschema (Draft 2020-12), binary frames against the 13-byte media header.
//!
//! Runs when FREEFALL_PYTHON points at a Python with the brain installed
//! (`make test-clients` sets it); skipped otherwise.

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use freefall_client_core::media::{self, MediaKind};
use freefall_client_core::privacy::CaptureScope;
use freefall_client_core::protocol::Mode;
use freefall_client_core::runner::FAKE_TARGET;
use freefall_client_core::transport::{Incoming, Transport, WsTransport};
use freefall_macos::session::{self, SessionEvent, SessionOptions};

struct FakeBrain {
    child: Child,
    url: String,
}

impl Drop for FakeBrain {
    fn drop(&mut self) {
        drop(self.child.stdin.take()); // the script exits when stdin closes
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if let Ok(Some(_)) = self.child.try_wait() {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn repo() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
}

fn python() -> Option<String> {
    let p = std::env::var("FREEFALL_PYTHON").ok();
    if p.is_none() {
        eprintln!("skipped: set FREEFALL_PYTHON to a Python with the brain installed");
    }
    p
}

fn brain() -> Option<FakeBrain> {
    let python = python()?;
    let root = repo();
    let data = root.join(".scratch/macos-fake-brain");
    std::fs::create_dir_all(&data).unwrap();
    // FREEFALL_BRAIN_BIN: the Rust brain's `freefall` binary instead of the Python brain.
    let mut cmd = if let Ok(bin) = std::env::var("FREEFALL_BRAIN_BIN") {
        let mut c = Command::new(bin);
        c.args(["serve", "--test-brain"]);
        c
    } else {
        let mut c = Command::new(python);
        c.arg(root.join("clients/scripts/fake_brain.py"));
        c
    };
    let mut child = cmd
        .arg("--data-dir")
        .arg(&data)
        .current_dir(&root)
        .env_remove("OPENAI_API_KEY")
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("GEMINI_API_KEY")
        .env_remove("OPENROUTER_API_KEY")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("start the fake brain");
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let port = line
        .trim()
        .strip_prefix("PORT ")
        .unwrap_or_else(|| panic!("fake brain said {line:?}"));
    Some(FakeBrain {
        child,
        url: format!("ws://127.0.0.1:{port}/v1/session"),
    })
}

#[derive(Default)]
struct Sent {
    text: Vec<String>,
    binary: Vec<Vec<u8>>,
}

/// A WebSocket that keeps a copy of everything sent.
struct Recording {
    inner: WsTransport,
    sent: Arc<Mutex<Sent>>,
}

impl Transport for Recording {
    fn send_text(&mut self, text: String) -> Result<(), String> {
        self.sent.lock().unwrap().text.push(text.clone());
        self.inner.send_text(text)
    }
    fn send_binary(&mut self, bytes: Vec<u8>) -> Result<(), String> {
        self.sent.lock().unwrap().binary.push(bytes.clone());
        self.inner.send_binary(bytes)
    }
    fn recv(&mut self, timeout: Duration) -> Result<Option<Incoming>, String> {
        self.inner.recv(timeout)
    }
}

const VALIDATE: &str = r#"
import json, sys
from jsonschema import Draft202012Validator
spec = json.load(open(sys.argv[1], encoding="utf-8"))
v = Draft202012Validator(spec)
bad = 0
for i, line in enumerate(open(sys.argv[2], encoding="utf-8")):
    msg = json.loads(line)
    errs = sorted(v.iter_errors(msg), key=lambda e: list(e.path))
    if errs:
        bad += 1
        print(f"frame {i} {msg.get('type')}: {errs[0].message[:300]}")
print(f"checked {i + 1} frames, {bad} invalid")
sys.exit(1 if bad else 0)
"#;

/// Run the spec validator over text frames: (all valid, report).
fn check(texts: &[String], name: &str) -> (bool, String) {
    let python = python().expect("FREEFALL_PYTHON");
    let dir = repo().join(".scratch/macos-e2e");
    std::fs::create_dir_all(&dir).unwrap();
    let frames = dir.join(format!("{name}-{}.jsonl", std::process::id()));
    let mut f = std::fs::File::create(&frames).unwrap();
    for t in texts {
        writeln!(f, "{t}").unwrap();
    }
    drop(f);
    let out = Command::new(python)
        .arg("-c")
        .arg(VALIDATE)
        .arg(repo().join("protocol/freefall-protocol.v1.json"))
        .arg(&frames)
        .output()
        .expect("run the validator");
    let _ = std::fs::remove_file(&frames);
    let report = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    (
        out.status.success()
            && report.contains(&format!("checked {} frames, 0 invalid", texts.len())),
        report,
    )
}

/// Validate every recorded frame: text against the spec, binary against the media header.
fn validate(sent: &Sent, name: &str) {
    let (ok, report) = check(&sent.text, name);
    assert!(ok, "frames do not fit the spec:\n{report}");
    for b in &sent.binary {
        let (kind, ts, _seq, payload) = media::decode(b).expect("13-byte media header");
        assert_eq!(kind, MediaKind::ScreenFrame);
        assert!(ts >= 0.0 && !payload.is_empty());
    }
}

fn types(sent: &Sent) -> Vec<String> {
    sent.text
        .iter()
        .map(|t| {
            serde_json::from_str::<serde_json::Value>(t).unwrap()["type"]
                .as_str()
                .unwrap_or("")
                .to_string()
        })
        .collect()
}

/// Run a session to the end of the demo task and return its events and frames.
fn run(
    url: &str,
    opts: SessionOptions,
    target: bool,
    stop_after_start: bool,
) -> (Vec<SessionEvent>, Sent) {
    let sent = Arc::new(Mutex::new(Sent::default()));
    let rec = sent.clone();
    let h = session::start(
        freefall_macos::CLIENT_NAME,
        SessionOptions {
            brain_url: url.into(),
            listen: false,
            frame_interval: Duration::from_millis(300),
            ..opts
        },
        move |u| {
            Ok(Recording {
                inner: WsTransport::connect(u, Duration::from_secs(5))?,
                sent: rec,
            })
        },
        move || Ok(freefall_macos::fake_backends(target.then_some(FAKE_TARGET))),
    );
    let mut events = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(25);
    while Instant::now() < deadline {
        let Ok(e) = h.events.recv_timeout(Duration::from_millis(100)) else {
            continue;
        };
        let started = matches!(e, SessionEvent::Started { .. });
        let done = matches!(&e, SessionEvent::Task(t) if t == "done")
            || matches!(e, SessionEvent::Stopped { .. } | SessionEvent::Ended);
        events.push(e);
        if started && stop_after_start {
            h.stop();
        }
        if done {
            break;
        }
    }
    h.close();
    let sent = std::mem::take(&mut *sent.lock().unwrap());
    (events, sent)
}

#[test]
fn dry_run_demo_through_the_session_fits_the_spec() {
    let Some(b) = brain() else { return };
    let opts = SessionOptions {
        text: Some("show me a dry run".into()),
        ..Default::default()
    };
    let (events, sent) = run(&b.url, opts, false, false);
    assert!(
        matches!(&events[0], SessionEvent::Started { session, brain } if session.starts_with("s_") && brain == "freefall/0.2"),
        "{events:?}"
    );
    let results: Vec<_> = events
        .iter()
        .filter_map(|e| {
            if let SessionEvent::Result(r) = e {
                Some(r)
            } else {
                None
            }
        })
        .collect();
    assert!(results.len() >= 4, "{events:?}");
    assert!(results.iter().all(|r| r.ok), "{results:?}");
    assert!(results.iter().all(|r| {
        r.observed
            .as_ref()
            .is_some_and(|o| ["dry-run", "noop"].contains(&o["via"].as_str().unwrap_or("")))
    }));
    assert!(
        events
            .iter()
            .any(|e| matches!(e, SessionEvent::Say(s) if s.contains("dry run"))),
        "{events:?}"
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, SessionEvent::Task(t) if t == "done")),
        "{events:?}"
    );
    let t = types(&sent);
    assert_eq!(t[0], "session.create");
    assert!(
        t.contains(&"computer.command.results".to_string())
            && t.contains(&"input.text.append".to_string()),
        "{t:?}"
    );
    let create: serde_json::Value = serde_json::from_str(&sent.text[0]).unwrap();
    assert_eq!(create["data"]["client"], freefall_macos::CLIENT_NAME);
    assert!(!sent.binary.is_empty());
    validate(&sent, "dry-run");
}

#[test]
fn private_mode_session_fits_the_spec() {
    let Some(b) = brain() else { return };
    let opts = SessionOptions {
        text: Some("show me a dry run".into()),
        scope: CaptureScope::Private {
            display: 1,
            binding: FAKE_TARGET,
            name: "FixtureApp".into(),
        },
        ..Default::default()
    };
    let (events, sent) = run(&b.url, opts, true, false);
    assert!(
        events
            .iter()
            .any(|e| matches!(e, SessionEvent::Task(t) if t == "done")),
        "{events:?}"
    );
    let frames: Vec<serde_json::Value> = sent
        .text
        .iter()
        .map(|t| serde_json::from_str::<serde_json::Value>(t).unwrap())
        .filter(|v| v["type"] == "media.frame.meta")
        .collect();
    assert!(!frames.is_empty());
    assert!(
        frames
            .iter()
            .all(|f| f["data"]["windows"].as_u64() == Some(1)),
        "{frames:?}"
    );
    validate(&sent, "private");
}

/// Stop (the app's button, Esc twice from the tap) sends a NACK with scope
/// `escape` and ends the agent's work.
#[test]
fn stop_sends_an_escape_nack_that_fits_the_spec() {
    let Some(b) = brain() else { return };
    let opts = SessionOptions {
        mode: Mode::DryRun,
        ..Default::default()
    };
    let (events, sent) = run(&b.url, opts, false, true);
    assert!(
        events
            .iter()
            .any(|e| matches!(e, SessionEvent::Stopped { released } if released.is_empty())),
        "{events:?}"
    );
    let nack = sent
        .text
        .iter()
        .map(|t| serde_json::from_str::<serde_json::Value>(t).unwrap())
        .find(|v| v["type"] == "computer.input.nack")
        .expect("an input nack");
    assert_eq!(nack["data"]["scope"], "escape");
    validate(&sent, "stop");
}

/// The binary's `connect --fake` finishes the demo, as freefall-windows and freefall-linux do.
#[test]
fn the_binary_finishes_the_demo_with_fake_backends() {
    let Some(b) = brain() else { return };
    let out = Command::new(env!("CARGO_BIN_EXE_freefall-macos"))
        .args([
            "connect",
            "--fake",
            "--brain",
            &b.url,
            "--text",
            "show me a dry run",
            "--seconds",
            "20",
        ])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{stdout}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(stdout.starts_with("session s_"), "{stdout}");
    assert!(
        stdout.contains("say:") && !stdout.contains("timed out"),
        "{stdout}"
    );
}

/// The validator is not a rubber stamp: a frame outside the spec fails.
#[test]
fn the_validator_rejects_a_frame_outside_the_spec() {
    if python().is_none() {
        return;
    }
    let bad =
        r#"{"v":1,"type":"session.create","id":"m1","ts":0.1,"data":{"mode":"turbo","modes":[]}}"#
            .to_string();
    let (ok, report) = check(&[bad], "negative");
    assert!(!ok && report.contains("1 invalid"), "{report}");
}

/// Every `observed.via` the macOS backends and the core session can report
/// is one the spec lists.
#[test]
fn macos_observed_via_values_are_in_the_spec() {
    let spec: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(repo().join("protocol/freefall-protocol.v1.json")).unwrap(),
    )
    .unwrap();
    let listed: Vec<&str> = spec["x-observed-via"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    for via in [
        "ax-press",
        "ax-focus",
        "ax-insert",
        "ax-value",
        "ax-confirm",
        "pid-events",
        "hid-events",
        "dry-run",
        "noop",
        "overlay",
        "workspace",
    ] {
        assert!(listed.contains(&via), "{via} is not in x-observed-via");
    }
}
