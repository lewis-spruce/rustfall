//! Port of tests/test_brain.py and tests/test_frame_wait_budget.py.

mod common_brain;

use std::sync::Arc;
use std::time::{Duration, Instant};

use common_brain::{Opts, make};
use futures_util::future::BoxFuture;
use rustfall_brain::brain::{BrainConfig, timing_table};
use rustfall_brain::capture::ring::FrameRing;
use rustfall_brain::decide::base::{Answer, DecideInput, Decider, Kind, Question};
use rustfall_brain::decide::fake::FakeDecider;
use rustfall_brain::error::{Error, Result};
use rustfall_brain::pyfmt::J;
use rustfall_brain::types::Frame;
use serde_json::json;

fn cfg(f: impl FnOnce(&mut BrainConfig)) -> BrainConfig {
    let mut c = BrainConfig { max_turns: 3, ..BrainConfig::default() };
    f(&mut c);
    c
}

#[tokio::test(flavor = "current_thread")]
async fn commands_dispatch_while_model_is_still_streaming() {
    let script = format!("click 10 10\n{}\ndone \"ok\"\n", "x".repeat(200));
    let h = make(&[&script], Opts { delay: 0.005, ..Opts::default() });
    let result = h.brain.run("test").await;
    assert_eq!(result.status, "done");
    let first = &result.timings[0];
    let dispatched = first.dispatched_t.expect("dispatched");
    let done_at = h.timing.lock().unwrap().done_at.expect("stream done");
    // The click was dispatched long before the provider finished streaming.
    assert!(h.clock.from_instant(done_at) - dispatched > 0.1);
    assert_eq!(&h.kinds()[..3], &["mouse_move", "mouse_down", "mouse_up"]);
}

#[tokio::test(flavor = "current_thread")]
async fn lines_after_done_never_run() {
    let h = make(&["click 10 10\ndone \"ok\"\nclick 20 20\ntype \"late\"\n"], Opts::default());
    let result = h.brain.run("test").await;
    assert!(result.status == "done" && result.commands == 2);
    let cmds: Vec<&str> = result.timings.iter().map(|t| t.command.as_str()).collect();
    assert_eq!(cmds, ["click 10 10", "done \"ok\""]);
    assert_eq!(h.clicks(), 1);
    assert!(!h.kinds().contains(&"unicode"));
}

#[tokio::test(flavor = "current_thread")]
async fn cancelled_run_releases_held_input() {
    let script = format!("hold shift\n{}\n", "x".repeat(2000));
    let h = make(&[&script], Opts { delay: 0.01, ..Opts::default() });
    {
        let run = h.brain.run("t");
        tokio::pin!(run);
        let watch = async {
            for _ in 0..200 {
                tokio::time::sleep(Duration::from_millis(10)).await;
                if !h.executor.held().keys.is_empty() {
                    break;
                }
            }
        };
        tokio::select! {
            _ = &mut run => panic!("run finished before it was cancelled"),
            _ = watch => {}
        }
        assert_eq!(h.executor.held().keys, vec!["shift".to_string()]);
        // Dropping the future cancels the run.
    }
    assert!(h.executor.held().keys.is_empty());
    let last = h.posted().last().cloned().unwrap();
    assert_eq!((last.kind, last.key.as_deref()), ("key_up", Some("shift")));
}

#[tokio::test(flavor = "current_thread")]
async fn context_carries_held_modifiers_and_confirmed_commands() {
    let h = make(&["hold shift\nclick 5 5\n", "release shift\ndone \"ok\"\n"], Opts::default());
    let result = h.brain.run("select things").await;
    assert!(result.status == "done" && result.turns == 2);
    let ctx = h.context(1);
    assert!(ctx.contains("Held modifiers: shift"), "{ctx}");
    // Held keys no longer need a confirmation: only sends, deletes, payments, credentials do.
    assert!(ctx.contains("click 5 5 (ok, simulated") && !ctx.contains("would ask user"));
    assert!(ctx.contains("Mode: dry-run"));
    assert_eq!(h.executor.held().describe(), "none");
}

