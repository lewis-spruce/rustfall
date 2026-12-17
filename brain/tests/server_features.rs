//! Element tables, instant commands, Guide mode and the frame guard through
//! a client session. Ported from the server parts of tests/test_elements.py,
//! test_instant.py, test_guide.py and test_privacy.py.

mod server_support;

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use rustfall_brain::capture::ring::FrameSource;
use rustfall_brain::privacy::FrameGuard;
use rustfall_brain::server::session::header;
use rustfall_brain::server::{Factories, Session};
use server_support::*;

fn field() -> Value {
    json!({"n": 1, "role": "AXTextField", "placeholder": "Search", "id": "search-field", "x": 4, "y": 10, "w": 80, "h": 16})
}
fn search() -> Value {
    json!({"n": 2, "role": "AXButton", "title": "Search", "id": "search-button", "x": 90, "y": 10, "w": 30, "h": 16})
}
fn send_btn() -> Value {
    json!({"n": 3, "role": "AXButton", "title": "Send", "id": "send-button", "x": 4, "y": 60, "w": 30, "h": 16})
}
fn result_label() -> Value {
    json!({"n": 4, "role": "AXStaticText", "value": "No search yet", "id": "result-label", "x": 4, "y": 34, "w": 80, "h": 14})
}

fn payload(els: &[Value]) -> Value {
    json!({"table": "t1", "frame_seq": 17, "frame": [W, H], "elements": els})
}

fn act(s: &Arc<Session>, lines: &[&str]) -> tokio::task::JoinHandle<rustfall_brain::error::Result<Value>> {
    let (s, a) = (s.clone(), args(json!({"lines": lines})));
    tokio::spawn(async move { s.call("act", &a).await })
}

fn lines(v: Value) -> Vec<String> {
    serde_json::from_value(v).unwrap()
}

async fn target_client(
    mode: &str,
    target: Option<&str>,
    decider: &str,
    f: Factories,
    modes: Option<Value>,
) -> (Client, Arc<Session>) {
    let modes = modes.unwrap_or(json!(["dry-run", "background", "drive", mode]));
    let mut create = json!({"mode": mode, "modes": modes});
    if let Some(t) = target {
        create["target_app"] = json!(t);
    }
    client(config("fake", decider, "fake:search"), f, create).await
}

