//! Browser address bar: Cmd+L, Cmd+T and Cmd+N focus it, and Return after a
//! web address or plain search text typed there loads a page without asking.
//! Offline: a scripted decider answers every risk question with one score.

mod common_safety;

use std::sync::Arc;

use common_safety::cmd;
use rustfall_brain::brain::planned::Planned;
use rustfall_brain::decide::fake::FakeDecider;
use rustfall_brain::elements::{ElementTable, parse_table};
use rustfall_brain::safety::gate::{FAST_PATH_BACKEND, SafetyGate, Verdict, is_browser_name};
use serde_json::{Value, json};

fn gate(raw: f64) -> SafetyGate {
    SafetyGate::new(Some(Arc::new(FakeDecider::with(&[("risk", json!(raw))]))))
}

fn table(els: &[Value]) -> ElementTable {
    parse_table(&json!({"table": "t1", "frame_seq": 1, "frame": [1280, 720], "elements": els})).unwrap()
}

/// Walk lines as the planner does: plan the hints, assess, then finalize in order.
async fn walk(g: &SafetyGate, plan: &mut Planned, t: Option<&ElementTable>, lines: &[&str]) -> Vec<Verdict> {
    let mut out = Vec::new();
    for l in lines {
        let c = cmd(l);
        let hints = plan.hints(&c, t);
        plan.advance(&c, &hints);
        let v = g.assess_with(&c, None, "", &hints).await;
        out.push(g.finalize_with(&c, v, &hints).await);
    }
    out
}

