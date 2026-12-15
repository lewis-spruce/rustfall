//! Port of tests/test_act.py (the mapping tests live in src/act/mapping.rs,
//! the keyboard-layout tests in src/act/quartz.rs, the input-monitor test in
//! src/act/interrupt.rs and parse_combo_aliases in src/act/keys.rs), plus
//! tests/test_mouse_hold.py.

use std::sync::{Arc, Mutex};

use rustfall_brain::act::events::{HeldState, OsEvent, plan_events, release_all};
use rustfall_brain::act::executor::{CommandSink, DryRunBackend, Executor, InputBackend};
use rustfall_brain::act::keys::{key_code, modifier_flag, parse_combo};
use rustfall_brain::act::mapping::Mapping;
use rustfall_brain::clock::SessionClock;
use rustfall_brain::commands::{Command, LineOpts, Parsed, parse_line};
use rustfall_brain::decide::fake::FakeDecider;
use rustfall_brain::error::{Error, Result};
use rustfall_brain::safety::gate::SafetyGate;
use rustfall_brain::safety::killswitch::KillSwitch;
use rustfall_brain::types::{DisplayGeometry, Frame};

fn retina() -> Mapping {
    Mapping::new(1280, 831, 0.0, 0.0, 1512.0, 982.0)
}

fn line(l: &str) -> Command {
    match parse_line(l, LineOpts::default()) {
        Some(Parsed::Command(c)) => c,
        other => panic!("{l}: {other:?}"),
    }
}

fn plan_with(l: &str, m: &Mapping, held: &mut HeldState) -> Vec<OsEvent> {
    plan_events(&line(l), Some(m), held).unwrap()
}

fn plan(l: &str) -> Vec<OsEvent> {
    plan_with(l, &retina(), &mut HeldState::default())
}

fn flag(name: &str) -> u64 {
    modifier_flag(name).unwrap()
}

fn rt() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap()
}

struct Failing(Arc<Mutex<Vec<OsEvent>>>);

impl InputBackend for Failing {
    fn name(&self) -> &str {
        "failing"
    }
    fn post(&mut self, ev: &OsEvent) -> Result<()> {
        if ev.key.as_deref() == Some("a") {
            return Err(Error::runtime("unavailable"));
        }
        self.0.lock().unwrap().push(ev.clone());
        Ok(())
    }
}

#[test]
fn failed_chord_releases_only_posted_keys() {
    let posted = Arc::new(Mutex::new(Vec::new()));
    let ex = Executor::new(Box::new(Failing(posted.clone())), SessionClock::new(), None, false);
    let r = rt().block_on(ex.execute(&line("press cmd+a"), None));
    assert!(r.is_err());
    let got: Vec<(&str, Option<String>)> = posted.lock().unwrap().iter().map(|e| (e.kind, e.key.clone())).collect();
    assert_eq!(got, vec![("key_down", Some("cmd".into())), ("key_up", Some("cmd".into()))]);
    assert!(ex.held().keys.is_empty());
}

#[test]
fn parse_combo_plus_and_safety() {
    let v = |k: &[&str]| Some(k.iter().map(|s| s.to_string()).collect::<Vec<_>>());
    assert_eq!(parse_combo("+"), None);
    assert_eq!(parse_combo("plus"), v(&["+"]));
    assert_eq!(parse_combo("cmd++"), v(&["cmd", "+"]));
    assert_eq!(parse_combo("cmd+plus"), v(&["cmd", "+"]));
    let gate = SafetyGate::new(None);
    let r = rt();
    assert_eq!(r.block_on(gate.check(&line("press cmd++"), None, "")).action, "allow");
    assert_eq!(r.block_on(gate.check(&line("press cmd+plus"), None, "")).action, "allow");
}

#[test]
fn click_double_and_buttons() {
    let evs = plan("click 100 100 right x2");
    let kinds: Vec<&str> = evs.iter().map(|e| e.kind).collect();
    assert_eq!(kinds, vec!["mouse_move", "mouse_down", "mouse_up", "mouse_down", "mouse_up"]);
    assert!(evs[3].click_state == 2 && evs[1].button == "right");
    let states: Vec<i64> = plan("double 1 1").iter().filter(|e| e.kind == "mouse_down").map(|e| e.click_state).collect();
    assert_eq!(states, vec![1, 2]);
}

#[test]
fn press_combo_flags_and_order() {
    let evs = plan("press cmd+shift+t");
    let got: Vec<(&str, String)> = evs.iter().map(|e| (e.kind, e.key.clone().unwrap())).collect();
    let want: Vec<(&str, String)> = [
        ("key_down", "cmd"),
        ("key_down", "shift"),
        ("key_down", "t"),
        ("key_up", "t"),
        ("key_up", "shift"),
        ("key_up", "cmd"),
    ]
    .iter()
    .map(|(k, n)| (*k, n.to_string()))
    .collect();
    assert_eq!(got, want);
    assert_eq!(evs[2].flags, flag("cmd") | flag("shift"));
    assert_eq!(evs[2].keycode, key_code("t"));
    assert_eq!(evs.last().unwrap().flags, 0);
}

