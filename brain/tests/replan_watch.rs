//! needs_replan must not fire on the page loading after the agent's own
//! navigation or `wait`, nor cut a reply that has not produced a full line.
//! Offline: a scripted decider says every change is a stale plan.

mod common_brain;

use std::time::Duration;

use common_brain::{Opts, make};
use rustfall_brain::brain::BrainConfig;
use rustfall_brain::decide::fake::FakeDecider;
use rustfall_brain::types::Frame;
use serde_json::json;

fn opts(delay: f64) -> Opts {
    Opts {
        delay,
        chunk: 5,
        cfg: BrainConfig {
            max_turns: 2,
            replan_check: Some(true),
            dry_run: false,
            verify_done: false,
            early_done_threshold: None,
            app_response_timeout_s: 0.05,
            ..BrainConfig::default()
        },
        ..Opts::default()
    }
    .fake(FakeDecider::with(&[("risk", json!(0)), ("step_done", json!(0.9)), ("needs_replan", json!(1.0))]))
}

/// Push a changed frame every 150 ms between `from` and `to` seconds from now.
fn feed(h: &common_brain::Harness, from: f64, to: f64) -> tokio::task::JoinHandle<()> {
    let (ring, clock) = (h.ring.clone(), h.clock);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs_f64(from)).await;
        let mut left = to - from;
        while left > 0.0 {
            ring.push(Frame::new(vec![], 1280, 831, clock.now()));
            tokio::time::sleep(Duration::from_millis(150)).await;
            left -= 0.15;
        }
    })
}

/// A reply that keeps streaming for about `secs` after its first lines.
fn slow(first: &str, secs: f64) -> String {
    let pad = (secs / 0.02 * 5.0) as usize;
    format!("{first}\n{}\n", "x".repeat(pad))
}

#[tokio::test(flavor = "current_thread")]
async fn the_page_loading_after_our_own_click_is_not_a_stale_plan() {
    let h = make(&[&slow("click 10 10", 2.6), "done \"ok\"\n"], opts(0.02));
    let feeder = feed(&h, 1.3, 2.4);
    let result = h.brain.run("open the page").await;
    feeder.await.unwrap();
    assert_eq!(result.status, "done", "{result:?}");
    assert_eq!(h.n_calls(), 2);
    assert!(!h.context(1).contains("changed unexpectedly"), "turn 2 was not told of a stale plan");
}

#[tokio::test(flavor = "current_thread")]
async fn changes_during_a_wait_line_are_ours() {
    let h = make(&[&slow("wait 1500", 2.0), "done \"ok\"\n"], opts(0.02));
    let feeder = feed(&h, 0.3, 1.4);
    let result = h.brain.run("wait for it").await;
    feeder.await.unwrap();
    assert_eq!(result.status, "done", "{result:?}");
    assert_eq!(h.n_calls(), 2);
    assert!(!h.context(1).contains("changed unexpectedly"));
}

#[tokio::test(flavor = "current_thread")]
async fn a_change_nobody_caused_still_interrupts_after_a_line() {
    // Control: `type` is no navigation; the change lands more than a second after it.
    let h = make(&[&slow("type \"x\"", 3.0), "done \"ok\"\n"], opts(0.02));
    let feeder = feed(&h, 1.4, 2.6);
    let result = h.brain.run("type it").await;
    feeder.await.unwrap();
    assert_eq!(result.turns, 2, "{result:?}");
    assert!(h.context(1).contains("changed unexpectedly"), "{}", h.context(1));
}

#[tokio::test(flavor = "current_thread")]
async fn a_reply_with_no_full_line_yet_is_never_cut() {
    // One long first line, streaming while the screen changes underneath.
    let line = format!("type \"{}\"\n", "y".repeat(300));
    let h = make(&[&line, "done \"ok\"\n"], opts(0.02));
    let feeder = feed(&h, 0.2, 1.0);
    let result = h.brain.run("type it").await;
    feeder.await.unwrap();
    assert!(result.timings.iter().any(|t| t.command.starts_with("type ")), "the line ran: {result:?}");
    assert!(h.kinds().contains(&"unicode"));
}