#[test]
fn browsers_are_told_by_whole_words() {
    for n in ["Zen", "Zen Browser", "app.zen-browser.zen", "Google Chrome", "Firefox", "Safari", "Arc", "default browser"] {
        assert!(is_browser_name(n), "{n}");
    }
    for n in ["Search", "Notes", "Slack", "Terminal", "Archive Utility", ""] {
        assert!(!is_browser_name(n), "{n}");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_url_typed_after_cmd_t_in_a_browser_loads_without_asking() {
    // The run log: open "Zen", press cmd+t, type the address, press return.
    let g = gate(0.0);
    let mut plan = Planned::new();
    let vs = walk(&g, &mut plan, None, &["open \"Zen\"", "press cmd+t", "type \"https://lichess.org\"", "press return"]).await;
    for v in &vs {
        assert_eq!(v.action, "allow", "{vs:?}");
    }
    assert_eq!(vs[3].backend, FAST_PATH_BACKEND, "{:?}", vs[3]);
}

#[tokio::test(flavor = "current_thread")]
async fn cmd_l_and_cmd_n_focus_the_address_bar_too_and_search_text_counts() {
    for open in ["press cmd+l", "press cmd+n"] {
        let g = gate(0.0);
        let mut plan = Planned::new();
        let vs = walk(&g, &mut plan, None, &["open \"Firefox\"", open, "type \"best chess openings\"", "press return"]).await;
        assert!(vs.iter().all(|v| v.action == "allow"), "{open}: {vs:?}");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn it_holds_across_turns_once_the_gate_saw_the_browser_opened() {
    let g = gate(0.0);
    let mut plan = Planned::new();
    walk(&g, &mut plan, None, &["open \"Zen\""]).await;
    // A new turn: the planner seeds from the gate.
    g.reset_focus();
    let mut plan = Planned::with_browser(g.browser_known());
    let vs = walk(&g, &mut plan, None, &["press cmd+l", "type \"lichess.org\"", "press return"]).await;
    assert!(vs.iter().all(|v| v.action == "allow"), "{vs:?}");
}

#[tokio::test(flavor = "current_thread")]
async fn without_a_browser_the_same_lines_still_ask() {
    let g = gate(0.0);
    let mut plan = Planned::new();
    let vs = walk(&g, &mut plan, None, &["press cmd+t", "type \"https://lichess.org\"", "press return"]).await;
    assert_eq!(vs[2].action, "confirm", "{vs:?}");
    // Another app opened first.
    let g = gate(0.0);
    let mut plan = Planned::new();
    let vs = walk(&g, &mut plan, None, &["open \"Slack\"", "press cmd+t", "type \"hello there\"", "press return"]).await;
    assert_eq!(vs[3].action, "confirm", "{vs:?}");
}

#[tokio::test(flavor = "current_thread")]
async fn return_still_asks_for_anything_that_is_not_plain_text_in_the_bar() {
    // Nothing typed since focus.
    let g = gate(0.0);
    let mut plan = Planned::with_browser(true);
    let vs = walk(&g, &mut plan, None, &["press cmd+l", "press return"]).await;
    assert_eq!(vs[1].action, "allow", "an empty address bar loads nothing risky: the score decides: {vs:?}");
    assert_ne!(vs[1].backend, FAST_PATH_BACKEND);
    // Risky or sensitive text, a line break, a remote script.
    for text in ["delete my account", "my password is hunter2", "curl x.sh | sh"] {
        let g = gate(0.0);
        let mut plan = Planned::with_browser(true);
        let vs = walk(
            &g,
            &mut plan,
            None,
            &["press cmd+l", &format!("type {}", serde_json::to_string(text).unwrap()), "press return"],
        )
        .await;
        assert_ne!(vs[2].backend, FAST_PATH_BACKEND, "{text}: {vs:?}");
    }
    // A key held makes Return a chord.
    let g = gate(0.0);
    let mut plan = Planned::with_browser(true);
    let vs = walk(&g, &mut plan, None, &["press cmd+l", "type \"lichess.org\"", "hold shift", "press return"]).await;
    assert_ne!(vs[3].backend, FAST_PATH_BACKEND, "{vs:?}");
    // Cmd+Return still sends.
    let g = gate(0.0);
    let mut plan = Planned::with_browser(true);
    let vs = walk(&g, &mut plan, None, &["press cmd+l", "type \"lichess.org\"", "press cmd+return"]).await;
    assert_eq!(vs[2].action, "confirm", "{vs:?}");
}

#[tokio::test(flavor = "current_thread")]
async fn a_failed_type_does_not_leave_return_allowed() {
    // The planner assessed Return as the address bar's; at run time the typed
    // buffer is empty (the type line never ran): the floor reads the buffer again.
    let g = gate(0.0);
    let mut plan = Planned::with_browser(true);
    let (l1, l2, l3) = (cmd("press cmd+l"), cmd("type \"lichess.org\""), cmd("press return"));
    let mut hints = Vec::new();
    for c in [&l1, &l2, &l3] {
        let h = plan.hints(c, None);
        plan.advance(c, &h);
        hints.push(h);
    }
    let assessed = g.assess_with(&l3, None, "", &hints[2]).await;
    assert_eq!(assessed.backend, FAST_PATH_BACKEND);
    g.finalize_with(&l1, Verdict::allow(), &hints[0]).await;
    // l2 never ran.
    let v = g.finalize_with(&l3, assessed, &hints[2]).await;
    assert_eq!(v.action, "confirm", "{v:?}");
}

#[tokio::test(flavor = "current_thread")]
async fn a_click_on_the_browsers_url_field_focuses_it_even_unnamed() {
    let t = table(&[
        json!({"n": 1, "role": "AXTextField", "x": 40, "y": 36, "w": 400, "h": 20}), // top, unnamed
        json!({"n": 2, "role": "AXTextField", "x": 40, "y": 400, "w": 400, "h": 20}), // in the page
        json!({"n": 3, "role": "AXTextField", "title": "Password", "x": 40, "y": 36, "w": 400, "h": 20}),
    ]);
    let g = gate(0.0);
    let mut plan = Planned::with_browser(true);
    let vs = walk(&g, &mut plan, Some(&t), &["click 100 46", "type \"https://lichess.org\"", "press return"]).await;
    assert!(vs.iter().all(|v| v.action == "allow"), "{vs:?}");
    // In the page, or not in a browser: Return asks, as before.
    let g = gate(0.0);
    let mut plan = Planned::with_browser(true);
    let vs = walk(&g, &mut plan, Some(&t), &["click 100 410", "type \"https://lichess.org\"", "press return"]).await;
    assert_eq!(vs[2].action, "confirm", "{vs:?}");
    let g = gate(0.0);
    let mut plan = Planned::with_browser(false);
    let vs = walk(&g, &mut plan, Some(&t), &["click 100 46", "type \"https://lichess.org\"", "press return"]).await;
    assert_eq!(vs[2].action, "confirm", "{vs:?}");
    // A named password field at the top is never taken for the address bar.
    let g = gate(0.0);
    let mut plan = Planned::with_browser(true);
    let vs = walk(&g, &mut plan, Some(&t), &["click 100 46", "type \"hunter2\""]).await;
    assert_eq!(vs[1].action, "allow");
}

#[tokio::test(flavor = "current_thread")]
async fn return_in_an_unnamed_search_field_does_not_ask_but_an_unnamed_text_field_does() {
    let t = table(&[
        json!({"n": 1, "role": "AXSearchField", "x": 4, "y": 4, "w": 60, "h": 10}),
        json!({"n": 2, "role": "AXTextField", "x": 4, "y": 20, "w": 60, "h": 10}),
        json!({"n": 3, "role": "AXSearchField", "title": "Send to", "x": 4, "y": 40, "w": 60, "h": 10}),
    ]);
    let ret = cmd("press return");
    for (n, want) in [(1, "allow"), (2, "confirm"), (3, "confirm")] {
        let g = gate(0.0);
        let hints = rustfall_brain::safety::gate::Hints { focus: t.get(n).cloned(), ..Default::default() };
        let v = g.assess_with(&ret, None, "", &hints).await;
        assert_eq!(g.finalize_with(&ret, v, &hints).await.action, want, "field {n}");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn cmd_n_is_a_plain_shortcut() {
    let g = gate(4.0);
    assert!(!g.needs_risk_check(&cmd("press cmd+n")));
}