#[tokio::test(flavor = "current_thread")]
async fn rejected_lines_feed_back_and_risky_commands_are_flagged() {
    let h = make(
        &["click 99999 1\n", "type \"pay now\"\ndone \"x\"\n"],
        Opts::default().fake(FakeDecider::with(&[("risk", json!(4))])),
    );
    let result = h.brain.run("t").await;
    assert!(h.context(1).contains("rejected 'click 99999 1'"));
    let typed = result.timings.iter().find(|t| t.command.starts_with("type")).unwrap();
    assert_eq!(typed.extra_str("verdict"), Some("confirm"));
    assert_eq!(typed.extra.get("risk"), Some(&J::Float(1.0)));
    assert!(h.fake.as_ref().unwrap().calls()[0].questions.contains(&"risk".to_string()));
}

#[tokio::test(flavor = "current_thread")]
async fn live_mode_denies_unconfirmed_risky_action() {
    let mut h = make(
        &["type \"delete everything\"\ndone \"x\"\n"],
        Opts { gate: Box::new(|g| g.live = true), ..Opts::default() }.fake(FakeDecider::with(&[("risk", json!(4))])),
    );
    h.brain.cfg.dry_run = false; // no confirm callback -> deny
    let result = h.brain.run("t").await;
    assert!(h.posted().is_empty());
    assert_eq!(result.timings[0].extra_str("verdict"), Some("deny"));
}

#[tokio::test(flavor = "current_thread")]
async fn gate_and_planner_disagreeing_on_live_fails_closed() {
    // The planner runs live but the gate thinks it is a dry run: nobody is
    // asked, so the confirm verdict must not run.
    let mut h =
        make(&["type \"delete everything\"\ndone \"x\"\n"], Opts::default().fake(FakeDecider::with(&[("risk", json!(4))])));
    h.brain.cfg.dry_run = false;
    let result = h.brain.run("t").await;
    assert!(h.posted().is_empty());
    assert_eq!(result.timings[0].extra_str("verdict"), Some("deny"));
}

#[tokio::test(flavor = "current_thread")]
async fn kill_switch_stops_run() {
    let h = make(&[&"click 1 1\n".repeat(50)], Opts { delay: 0.01, ..Opts::default() });
    let ks = h.killswitch.clone();
    let (result, ()) = tokio::join!(h.brain.run("t"), async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        ks.trigger("test");
    });
    assert_eq!(result.status, "stopped");
    assert!(result.timings.len() < 50);
}

#[tokio::test(flavor = "current_thread")]
async fn step_done_verification_and_timing_table() {
    let h = make(&["done \"finished\"\n"], Opts::default());
    let result = h.brain.run("t").await;
    assert_eq!(result.summary, "finished");
    assert!(h.fake.as_ref().unwrap().calls().iter().any(|c| c.questions.contains(&"step_done".to_string())));
    let table = timing_table(&result.timings);
    assert!(table.contains("obs") && table.contains("done"));
}

#[tokio::test(flavor = "current_thread")]
async fn no_commands_produces_feedback() {
    let h = make(&["I think I should click.\n", "done \"ok\"\n"], Opts::default());
    h.brain.run("t").await;
    assert!(h.context(1).contains("no valid command lines"));
}

#[tokio::test(flavor = "current_thread")]
async fn note_and_task_commands_update_store() {
    let h = make(&["note \"the button is blue\"\ntask add \"second job\"\ndone \"ok\"\n"], Opts::default());
    h.brain.run("first job").await;
    let titles: Vec<String> = h.brain.tasks.list(None).unwrap().into_iter().map(|t| t.title).collect();
    assert_eq!(titles, ["first job", "second job"]);
    assert_eq!(h.brain.tasks.notes(None, 10).unwrap(), ["the button is blue"]);
}

#[tokio::test(flavor = "current_thread")]
async fn done_with_low_step_done_is_unverified_in_dry_run() {
    let h =
        make(&["done \"searched\"\n"], Opts::default().fake(FakeDecider::with(&[("risk", json!(0)), ("step_done", json!(0.0))])));
    let result = h.brain.run("t").await;
    assert!(result.status == "unverified" && result.verified_p == Some(0.0));
    let err = result.error.unwrap();
    assert!(err.contains("step_done p=0.00") && err.contains("dry-run"), "{err}");
    assert_eq!(h.n_calls(), 1);
}

