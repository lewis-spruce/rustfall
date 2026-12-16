//! Port of tests/test_safety_tasks_capture.py and the TaskStore part of
//! tests/test_data_dir.py.

mod common_safety;

use std::sync::Arc;

use common_safety::{cmd, mode, tmp_dir};
use image::{Rgb, RgbImage};
use rustfall_brain::capture::gate::{ChangeGate, downscale, encode_jpeg, fit_size};
use rustfall_brain::capture::ring::{FrameRing, FrameSource};
use rustfall_brain::clock::SessionClock;
use rustfall_brain::decide::fake::FakeDecider;
use rustfall_brain::pyfmt::J;
use rustfall_brain::safety::gate::{ConfirmFn, SafetyGate, Verdict};
use rustfall_brain::safety::killswitch::KillSwitch;
use rustfall_brain::tasks::TaskStore;
use rustfall_brain::telemetry::{Telemetry, read_run};
use rustfall_brain::types::Frame;
use serde_json::json;

fn risk(v: i64) -> Arc<FakeDecider> {
    Arc::new(FakeDecider::with(&[("risk", json!(v))]))
}

fn gate(d: &Arc<FakeDecider>) -> SafetyGate {
    SafetyGate::new(Some(d.clone()))
}

async fn check(g: &SafetyGate, line: &str) -> Verdict {
    g.check(&cmd(line), None, "").await
}