#[test]
fn hold_applies_flags_to_clicks_and_release_all() {
    let m = retina();
    let mut held = HeldState::default();
    assert_eq!(plan_with("hold cmd", &m, &mut held)[0].kind, "key_down");
    assert!(plan_with("hold cmd", &m, &mut held).is_empty());
    let click = plan_with("click 10 10", &m, &mut held);
    assert!(click.iter().all(|e| e.flags == flag("cmd")));
    assert_eq!(held.describe(), "cmd");
    let evs = release_all(&mut held);
    let got: Vec<(&str, Option<String>)> = evs.iter().map(|e| (e.kind, e.key.clone())).collect();
    assert_eq!(got, vec![("key_up", Some("cmd".into()))]);
    assert_eq!(held.describe(), "none");
}

#[test]
fn type_chunks_and_scroll_direction() {
    let evs = plan(&format!("type \"{}\"", "x".repeat(45)));
    let lens: Vec<usize> = evs.iter().map(|e| e.text.as_ref().unwrap().chars().count()).collect();
    assert_eq!(lens, vec![20, 20, 5]);
    let sc = &plan("scroll 10 10 0 400")[1];
    assert!(sc.kind == "scroll" && sc.dy < 0);
    assert_eq!(plan("scroll 10 10 0 -5")[1].dy, 1);
}

#[test]
fn drag_has_down_moves_up() {
    let kinds: Vec<&str> = plan("drag 0 0 100 100").iter().map(|e| e.kind).filter(|k| *k != "sleep").collect();
    assert!(kinds[0] == "mouse_move" && kinds[1] == "mouse_down" && *kinds.last().unwrap() == "mouse_up");
    assert_eq!(kinds.iter().filter(|k| **k == "mouse_drag").count(), 8);
}

#[test]
fn executor_dry_run_records_and_honours_killswitch() {
    rt().block_on(async {
        let ks = Arc::new(KillSwitch::default());
        let backend = DryRunBackend::new();
        let ex = Executor::new(Box::new(backend.clone()), SessionClock::new(), Some(ks.clone()), false);
        let frame = Frame::new(vec![], 1280, 831, 0.0).with_display(DisplayGeometry::new(1, 0.0, 0.0, 1512.0, 982.0, 1.0));
        let r = ex.execute(&line("click 10 10"), Some(&frame)).await.unwrap();
        assert!(r.error.is_none() && !r.injected && backend.posted().len() == 3);
        let r = ex.execute(&line("say \"hi\""), Some(&frame)).await.unwrap();
        assert!(r.events.is_empty());
        ks.trigger("test");
        let r = ex.execute(&line("click 10 10"), Some(&frame)).await.unwrap();
        assert_eq!(r.error.as_deref(), Some("stopped by kill switch"));
    });
}

// ------------------------------------------------------------ test_mouse_hold

fn m_hold() -> Mapping {
    Mapping::new(1280, 800, 0.0, 0.0, 1440.0, 900.0)
}

#[test]
fn mouse_hold_drag_release_events() {
    let m = m_hold();
    let mut held = HeldState::default();
    assert_eq!(plan_with("hold mouse", &m, &mut held)[0].kind, "mouse_down");
    assert_eq!(held.describe(), "mouse:left");
    assert!(plan_with("hold mouse", &m, &mut held).is_empty());
    assert_eq!(plan_with("move 100 100", &m, &mut held)[0].kind, "mouse_drag");
    let up = plan_with("release mouse", &m, &mut held);
    assert!(up[0].kind == "mouse_up" && up[0].describe().contains("cursor"));
    assert_eq!(plan_with("move 100 100", &m, &mut held)[0].kind, "mouse_move");
    plan_with("hold mouse right", &m, &mut held);
    let kinds: Vec<&str> = release_all(&mut held).iter().map(|e| e.kind).collect();
    assert_eq!(kinds, vec!["mouse_up"]);
    assert!(matches!(parse_line("hold mouse sideways", LineOpts::default()), Some(Parsed::Rejected(_))));
}

#[test]
fn mouse_hold_is_risk_checked() {
    let d = Arc::new(FakeDecider::with(&[("risk", serde_json::json!(0))]));
    let gate = SafetyGate::new(Some(d.clone()));
    rt().block_on(gate.check(&line("hold mouse"), None, ""));
    let calls = d.calls();
    assert!(!calls.is_empty());
    assert_eq!(calls[0].questions, vec!["risk".to_string()]);
}