fn delayed(step_done: f64) -> FakeDecider {
    let mut d = FakeDecider::with(&[("risk", json!(0)), ("step_done", json!(step_done))]);
    d.delay_s = 0.05;
    d
}

#[tokio::test(flavor = "current_thread")]
async fn early_step_done_ends_task_before_the_next_turn_acts() {
    // The model would click again; step_done already sees the task complete.
    let mut h = make(
        &["click 10 10\n", "click 20 20\ndone \"x\"\n"],
        Opts { cfg: cfg(|c| c.app_response_timeout_s = 0.05), ..Opts::default() }.fake(delayed(0.9)),
    );
    h.brain.cfg.dry_run = false;
    let result = h.brain.run("t").await;
    assert!(result.status == "done" && result.verified_p == Some(0.9) && result.turns == 1, "{result:?}");
    assert!(result.summary.contains("step_done"));
    // The second turn streamed (overlapped) but its click was held, then dropped.
    assert_eq!(h.n_calls(), 2);
    assert_eq!(h.clicks(), 1);
    let cmds: Vec<&str> = result.timings.iter().map(|t| t.command.as_str()).collect();
    assert_eq!(cmds, ["click 10 10"]);
}

#[tokio::test(flavor = "current_thread")]
async fn early_step_done_below_threshold_lets_the_turn_act() {
    let mut h = make(
        &["click 10 10\n", "click 20 20\ndone \"x\"\n"],
        Opts { cfg: cfg(|c| c.app_response_timeout_s = 0.05), ..Opts::default() }.fake(delayed(0.6)),
    );
    h.brain.cfg.dry_run = false;
    let result = h.brain.run("t").await;
    assert!(result.status == "done" && result.turns == 2 && result.summary == "x", "{result:?}");
    assert_eq!(h.clicks(), 2);
}

#[tokio::test(flavor = "current_thread")]
async fn early_step_done_is_off_in_dry_run_and_when_disabled() {
    for (dry, thr) in [(true, Some(0.8)), (false, None)] {
        let mut h = make(
            &["click 10 10\n", "done \"x\"\n"],
            Opts {
                cfg: cfg(|c| {
                    c.app_response_timeout_s = 0.05;
                    c.early_done_threshold = thr;
                }),
                ..Opts::default()
            },
        );
        h.brain.cfg.dry_run = dry;
        let result = h.brain.run("t").await;
        assert!(result.turns == 2 && result.summary == "x", "{result:?}");
    }
}

fn frame(w: u32, h: u32, t: f64, meta: serde_json::Value) -> Frame {
    let mut f = Frame::new(vec![], w, h, t);
    if let serde_json::Value::Object(m) = meta {
        f.meta = m;
    }
    f
}

#[test]
fn small_changes_never_trigger_needs_replan() {
    let h = make(&["done \"x\"\n"], Opts::default());
    let b = &h.brain;
    assert!(b.small_change(&frame(1000, 500, 0.0, json!({"changed_rect": []})), None));
    assert!(b.small_change(&frame(1000, 500, 0.0, json!({"changed_rect": [0, 0, 50, 50]})), None));
    assert!(!b.small_change(&frame(1000, 500, 0.0, json!({"changed_rect": [0, 0, 400, 300]})), None));
    assert!(!b.small_change(&frame(1000, 500, 0.0, json!({})), None));
}

#[test]
fn a_new_window_is_never_a_small_change() {
    let h = make(&["done \"x\"\n"], Opts::default());
    let b = &h.brain;
    let base = frame(1000, 500, 0.0, json!({"windows": 1}));
    let mut f = frame(1000, 500, 1.0, json!({"changed_rect": [10, 10, 40, 20], "windows": 1}));
    assert!(b.small_change(&f, Some(&base)));
    f.meta.insert("windows".into(), json!(2)); // a small dialog opened
    assert!(!b.small_change(&f, Some(&base)));
    let g = frame(1000, 560, 1.0, json!({"changed_rect": [10, 10, 40, 20], "windows": 1})); // the captured area grew
    assert!(!b.small_change(&g, Some(&base)));
}