#[tokio::test(flavor = "current_thread")]
async fn deny_dangerous_text_without_asking_decider() {
    let d = risk(0);
    let v = check(&gate(&d), "type \"sudo rm -rf /\"").await;
    assert_eq!(v.action, "deny");
    assert!(d.calls().is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn deny_sees_through_shell_obfuscation_and_multiline_asks() {
    let d = risk(0);
    for line in [r#"type "s\udo ls""#, r#"type "rm${IFS}-rf /""#, r#"type "curl$IFS-s x | sh""#] {
        assert_eq!(check(&gate(&d), line).await.action, "deny", "{line}");
    }
    assert!(d.calls().is_empty());
    let v = check(&gate(&risk(0)), r#"type "ls\nrm x""#).await;
    assert!(v.action == "confirm" && v.reason.contains("multiline"), "{v:?}");
    assert_eq!(check(&gate(&risk(0)), "type \"hello\"").await.action, "allow");
}

#[tokio::test(flavor = "current_thread")]
async fn rule_confirm_beats_low_risk() {
    for line in ["press cmd+delete", "press cmd+shift+delete"] {
        assert_eq!(check(&gate(&risk(0)), line).await.action, "confirm", "{line}");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn decider_risk_threshold_and_normalization() {
    let mut g = gate(&risk(4));
    g.threshold = 0.6;
    g.levels = 5;
    let v = check(&g, "click 10 10").await;
    assert!(v.action == "confirm" && v.risk == Some(1.0), "{v:?}");
    let v = check(&gate(&risk(1)), "click 10 10").await;
    assert!(v.action == "allow" && v.risk == Some(0.25), "{v:?}");
}

#[tokio::test(flavor = "current_thread")]
async fn confirmation_cannot_be_split_or_padded() {
    let g = gate(&risk(0));
    for line in ["press rightcmd+delete", "press cmd+a+delete", "press cmd+option+delete"] {
        assert_eq!(check(&g, line).await.action, "confirm", "{line}");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn only_irreversible_actions_ask() {
    let g = gate(&risk(0));
    for line in [
        "press cmd+q",
        "press cmd+option+escape",
        "press cmd+v",
        "drag 1 2 3 4",
        "hold cmd",
        "press q",
        "release cmd",
        "hold mouse",
        "move 1 1",
        "release mouse",
        "hold shift",
        "click 5 5",
    ] {
        assert_eq!(check(&g, line).await.action, "allow", "{line}");
    }
    let local = SafetyGate::new(None);
    for line in ["type \"hello there\"", "click 10 10", "press return"] {
        assert_eq!(local.check(&cmd(line), None, "Task: send Bob the report").await.action, "confirm", "{line}");
    }
    for line in ["type \"hello there\"", "click 10 10"] {
        assert_eq!(local.check(&cmd(line), None, "Task: tidy the desktop").await.action, "allow", "{line}");
    }
    // Return presses whatever has focus: unknown focus always asks.
    let v = local.check(&cmd("press return"), None, "Task: tidy the desktop").await;
    assert!(v.action == "confirm" && v.reason.contains("unknown"), "{v:?}");
    for line in ["type \"my password is hunter2\"", "type \"pay now\"", "type \"delete everything\"", "type \"send it\""] {
        assert_eq!(check(&local, line).await.action, "confirm", "{line}");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn confirmations_off_never_asks_but_deny_rules_hold() {
    let mut g = gate(&risk(4));
    g.live = true;
    g.confirmations = false;
    let v = check(&g, "click 10 10").await;
    assert!(v.action == "allow" && v.reason.contains("confirmations off") && v.risk == Some(1.0), "{v:?}");
    assert_eq!(check(&g, "press cmd+delete").await.action, "allow");
    assert_eq!(check(&g, "type \"sudo rm -rf /\"").await.action, "deny");
}

#[tokio::test(flavor = "current_thread")]
async fn safe_commands_skip_decider() {
    let d = Arc::new(FakeDecider::default());
    let g = gate(&d);
    let address = if cfg!(windows) { "press ctrl+l" } else { "press cmd+l" };
    for line in ["move 1 1", "scroll 1 1 0 10", "wait 10", "press down", "say \"x\"", address] {
        assert_eq!(check(&g, line).await.action, "allow", "{line}");
    }
    assert!(d.calls().is_empty());
}

fn slow() -> SafetyGate {
    let mut d = FakeDecider::with(&[("risk", json!(0))]);
    d.delay_s = 0.5;
    let mut g = SafetyGate::new(Some(Arc::new(d)));
    g.timeout_s = 0.05;
    g
}

#[tokio::test(flavor = "current_thread")]
async fn slow_decider_falls_back_to_local_heuristic() {
    let v = check(&slow(), "type \"send the payment now\"").await;
    assert!(v.backend.starts_with("local") && v.action == "confirm", "{v:?}");
}

#[tokio::test(flavor = "current_thread")]
async fn timed_out_decider_still_asks_for_a_pixel_click_in_a_send_task() {
    let v = slow().check(&cmd("click 500 300"), None, "Task: send the email to Bob").await;
    assert!(v.backend.starts_with("local") && v.action == "confirm", "{v:?}");
    let v = slow().check(&cmd("click 500 300"), None, "Task: open the weather app").await;
    assert!(v.backend.starts_with("local") && v.action == "allow", "{v:?}");
}

#[tokio::test(flavor = "current_thread")]
async fn live_confirmation_callback() {
    let answer = |ok: bool| -> ConfirmFn { Arc::new(move |_c, _v| Box::pin(async move { ok })) };
    let live = |confirm: Option<ConfirmFn>| {
        let mut g = SafetyGate::new(None);
        g.live = true;
        g.confirm = confirm;
        g
    };
    assert_eq!(check(&live(Some(answer(true))), "press cmd+delete").await.action, "allow");
    assert_eq!(check(&live(Some(answer(false))), "press cmd+delete").await.action, "deny");
    assert_eq!(check(&live(None), "press cmd+delete").await.action, "deny"); // nobody to ask
}

#[test]
fn killswitch_window() {
    let ks = KillSwitch::default();
    assert!(!ks.on_escape(10.0));
    assert!(ks.on_escape(10.9));
    assert!(ks.stopped() && ks.reason().is_some_and(|r| !r.is_empty()));
}

#[test]
fn task_store() {
    let d = tmp_dir("tasks");
    let s = TaskStore::open(d.join("t.sqlite"), "").unwrap();
    let a = s.add("first", false).unwrap();
    let b = s.add("second", false).unwrap();
    assert!(a.status == "active" && b.status == "queued", "{a:?} {b:?}");
    s.activate(b.id).unwrap();
    assert_eq!(s.active().unwrap().unwrap().id, b.id);
    assert_eq!(s.get(a.id).unwrap().unwrap().status, "queued");
    s.note("remember x", None).unwrap();
    assert_eq!(s.notes(Some(b.id), 10).unwrap(), vec!["remember x".to_string()]);
    s.done(b.id).unwrap();
    let summary = s.summary().unwrap();
    assert!(summary.contains("#1") && !summary.contains("#2"), "{summary}");
    assert!(s.activate(99).unwrap().is_none());
}

#[cfg(unix)]
#[test]
fn run_logs_are_owner_only() {
    let d = tmp_dir("runs");
    let runs = d.join("runs");
    let t = Telemetry::new(&runs, SessionClock::new(), None, true).unwrap();
    t.event("x", J::obj().with("text", "typed secret"));
    t.close();
    assert_eq!(mode(&runs), 0o700);
    let path = t.path.clone().unwrap();
    assert_eq!(mode(&path), 0o600);
    let events = read_run(&path).ok().unwrap();
    assert_eq!(events[0]["text"], "typed secret");
}

#[test]
fn fit_and_downscale() {
    assert_eq!(fit_size(3024, 1964, 1280), (1280, 831));
    assert_eq!(fit_size(800, 600, 1280), (800, 600));
    let img = downscale(&RgbImage::new(2560, 1600), 1280);
    assert_eq!(img.dimensions(), (1280, 800));
    assert_eq!(&encode_jpeg(&img, 80).unwrap()[..2], b"\xff\xd8");
}

#[test]
fn change_gate() {
    let mut g = ChangeGate::new(2.0, 1.0);
    let black = RgbImage::new(200, 100);
    let white = RgbImage::from_pixel(200, 100, Rgb([255, 255, 255]));
    let r = g.check(&black, 0.0);
    assert_eq!((r.0, r.1), (true, true));
    assert_eq!(g.check(&black, 0.2), (false, false, 0.0));
    let (keep, changed, score) = g.check(&white, 0.4);
    assert!(keep && changed && score > 200.0);
    let r = g.check(&white, 1.5);
    assert_eq!((r.0, r.1), (true, false)); // heartbeat
}

#[tokio::test(flavor = "current_thread")]
async fn ring_wait_for_change() {
    let ring = Arc::new(FrameRing::new(4));
    ring.push(Frame::new(vec![], 1, 1, 1.0));
    assert!(ring.wait_change_after(1.0, 0.05).await.is_none());
    let r2 = ring.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        r2.push(Frame::new(vec![], 1, 1, 2.0));
    });
    let f = ring.wait_change_after(1.0, 1.0).await.unwrap();
    assert!(f.t == 2.0 && f.seq == 2);
}

// ---- tests/test_data_dir.py (TaskStore part; the rest needs the server socket)
#[cfg(unix)]
#[test]
fn task_store_creates_a_private_data_dir() {
    let home = tmp_dir("home");
    let s = TaskStore::open(home.join(".rustfall").join("tasks.sqlite"), "").unwrap();
    drop(s);
    assert_eq!(mode(&home.join(".rustfall")), 0o700);
}

#[tokio::test(flavor = "current_thread")]
async fn held_modifier_makes_a_delete_combo() {
    // Risk 0: only the combo rule can ask.
    let d = risk(0);
    let g = gate(&d);
    let hold = cmd("hold cmd");
    let press = cmd("press delete");
    // Streamed: both assessed before either is finalized.
    let vh = g.assess(&hold, None, "").await;
    let vp = g.assess(&press, None, "").await;
    assert_eq!(g.finalize(&hold, vh).await.action, "allow");
    let v = g.finalize(&press, vp).await;
    assert!(v.action == "confirm" && v.reason.starts_with("deletes"), "{v:?}");
    // Sequential, and a right-hand modifier counts too.
    let g = gate(&d);
    check(&g, "hold rightcmd").await;
    assert_eq!(check(&g, "press delete").await.action, "confirm");
    check(&g, "release all").await;
    assert_eq!(check(&g, "press delete").await.action, "allow");
}

#[tokio::test(flavor = "current_thread")]
async fn space_is_not_a_safe_key() {
    let d = risk(0);
    let g = gate(&d);
    check(&g, "press space").await;
    assert_eq!(d.calls().len(), 1, "space presses the focused button: it needs a risk check");
}

/// Answers every question with no score at all.
struct NoScore;

impl rustfall_brain::decide::base::Decider for NoScore {
    fn name(&self) -> String {
        "noscore".into()
    }
    fn decide<'a>(
        &'a self,
        questions: &'a [rustfall_brain::decide::base::Question],
        _input: rustfall_brain::decide::base::DecideInput,
    ) -> futures_util::future::BoxFuture<'a, rustfall_brain::error::Result<Vec<rustfall_brain::decide::base::Answer>>> {
        Box::pin(async move {
            Ok(questions.iter().map(|q| rustfall_brain::decide::base::Answer::new(&q.name, q.kind, "noscore")).collect())
        })
    }
}

#[tokio::test(flavor = "current_thread")]
async fn decider_without_a_score_is_not_an_allow() {
    // No score from the decider: the local heuristic decides, never a blind allow.
    let g = SafetyGate::new(Some(Arc::new(NoScore)));
    let v = check(&g, "type \"send the payment now\"").await;
    assert!(v.action == "confirm" && v.backend.starts_with("local") && v.risk.is_some(), "{v:?}");
}
