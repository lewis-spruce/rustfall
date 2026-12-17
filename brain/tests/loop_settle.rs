//! Frame settle: wait for a stable screen, not the first change, and wake on
//! pushes instead of polling.

use std::sync::Arc;
use std::time::{Duration, Instant};

use rustfall_brain::capture::ring::{FrameRing, FrameSource};
use rustfall_brain::types::Frame;

fn frame(t: f64, changed: bool) -> Frame {
    let mut f = Frame::new(vec![1, 2, 3], 10, 10, t);
    f.changed = changed;
    f
}

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

/// Push a changed frame every `gap` for `n` times, starting after `delay`.
fn push_changes(ring: &Arc<FrameRing>, delay: Duration, gap: Duration, n: usize) -> tokio::task::JoinHandle<()> {
    let ring = ring.clone();
    tokio::spawn(async move {
        tokio::time::sleep(delay).await;
        for i in 0..n {
            ring.push(frame(100.0 + i as f64, true));
            tokio::time::sleep(gap).await;
        }
    })
}

#[tokio::test]
async fn returns_only_after_the_screen_stops_changing() {
    let ring = Arc::new(FrameRing::default());
    let pusher = push_changes(&ring, ms(30), ms(60), 4); // changes at 30, 90, 150, 210 ms
    let t0 = Instant::now();
    let f = ring.wait_stable_after(0.0, 1.0, 0.15, 3.0).await.expect("a change happened");
    let took = t0.elapsed();
    pusher.await.unwrap();
    // Last change at ~210 ms, then 150 ms quiet.
    assert!(took >= ms(340), "returned mid-animation after {took:?}");
    assert!(took < ms(900), "{took:?}");
    assert_eq!(f.t, 103.0, "the newest frame comes back");
}

#[tokio::test]
async fn a_single_change_returns_after_one_quiet_window() {
    let ring = Arc::new(FrameRing::default());
    let pusher = push_changes(&ring, ms(20), ms(10), 1);
    let t0 = Instant::now();
    assert!(ring.wait_stable_after(0.0, 1.0, 0.1, 3.0).await.is_some());
    let took = t0.elapsed();
    pusher.await.unwrap();
    assert!(took >= ms(110) && took < ms(600), "{took:?}");
}

#[tokio::test]
async fn the_cap_bounds_a_screen_that_never_settles() {
    let ring = Arc::new(FrameRing::default());
    let pusher = push_changes(&ring, ms(10), ms(30), 60); // keeps changing for 1.8 s
    let t0 = Instant::now();
    assert!(ring.wait_stable_after(0.0, 1.0, 0.2, 0.5).await.is_some());
    let took = t0.elapsed();
    pusher.abort();
    assert!(took >= ms(450) && took < ms(900), "{took:?}");
}

#[tokio::test]
async fn nothing_changing_gives_up_after_the_first_timeout() {
    let ring = Arc::new(FrameRing::default());
    ring.push(frame(1.0, false)); // an unchanged heartbeat is not a reaction
    let t0 = Instant::now();
    assert!(ring.wait_stable_after(0.0, 0.1, 0.2, 3.0).await.is_none());
    let took = t0.elapsed();
    assert!(took >= ms(90) && took < ms(400), "{took:?}");
}

#[tokio::test]
async fn an_old_change_that_already_settled_returns_at_once() {
    let ring = FrameRing::default();
    ring.push(frame(5.0, true));
    tokio::time::sleep(ms(120)).await;
    let t0 = Instant::now();
    assert!(ring.wait_stable_after(1.0, 1.0, 0.1, 3.0).await.is_some());
    assert!(t0.elapsed() < ms(50), "{:?}", t0.elapsed());
    // A change before `t` is not a reaction.
    assert!(ring.wait_stable_after(9.0, 0.05, 0.1, 3.0).await.is_none());
}

#[tokio::test]
async fn waiters_wake_on_a_push_without_polling() {
    let ring = Arc::new(FrameRing::default());
    let waiter = {
        let ring = ring.clone();
        tokio::spawn(async move {
            let t0 = Instant::now();
            let f = ring.wait_change_after(0.0, 5.0).await;
            (f.is_some(), t0.elapsed())
        })
    };
    tokio::time::sleep(ms(50)).await;
    let pushed = Instant::now();
    ring.push(frame(1.0, true));
    let (got, _) = waiter.await.unwrap();
    assert!(got);
    assert!(pushed.elapsed() < ms(100), "woke late: {:?}", pushed.elapsed());
}

#[tokio::test]
async fn a_late_first_reaction_still_gets_its_quiet_window() {
    let ring = Arc::new(FrameRing::default());
    // First change after 300 ms, then a change every 30 ms until ~600 ms.
    let pusher = push_changes(&ring, ms(300), ms(30), 10);
    let t0 = Instant::now();
    // The cap (200 ms) is shorter than the wait for the first change.
    assert!(ring.wait_stable_after(0.0, 1.0, 0.15, 0.2).await.is_some());
    let took = t0.elapsed();
    pusher.abort();
    assert!(took >= ms(480), "gave up as soon as the screen reacted: {took:?}");
    assert!(took < ms(900), "{took:?}");
}
