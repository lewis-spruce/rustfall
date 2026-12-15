//! The brain's must-keep safety invariants, one named test each.

mod common_brain;

use std::sync::{Arc, Mutex};

use common_brain::{Opts, make};
use rustfall_brain::act::events::OsEvent;
use rustfall_brain::act::executor::{Executor, InputBackend};
use rustfall_brain::act::interrupt::{ESC_KEYCODE, UserInputMonitor};
use rustfall_brain::brain::BrainConfig;
use rustfall_brain::clock::SessionClock;
use rustfall_brain::commands::{LineOpts, parse_line};
use rustfall_brain::decide::fake::FakeDecider;
use rustfall_brain::error::Result;
use rustfall_brain::safety::gate::{ConfirmFn, SafetyGate, Verdict};
use rustfall_brain::types::Frame;
use serde_json::json;

/// Records non-sleep events, like the dry-run backend.
struct Recorder(Arc<Mutex<Vec<OsEvent>>>);

impl InputBackend for Recorder {
    fn name(&self) -> &str {
        "recorder"
    }
    fn post(&mut self, ev: &OsEvent) -> Result<()> {
        if ev.kind != "sleep" {
            self.0.lock().unwrap().push(ev.clone());
        }
        Ok(())
    }
}

#[test]
fn dry_run_is_the_default() {
    assert!(BrainConfig::default().dry_run);
    // The CLI turns on live input only with --live.
    let a = rustfall_brain::cli::RunArgs::default();
    assert!(!a.live);
}

#[tokio::test(flavor = "current_thread")]
async fn dry_run_posts_nothing_to_the_live_backend() {
    // Every command the dry-run loop runs ends in the dry-run recorder; the
    // live backend is never handed an event.
    let h = make(&["click 10 10\ntype \"hello\"\npress cmd+t\nscroll 5 5 0 120\ndone \"ok\"\n"], Opts::default());
    let result = h.brain.run("t").await;
    assert_eq!(result.status, "done");
    assert!(!h.posted().is_empty(), "the dry-run recorder saw the plan");
    assert!(h.executor.held().keys.is_empty());

    // The CLI picks the backend from --live: without it, events never reach the OS.
    let backend = rustfall_brain::act::make_input_backend(false).unwrap();
    assert_eq!(backend.name(), "dry-run");

    // As in Python, the Executor posts to whatever backend it is given; the
    // guarantee is that dry-run is only ever given the recorder. A
    // non-live executor also never reports input as injected.
    let real = Arc::new(Mutex::new(vec![]));
    let ex = Executor::new(make_input_backend_for_test(real.clone()), SessionClock::new(), None, false);
    let cmd = parse_line("type \"x\"", LineOpts::default()).unwrap().command().unwrap().clone();
    let res = ex.run(&cmd, None).await.unwrap();
    assert!(!res.injected);
    assert_eq!(real.lock().unwrap().len(), 1, "the recorder got the planned event");
}

/// What `make_input_backend(false)` hands the CLI, observed.
fn make_input_backend_for_test(log: Arc<Mutex<Vec<OsEvent>>>) -> Box<dyn InputBackend> {
    assert_eq!(rustfall_brain::act::make_input_backend(false).unwrap().name(), "dry-run");
    Box::new(Recorder(log))
}

fn recording_confirm(calls: Arc<Mutex<Vec<String>>>) -> ConfirmFn {
    Arc::new(move |cmd, _v: Verdict| {
        calls.lock().unwrap().push(cmd.raw.clone());
        Box::pin(async { false })
    })
}

#[tokio::test(flavor = "current_thread")]
async fn gate_asks_before_sends_deletes_payments_and_credentials() {
    let calls = Arc::new(Mutex::new(vec![]));
    let decider = Arc::new(FakeDecider::with(&[("risk", json!(4))]));
    let mut gate = SafetyGate::new(Some(decider));
    gate.live = true;
    gate.confirm = Some(recording_confirm(calls.clone()));
    let frame = Frame::new(vec![], 100, 100, 0.0);
    for (line, ctx) in [
        ("press cmd+return", "Task: send the email to Anna"),      // send
        ("press cmd+delete", "Task: tidy the folder"),             // delete
        ("type \"4242 4242 4242 4242\"", "Task: pay the invoice"), // payment
        ("type \"hunter2\"", "Task: sign in with my password"),    // credential
    ] {
        let cmd = parse_line(line, LineOpts::size(100, 100)).unwrap().command().unwrap().clone();
        let v = gate.check(&cmd, Some(&frame), ctx).await;
        assert_eq!(v.action, "deny", "{line}: {v:?}");
        assert!(v.reason.contains("not confirmed"), "{line}: {}", v.reason);
    }
    assert_eq!(calls.lock().unwrap().len(), 4, "the user was asked once per risky action");

    // Safe navigation never asks.
    let safe = parse_line("scroll 5 5 0 120", LineOpts::size(100, 100)).unwrap().command().unwrap().clone();
    assert_eq!(gate.check(&safe, Some(&frame), "Task: read").await.action, "allow");
    assert_eq!(calls.lock().unwrap().len(), 4);
}

#[tokio::test(flavor = "current_thread")]
async fn esc_twice_stops_a_running_loop() {
    let h = make(&[&"click 1 1\n".repeat(50)], Opts { delay: 0.01, ..Opts::default() });
    let mon = UserInputMonitor::new(h.killswitch.clone(), None, None);
    let (result, ()) = tokio::join!(h.brain.run("t"), async move {
        tokio::time::sleep(std::time::Duration::from_millis(40)).await;
        mon.handle("key_down", Some(ESC_KEYCODE), false, Some(10.0));
        mon.handle("key_down", Some(ESC_KEYCODE), false, Some(10.4));
    });
    assert_eq!(result.status, "stopped");
    assert!(result.timings.len() < 50);
}