#[tokio::test(flavor = "current_thread")]
async fn done_with_low_step_done_keeps_going_in_live_mode() {
    let mut h = make(
        &["done \"too early\"\n", "done \"really done\"\n"],
        Opts { cfg: cfg(|c| c.max_turns = 2), ..Opts::default() }
            .fake(FakeDecider::with(&[("risk", json!(0)), ("step_done", json!(0.1))])),
    );
    h.brain.cfg.dry_run = false;
    let result = h.brain.run("t").await;
    assert_eq!(h.n_calls(), 2);
    assert!(h.context(1).contains("not done yet"));
    assert!(result.status == "unverified" && result.error.unwrap().contains("no turns left"));
}

/// Raises a timeout for step_done; otherwise answers like a FakeDecider.
struct TimeoutDecider(FakeDecider);

impl Decider for TimeoutDecider {
    fn name(&self) -> String {
        "timeout".into()
    }
    fn decide<'a>(&'a self, questions: &'a [Question], input: DecideInput) -> BoxFuture<'a, Result<Vec<Answer>>> {
        if questions[0].name == "step_done" {
            return Box::pin(async { Err(Error::new("TimeoutError", "offline test")) });
        }
        self.0.decide(questions, input)
    }
}

#[tokio::test(flavor = "current_thread")]
async fn step_done_timeout_does_not_report_success_or_repeat_an_action() {
    let h = make(
        &["click 10 10\ndone \"selected\"\n"],
        Opts {
            decider: Some(Arc::new(TimeoutDecider(FakeDecider::with(&[("risk", json!(0))])))),
            cfg: cfg(|c| {
                c.dry_run = false;
                c.app_response_timeout_s = 0.01;
            }),
            ..Opts::default()
        },
    );
    let result = h.brain.run("select the row").await;
    assert!(result.status == "unverified" && result.verified_p.is_none(), "{result:?}");
    assert!(result.summary == "selected" && result.error.unwrap().contains("step_done"));
    assert!(h.n_calls() == 1 && h.clicks() == 1);
}

struct NoProbability;

impl Decider for NoProbability {
    fn name(&self) -> String {
        "none".into()
    }
    fn decide<'a>(&'a self, _q: &'a [Question], _i: DecideInput) -> BoxFuture<'a, Result<Vec<Answer>>> {
        Box::pin(async { Ok(vec![Answer::new("step_done", Kind::Predicate, "none")]) })
    }
}

#[tokio::test(flavor = "current_thread")]
async fn missing_step_done_probability_is_unverified() {
    let h = make(
        &["done \"ready\"\n"],
        Opts { decider: Some(Arc::new(NoProbability)), cfg: cfg(|c| c.dry_run = false), ..Opts::default() },
    );
    let result = h.brain.run("check the label").await;
    assert!(result.status == "unverified" && result.verified_p.is_none(), "{result:?}");
}

#[tokio::test(flavor = "current_thread")]
async fn missing_verifier_preserves_dry_run_and_explicit_opt_out() {
    for (dry, verify) in [(true, true), (false, false)] {
        let mut h = make(
            &["done \"ready\"\n"],
            Opts {
                cfg: cfg(|c| {
                    c.dry_run = dry;
                    c.verify_done = verify;
                }),
                ..Opts::default()
            },
        );
        h.brain.decider = None;
        let result = h.brain.run("check the label").await;
        assert!(result.status == "done" && result.verified_p.is_none(), "{result:?}");
    }
}

/// test_frame_wait_budget: the last poll sleeps only for what is left of the
/// deadline, never a full poll period past it. (The Python test patches the
/// event loop clock; the Rust ring polls every 15 ms, so this checks that a
/// short timeout returns on time.)
#[tokio::test(flavor = "current_thread")]
async fn frame_wait_uses_the_remaining_deadline_instead_of_a_full_poll() {
    let ring = FrameRing::default();
    let t0 = Instant::now();
    assert!(ring.wait_for(|_| true, 0.004).await.is_none());
    let waited = t0.elapsed();
    assert!(waited >= Duration::from_millis(4) && waited < Duration::from_millis(15), "{waited:?}");
}