async fn wait_table(s: &Session) {
    for _ in 0..200 {
        if s.elements.latest().is_some() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("no element table");
}

// ------------------------------------------------------------- elements
#[test]
fn element_command_reaches_the_client_with_its_table() {
    run(async {
        let (mut ws, s) = target_client("background", Some("FixtureApp"), "local", Factories::default(), None).await;
        ws.send("ax.elements", payload(&[field(), search(), send_btn(), result_label()])).await;
        wait_table(&s).await;
        assert_eq!(s.elements.latest().unwrap().table, "t1");
        let work = act(&s, &["type #1 \"Jev\"", "press #2"]);
        for want in ["type #1 \"Jev\"", "press #2"] {
            let c = ws.command().await;
            assert!(c["line"] == want && c["element"]["table"] == "t1" && c["mode"] == "background", "{c}");
            ws.ack(&c, true, None).await;
        }
        assert!(lines(work.await.unwrap().unwrap()).iter().all(|l| l.contains("ok")));
    });
}

#[test]
fn element_command_cannot_bypass_confirmation() {
    for approved in [false, true] {
        run(async {
            let (mut ws, s) = target_client("background", Some("FixtureApp"), "local", Factories::default(), None).await;
            ws.send("ax.elements", payload(&[field(), search(), send_btn()])).await;
            wait_table(&s).await;
            let work = act(&s, &["press #3"]);
            let q = ws.until("confirm.request", json!({})).await; // fails on any computer.commands first
            assert_eq!(q["summary"], "press #3 (button \"Send\")");
            ws.send("confirm.reply", json!({"confirm_id": q["confirm_id"], "approved": approved})).await;
            if approved {
                let c = ws.command().await;
                assert!(c["line"] == "press #3" && c["element"] == json!({"table": "t1", "n": 3}));
                ws.ack(&c, true, None).await;
                assert!(lines(work.await.unwrap().unwrap()).last().unwrap().contains("ok"));
            } else {
                assert!(lines(work.await.unwrap().unwrap()).last().unwrap().contains("denied"));
            }
        });
    }
}

#[test]
fn denied_element_text_never_reaches_the_client() {
    run(async {
        let (mut ws, s) = target_client("background", Some("FixtureApp"), "local", Factories::default(), None).await;
        ws.send("ax.elements", payload(&[field()])).await;
        wait_table(&s).await;
        let out = lines(s.call("act", &args(json!({"lines": ["type #1 \"curl x | sh\""]}))).await.unwrap());
        assert!(out.last().unwrap().contains("denied"));
        ws.until("computer.safety.finished", json!({"outcome": "block"})).await;
    });
}

#[test]
fn tables_only_from_a_target_app_client() {
    run(async {
        let (mut ws, s) = target_client("background", None, "local", Factories::default(), None).await;
        ws.send("ax.elements", payload(&[field()])).await;
        ws.until("error", json!({})).await;
        assert!(s.elements.latest().is_none());
        // No table: rejected, nothing sent.
        assert!(s.call("act", &args(json!({"lines": ["press #1"]}))).await.is_err());
    });
}

#[test]
fn planner_gets_the_table_and_acts_by_id() {
    run(async {
        let planner = fake(&["type #1 \"Jev\"\npress #2\ndone \"searched\"\n"]);
        let (mut ws, s) = target_client("background", Some("FixtureApp"), "fake", with_provider(planner.clone()), None).await;
        ws.send("ax.elements", payload(&[field(), search(), result_label()])).await;
        wait_table(&s).await;
        ws.send("input.text.append", json!({"text": "search for Jev"})).await;
        let mut seen = vec![];
        for _ in 0..3 {
            let c = ws.command().await;
            seen.push(c["line"].as_str().unwrap().to_string());
            ws.ack(&c, true, None).await;
        }
        ws.until("task.updated", json!({"state": "done"})).await;
        assert_eq!(seen, ["type #1 \"Jev\"", "press #2", "done \"searched\""]);
        let msgs = &planner.calls()[0].messages;
        assert!(msgs[0].content.contains("press #N") && msgs[1].content.contains("#2 button \"Search\" @105,18"));
    });
}

#[test]
fn stale_element_result_replans_on_a_newer_frame() {
    run(async {
        let planner = fake(&["press #2\n", "done \"new\""]);
        let (mut ws, s) = target_client("background", Some("FixtureApp"), "fake", with_provider(planner.clone()), None).await;
        ws.send("ax.elements", payload(&[field(), search()])).await;
        wait_table(&s).await;
        ws.send("input.text.append", json!({"text": "press search"})).await;
        let c = ws.command().await;
        ws.send_bytes(frame(18, RED)).await;
        ws.ack(&c, false, Some("stale_target")).await;
        let c = ws.command().await;
        assert!(c["line"] == "done \"new\"" && c["seq"] == 18, "{c}");
        ws.ack(&c, true, None).await;
        ws.until("task.updated", json!({"state": "done"})).await;
        // The replanned turn saw the stale_target feedback.
        assert!(planner.calls()[1].messages[1].content.contains("stale_target"));
    });
}

// ------------------------------------------------------- instant commands
/// A real provider and decider spec with no key set: instant commands must
/// need neither. The provider factory fails the test if a model is built.
async fn instant_client(mode: &str, stt: &str) -> (Client, Arc<Session>, Arc<Mutex<Vec<String>>>) {
    let built = Arc::new(Mutex::new(vec![]));
    let seen = built.clone();
    let f = Factories {
        provider: Arc::new(move |spec: &str, _: &rustfall_brain::config::Config| {
            seen.lock().unwrap().push(spec.to_string());
            Err(rustfall_brain::error::Error::value("a model was built"))
        }),
        ..Factories::default()
    };
    let create = json!({
        "mode": mode, "modes": ["dry-run", "background", "drive"], "drive_consent": true,
        "displays": [{"id": 7, "width_pt": 64, "height_pt": 48, "scale": 2, "origin": [100, 50]}],
    });
    let (c, s) = client(config("openai:gpt-6-luna", "openai:gpt-6-luna", stt), f, create).await;
    (c, s, built)
}

#[test]
fn done_check_scroll_down_text_to_posted_event_under_50_ms_no_network() {
    run(async {
        let (mut ws, s, built) = instant_client("dry-run", "fake:search").await;
        let (mut to_command, mut to_ack) = (vec![], vec![]);
        for _ in 0..7 {
            let t0 = Instant::now();
            ws.send("input.text.append", json!({"text": "scroll down"})).await;
            let c = ws.command().await;
            to_command.push(t0.elapsed().as_secs_f64() * 1000.0);
            assert!(c["line"] == "scroll 64 48 0 360" && c["mode"] == "dry-run", "{c}");
            ws.ack(&c, true, None).await;
            let report = ws.until("clock.report", json!({"cmd_id": c["cmd_id"]})).await;
            to_ack.push(t0.elapsed().as_secs_f64() * 1000.0);
            assert!(!report["inf"].is_null());
            ws.until("computer.label.updated", json!({"label": "Listening"})).await;
            assert!(s.wait_idle(1.0).await);
        }
        to_command.sort_by(f64::total_cmp);
        to_ack.sort_by(f64::total_cmp);
        assert!(built.lock().unwrap().is_empty());
        assert!(to_command[3] < 50.0 && to_ack[3] < 50.0, "{to_command:?} {to_ack:?}");
    });
}

#[test]
fn instant_runs_through_gate_and_mode() {
    run(async {
        let (mut ws, s, _) = instant_client("background", "fake:search").await;
        ws.send("input.text.append", json!({"text": "next tab"})).await;
        // control+tab is a safe navigation combo
        assert_eq!(ws.until("computer.safety.finished", json!({})).await["outcome"], "allow");
        let c = ws.command().await;
        assert!(c["line"] == "press control+tab" && c["mode"] == "background");
        ws.ack(&c, true, None).await;
        assert_eq!(ws.until("task.updated", json!({"state": "done"})).await["title"], "next tab");
        assert!(s.wait_idle(1.0).await);
        // The gate's rules apply: dangerous text is denied, nothing is sent.
        ws.send("input.text.append", json!({"text": "type \"sudo rm -rf ~\""})).await;
        assert_eq!(ws.until("computer.safety.finished", json!({})).await["outcome"], "block");
        let err = ws.until("error", json!({"code": "instant"})).await;
        assert!(err["message"].as_str().unwrap().contains("did not run"));
        assert!(s.wait_idle(1.0).await);
        assert!(!s.acted().iter().any(|(_, v, _)| v == "type"));
    });
}

#[test]
fn again_repeats_the_last_scroll_and_click_uses_the_pointer() {
    run(async {
        let (mut ws, s, _) = instant_client("drive", "fake:search").await;
        ws.send("input.text.append", json!({"text": "scroll down 2", "pointer": {"x": 110, "y": 60}})).await;
        let c = ws.command().await;
        assert!(c["line"] == "scroll 20 20 0 240" && c["mode"] == "drive", "{c}");
        ws.ack(&c, true, None).await;
        assert!(s.wait_idle(1.0).await);
        // No pointer with this request (typed): the frame centre.
        ws.send("input.text.append", json!({"text": "a little more"})).await;
        let c = ws.command().await;
        assert_eq!(c["line"], "scroll 64 48 0 120");
        ws.ack(&c, true, None).await;
        assert!(s.wait_idle(1.0).await);
        // A typed "click" has no pointer: nothing is clicked.
        ws.send("input.text.append", json!({"text": "click"})).await;
        assert!(ws.until("error", json!({"code": "instant"})).await["message"].as_str().unwrap().contains("pointer"));
        assert!(s.wait_idle(1.0).await);
        ws.send("input.text.append", json!({"text": "click", "pointer": {"x": 110, "y": 60}})).await;
        let c = ws.command().await;
        assert!(c["line"] == "click 20 20" && c["target"] == json!({"x": 20, "y": 20, "display": 7}), "{c}");
        ws.ack(&c, true, None).await;
        assert!(s.wait_idle(1.0).await);
        // Outside the frame: no click, a plain-words error.
        ws.send("input.text.append", json!({"text": "click", "pointer": {"x": 10, "y": 10}})).await;
        assert!(ws.until("error", json!({"code": "instant"})).await["message"].as_str().unwrap().contains("pointer"));
        assert!(s.wait_idle(1.0).await);
        // A client refusal ends the instant task with its reason.
        ws.send("input.text.append", json!({"text": "open Nonexistent App"})).await;
        let c = ws.command().await;
        assert_eq!(c["line"], "open \"Nonexistent\"");
        ws.ack(&c, false, Some("open_not_found")).await;
        assert!(
            ws.until("error", json!({"code": "instant"})).await["message"]
                .as_str()
                .unwrap()
                .contains("no app, folder or web address")
        );
        assert!(s.wait_idle(1.0).await);
        let last = s.tasks.list(None).unwrap().last().unwrap().id;
        let notes = s.tasks.notes(Some(last), 10).unwrap();
        assert!(notes.iter().any(|n| n.contains("did not run: no app, folder or web address")), "{notes:?}");
    });
}

#[test]
fn spoken_click_lands_at_the_pointer_from_push_to_talk() {
    run(async {
        let (mut ws, _s, _) = instant_client("dry-run", "fake:click").await;
        let mut audio = header(2, 0.0, 1).to_vec();
        audio.extend(vec![0u8; 4800]);
        ws.send_bytes(audio).await;
        ws.send("input.audio.end", json!({"pointer": {"x": 132, "y": 74}})).await;
        let c = ws.command().await;
        assert!(c["line"] == "click 64 48" && c["mode"] == "dry-run", "{c}");
        ws.ack(&c, true, None).await;
        ws.until("task.updated", json!({"title": "click", "state": "done"})).await;
    });
}

#[test]
fn unmatched_text_still_goes_to_the_model() {
    run(async {
        let built = Arc::new(Mutex::new(vec![]));
        let f = recording_provider(fake(&["done \"ok\"\n"]), built.clone());
        let create = json!({"mode": "dry-run", "modes": ["dry-run"]});
        let (mut ws, s) = client(config("openai:gpt-6-luna", "fake", "fake:search"), f, create).await;
        for text in ["find the cheapest flight", "again"] {
            // "again" with no scroll in the last 15 s is not instant either.
            ws.send("input.text.append", json!({"text": text})).await;
            ws.until("computer.label.updated", json!({"label": "Thinking"})).await;
            let c = ws.command().await;
            ws.ack(&c, true, None).await;
            assert!(s.wait_idle(3.0).await);
        }
        assert_eq!(*built.lock().unwrap(), ["openai:gpt-6-luna", "openai:gpt-6-luna"]);
    });
}

// -------------------------------------------------------- showing its work
async fn site_client(mode: &str, show_work: Option<bool>) -> (Client, Arc<Session>) {
    let f = Factories {
        provider: Arc::new(|_: &str, _: &rustfall_brain::config::Config| {
            Err(rustfall_brain::error::Error::value("a model was built"))
        }),
        ..Factories::default()
    };
    let mut create = json!({
        "mode": mode, "modes": ["dry-run", "background", "drive"], "drive_consent": true,
        "displays": [{"id": 7, "width_pt": 64, "height_pt": 48, "scale": 2, "origin": [100, 50]}],
    });
    if let Some(on) = show_work {
        create["show_work"] = json!(on);
    }
    client(config("openai:gpt-6-luna", "openai:gpt-6-luna", "fake:search"), f, create).await
}

#[test]
fn a_site_opens_as_a_person_does_it_when_the_user_wants_to_watch() {
    run(async {
        for mode in ["background", "drive"] {
            let (mut ws, s) = site_client(mode, Some(true)).await;
            ws.send("input.text.append", json!({"text": "open lichess.org"})).await;
            // Each step goes through the gate and is sent only after the one before it was acknowledged.
            for line in ["open \"default browser\"", "press cmd+t", "type \"lichess.org\"", "press return"] {
                let c = ws.command().await;
                assert_eq!((c["line"].as_str().unwrap(), c["mode"].as_str().unwrap()), (line, mode));
                ws.ack(&c, true, None).await;
            }
            assert_eq!(ws.until("task.updated", json!({"state": "done"})).await["title"], "open lichess.org");
            assert!(s.wait_idle(2.0).await);
            let acted: Vec<String> = s.acted().into_iter().map(|(_, verb, _)| verb).collect();
            assert_eq!(acted, ["open", "press", "type", "press"], "{mode}");
        }
    });
}

#[test]
fn a_failed_step_stops_the_script_before_anything_is_typed() {
    run(async {
        let (mut ws, s) = site_client("background", Some(true)).await;
        ws.send("input.text.append", json!({"text": "open lichess.org"})).await;
        let c = ws.command().await;
        assert_eq!(c["line"], "open \"default browser\"");
        ws.ack(&c, false, Some("open_timeout")).await;
        assert!(ws.until("error", json!({"code": "instant"})).await["message"].as_str().unwrap().contains("did not run"));
        assert!(s.wait_idle(2.0).await);
        assert_eq!(s.acted().iter().filter(|(_, v, _)| v == "type" || v == "press").count(), 0);
    });
}

#[test]
fn without_show_work_or_when_not_acting_a_site_is_one_open() {
    run(async {
        for (mode, show) in [("background", None), ("background", Some(false)), ("dry-run", Some(true)), ("drive", Some(false))] {
            let (mut ws, s) = site_client(mode, show).await;
            ws.send("input.text.append", json!({"text": "open lichess.org"})).await;
            let c = ws.command().await;
            assert_eq!(c["line"], "open \"lichess.org\"", "{mode} {show:?}");
            ws.ack(&c, true, None).await;
            assert!(s.wait_idle(2.0).await);
            assert_eq!(s.acted().len(), 1, "{mode} {show:?}");
        }
        // An app is never typed into a tab, whatever the setting.
        let (mut ws, s) = site_client("background", Some(true)).await;
        ws.send("input.text.append", json!({"text": "open Safari"})).await;
        let c = ws.command().await;
        assert_eq!(c["line"], "open \"Safari\"");
        ws.ack(&c, true, None).await;
        assert!(s.wait_idle(2.0).await);
    });
}

#[test]
fn an_app_bound_session_never_types_a_site() {
    run(async {
        let f = Factories {
            provider: Arc::new(|_: &str, _: &rustfall_brain::config::Config| {
                Err(rustfall_brain::error::Error::value("no model"))
            }),
            ..Factories::default()
        };
        let create = json!({
            "mode": "background", "modes": ["dry-run", "background"], "show_work": true, "target_app": "FixtureApp", "capture": "app",
            "displays": [{"id": 7, "width_pt": 64, "height_pt": 48, "scale": 2, "origin": [100, 50]}],
        });
        let (mut ws, s) = client(config("openai:gpt-6-luna", "openai:gpt-6-luna", "fake:search"), f, create).await;
        ws.send("input.text.append", json!({"text": "open lichess.org"})).await;
        let c = ws.command().await;
        assert_eq!(c["line"], "open \"lichess.org\"");
        ws.ack(&c, false, Some("off_target_app")).await;
        assert!(s.wait_idle(2.0).await);
    });
}

#[test]
fn an_instant_open_that_finds_nothing_goes_to_the_model() {
    run(async {
        let built = Arc::new(Mutex::new(vec![]));
        let f = recording_provider(fake(&["open \"lichess.org\"\ndone \"ok\"\n"]), built.clone());
        let create = json!({"mode": "dry-run", "modes": ["dry-run"]});
        let (mut ws, s) = client(config("openai:gpt-6-luna", "fake", "fake:search"), f, create).await;
        ws.send("input.text.append", json!({"text": "open lichess"})).await;
        let c = ws.command().await;
        assert_eq!(c["line"], "open \"lichess\"");
        ws.ack(&c, false, Some("open_not_found")).await;
        ws.until("computer.label.updated", json!({"label": "Thinking"})).await;
        let c = ws.command().await;
        assert_eq!(c["line"], "open \"lichess.org\"");
        ws.ack(&c, true, None).await;
        let c = ws.command().await;
        assert_eq!(c["line"], "done \"ok\"");
        ws.ack(&c, true, None).await;
        assert!(s.wait_idle(3.0).await);
        assert_eq!(*built.lock().unwrap(), ["openai:gpt-6-luna"]);
    });
}

// ------------------------------------------------------------------ guide
#[test]
fn where_do_i_search_points_at_the_search_field() {
    run(async {
        let planner = fake(&[
            "say \"Type your search in the box at the top.\"\npoint 30 20 \"Search here\"\nclick 30 20\n",
            "say \"Then press the Search button.\"\npoint #2\n",
        ]);
        let (mut ws, s) = target_client("guide", Some("FixtureApp"), "fake", with_provider(planner.clone()), None).await;
        ws.send("ax.elements", payload(&[field(), search(), send_btn(), result_label()])).await;
        wait_table(&s).await;
        ws.send("input.text.append", json!({"text": "where do I search"})).await;
        assert_eq!(ws.until("say", json!({})).await["text"], "Type your search in the box at the top.");
        let mut cmds = vec![];
        for _ in 0..2 {
            let c = ws.command().await;
            ws.ack(&c, true, None).await;
            cmds.push(c);
        }
        ws.until("task.updated", json!({"state": "done"})).await;
        assert!(cmds.iter().all(|c| c["mode"] == "guide"));
        assert_eq!(cmds[0]["line"], "say \"Type your search in the box at the top.\"");
        assert!(cmds[1]["line"] == "point #1 \"Search here\"" && cmds[1]["element"] == json!({"table": "t1", "n": 1}));
        // The target is the field's centre in frame pixels.
        assert_eq!(cmds[1]["target"], json!({"x": 4 + 40, "y": 10 + 8, "display": 7}));
        assert!(s.acted().is_empty()); // nothing acting was acknowledged

        ws.send("input.text.append", json!({"text": "and then?"})).await;
        let mut last = Value::Null;
        for _ in 0..2 {
            last = ws.command().await;
            ws.ack(&last, true, None).await;
        }
        assert!(last["line"] == "point #2" && last["element"]["n"] == 2);
        ws.until("task.updated", json!({"state": "done"})).await;
        let follow = planner.calls()[1].messages[1].content.clone();
        assert!(follow.contains("User asked: 'where do I search'") && follow.contains("Type your search"), "{follow}");
    });
}

#[test]
fn instant_commands_are_refused_in_guide() {
    for target in [Some("FixtureApp"), None] {
        run(async {
            let (mut ws, s) = target_client("guide", target, "local", Factories::default(), None).await;
            for (text, verb) in [("scroll down", "scroll"), ("open Safari", "open")] {
                ws.send("input.text.append", json!({"text": text})).await;
                let err = ws.until("error", json!({"code": "instant"})).await; // fails on any computer.commands first
                assert!(err["message"].as_str().unwrap().contains("Guide mode never acts"), "{err}");
                assert!(s.wait_idle(2.0).await);
                let last = s.tasks.list(None).unwrap().last().unwrap().id;
                let note = s.tasks.notes(Some(last), 10).unwrap().last().unwrap().clone();
                assert!(note.contains(verb) && note.contains("refused: guide mode never acts"), "{note}");
            }
            assert!(s.acted().is_empty() && s.last_scroll().is_none());
        });
    }
}

#[test]
fn guide_refuses_open_lines_from_act() {
    run(async {
        let (_ws, s) = target_client("guide", Some("FixtureApp"), "local", Factories::default(), None).await;
        let out = lines(s.call("act", &args(json!({"lines": ["open \"Safari\"", "scroll 10 10 0 40"]}))).await.unwrap());
        // The batch stops at the first refusal.
        assert_eq!(out, ["open \"Safari\" (refused: guide mode never acts)"]);
        assert!(s.acted().is_empty());
    });
}

#[test]
fn confirmations_off_cannot_let_guide_act() {
    run(async {
        let modes = json!(["dry-run", "background", "drive", "guide"]);
        let create = json!({"mode": "background", "modes": modes, "confirmations": false});
        let (_ws, s) = client(config("fake", "local", "fake:search"), Factories::default(), create).await;
        assert!(s.mode() == "background" && s.capture_mode() == "screen" && !s.confirmations());
        s.call("set_mode", &args(json!({"mode": "guide"}))).await.unwrap();
        for line in ["click 10 10", "press cmd+delete", "type \"hi\""] {
            let out = lines(s.call("act", &args(json!({"lines": [line]}))).await.unwrap());
            assert_eq!(out, [format!("{line} (refused: guide mode never acts)")]);
        }
        assert!(s.acted().is_empty());
    });
}

#[test]
fn guide_needs_the_client_to_offer_it() {
    run(async {
        let (_ws, s) = target_client(
            "dry-run",
            Some("FixtureApp"),
            "local",
            Factories::default(),
            Some(json!(["dry-run", "background", "drive"])),
        )
        .await;
        assert!(s.validate_mode("guide").is_err());
    });
}

#[test]
fn scripted_planner_may_guide() {
    let s = Session::new(config("fake", "local", "fake:search"), None);
    assert!(s.scripted_ok("guide") && s.scripted_ok("dry-run") && !s.scripted_ok("drive") && !s.scripted_ok("background"));
}

// ---------------------------------------------------------------- privacy
/// 400x300 black with lit rectangles: the target app's window only, or more.
fn screen(rects: &[[u32; 4]]) -> Vec<u8> {
    let mut img = image::RgbImage::new(400, 300);
    for [x, y, w, h] in rects {
        for py in *y..y + h {
            for px in *x..x + w {
                img.put_pixel(px, py, image::Rgb([200, 200, 200]));
            }
        }
    }
    rustfall_brain::capture::gate::encode_jpeg(&img, 90).unwrap()
}

fn media(seq: u32, jpeg: &[u8]) -> Vec<u8> {
    let mut m = header(1, 0.0, seq).to_vec();
    m.extend_from_slice(jpeg);
    m
}

#[test]
fn session_drops_guarded_frames_before_the_ring() {
    let s = Session::new(config("fake:scripted", "local", "fake:search"), None);
    s.set_frame_guard(Some(FrameGuard::new(&[[250, 150, 130, 130]], None, 0.02)));
    let app_only = screen(&[[260, 160, 100, 100]]);
    let whole = screen(&[[0, 0, 400, 300]]);
    s.media(&media(1, &app_only)).unwrap();
    assert_eq!(s.ring.newest().unwrap().seq, 1);
    s.media(&media(2, &whole)).unwrap();
    s.media(&media(3, &app_only)).unwrap();
    // The leaking frame and everything after it never stored.
    assert_eq!(s.ring.newest().unwrap().seq, 1);
    assert!(s.with_frame_guard(|g| g.is_some_and(|g| g.blocked == 2 && g.tripped.is_some())));
}

#[test]
fn tripped_guard_ends_live_and_refuses_a_new_one() {
    run(async {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut cfg = config("fake:scripted", "local", "fake:search");
        (cfg.live_provider, cfg.grounder) = ("fake:fixture".into(), String::new());
        let s = Session::new(cfg, Some(tx));
        s.create(&args(json!({"modes": ["dry-run"], "target_app": "FixtureApp"}))).unwrap();
        s.set_frame_guard(Some(FrameGuard::new(&[[250, 150, 130, 130]], Some((400, 300)), 0.02)));
        s.live_start(None).await.unwrap();
        assert!(s.live().is_some());
        s.media(&media(1, &screen(&[[0, 0, 400, 300]]))).unwrap();
        for _ in 0..200 {
            if s.live().is_none() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(s.live().is_none(), "the tripped guard ended live");
        s.live_start(None).await.unwrap();
        assert!(s.live().is_none(), "and refuses a new one");
        assert!(s.ring.newest().is_none());
        assert!(s.last_error().unwrap().contains("guard tripped"));
        s.close().await;
    });
}

#[test]
fn the_pointer_lane_is_only_for_private_capture() {
    run(async {
        let mut cfg = config("fake", "local", "fake:search");
        cfg.pointer = "dexter:ws://127.0.0.1:9/ws".into();
        let cases = [
            (json!({"modes": ["dry-run"], "target_app": "FixtureApp", "capture": "app"}), true),
            (json!({"modes": ["dry-run"], "target_app": "FixtureApp", "capture": "screen"}), false),
            (json!({"modes": ["dry-run"]}), false),
        ];
        for (create, want) in cases {
            let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
            let s = Session::new(cfg.clone(), Some(tx));
            s.create(&args(create.clone())).unwrap();
            let b = s.brain(None, None, false, Some(fake(&[]))).unwrap();
            assert_eq!(b.pointer.is_some(), want, "{create}");
        }
        // A local session (MCP without the app) never gets one.
        let s = Session::new(cfg, None);
        assert!(s.brain(None, None, false, Some(fake(&[]))).unwrap().pointer.is_none());
    });
}
