//! The v1 session server over real WebSocket frames, in memory (no TCP, no
//! model, no OS input). Ported from tests/test_server.py,
//! test_session_timeout.py, test_disconnect_cleanup.py and the brain side of
//! test_protocol_spec.py.

mod server_support;

use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::sync::{Notify, mpsc};
use tokio_tungstenite::tungstenite::Message;

use rustfall_brain::capture::ring::FrameSource;
use rustfall_brain::commands::{LineOpts, Parsed, parse_line};
use rustfall_brain::decide::fake::FakeDecider;
use rustfall_brain::error::{Error, Result};
use rustfall_brain::providers::base::{Provider, StreamRequest, StreamTiming, TextStream};
use rustfall_brain::server::dispatch::{stale, wire_gate};
use rustfall_brain::server::session::{HEADER_LEN, LocalCapture, MODES, header};
use rustfall_brain::server::{Factories, Hub, Outgoing, Session};
use server_support::*;

fn cmd(line: &str) -> rustfall_brain::commands::Command {
    match parse_line(line, LineOpts::default()) {
        Some(Parsed::Command(c)) => c,
        other => panic!("{line}: {other:?}"),
    }
}

fn act(s: &Arc<Session>, lines: &[&str]) -> tokio::task::JoinHandle<Result<Value>> {
    let (s, a) = (s.clone(), args(json!({"lines": lines})));
    tokio::spawn(async move { s.call("act", &a).await })
}

fn lines(v: Value) -> Vec<String> {
    serde_json::from_value(v).unwrap()
}

/// Streams "click 4", " 6\n", then waits for `ready` before `done "ok"`.
struct Gated {
    ready: Arc<Notify>,
}

impl Provider for Gated {
    fn name(&self) -> String {
        "fake:gated".into()
    }
    fn coordinate_space(&self) -> &str {
        "pixels"
    }
    fn timing(&self) -> Option<StreamTiming> {
        None
    }
    fn stream(&self, _req: StreamRequest) -> TextStream {
        let ready = self.ready.clone();
        Box::pin(async_stream::stream! {
            yield Ok("click 4".to_string());
            yield Ok(" 6\n".to_string());
            ready.notified().await;
            yield Ok("done \"ok\"".to_string());
        })
    }
}

#[test]
fn streaming_and_audio() {
    run(async {
        let ready = Arc::new(Notify::new());
        let f = with_provider(Arc::new(Gated { ready: ready.clone() }));
        let (mut ws, _s) = client(config("fake", "fake", "fake:search"), f, create("dry-run", json!({}))).await;
        let mut audio = header(2, 0.0, 1).to_vec();
        audio.extend([0u8; 160]);
        ws.send_bytes(audio).await;
        ws.send("input.audio.end", json!({})).await;
        ws.until("task.updated", json!({"title": "search"})).await;
        ws.until("computer.safety.started", json!({})).await;
        ws.until("computer.safety.finished", json!({"outcome": "allow"})).await;
        let c = ws.command().await;
        assert_eq!((c["seq"].clone(), c["target"].clone()), (json!(17), json!({"x": 4, "y": 6, "display": 7})));
        ws.ack(&c, true, None).await;
        assert!(ws.until("clock.report", json!({})).await["disp"].as_f64().unwrap() >= 0.0);
        ready.notify_one();
        let c = ws.command().await;
        ws.ack(&c, true, None).await;
        ws.until("task.updated", json!({"state": "done"})).await;
    });
}

#[test]
fn nack_stops_pending_and_requires_fresh_frame() {
    run(async {
        let (mut ws, s) = client(config("fake", "fake", "fake:search"), Factories::default(), create("dry-run", json!({}))).await;
        ws.send("input.text.append", json!({"text": "test"})).await;
        ws.command().await;
        ws.send("computer.input.nack", json!({"scope": "user-input", "cmd_ids": []})).await;
        ws.until("computer.label.updated", json!({"label": "Paused"})).await;
        ws.until("task.updated", json!({"state": "stopped"})).await;
        assert!(s.pending_count() == 0 && !s.busy());
        ws.send("input.text.append", json!({"text": "retry"})).await;
        ws.until("computer.label.updated", json!({"label": "Thinking"})).await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        ws.send_bytes(frame(18, WHITE)).await;
        assert_eq!(ws.command().await["seq"], 18);
    });
}

#[test]
fn held_modifier_runs_without_confirmation_but_delete_asks() {
    run(async {
        let (mut ws, s) =
            client(config("fake", "fake", "fake:search"), Factories::default(), create("background", json!({}))).await;
        // Holding keys is not irreversible: no prompt.
        let batch = ["hold cmd", "press q", "release cmd"];
        let work = act(&s, &batch);
        for line in batch {
            let c = ws.command().await;
            assert_eq!(c["line"], line);
            ws.ack(&c, true, None).await;
        }
        assert!(lines(work.await.unwrap().unwrap()).iter().all(|r| !r.contains("denied")));
        assert!(s.held().is_empty());
        // Deleting still asks, and a no is a no.
        let work = act(&s, &["press cmd+delete"]);
        let q = ws.until("confirm.request", json!({})).await;
        ws.send("confirm.reply", json!({"confirm_id": q["confirm_id"], "approved": false})).await;
        assert!(lines(work.await.unwrap().unwrap()).last().unwrap().contains("denied"));
    });
}

#[test]
fn confirmations_off_never_asks() {
    run(async {
        let (mut ws, s) = client(
            config("fake", "fake", "fake:search"),
            Factories::default(),
            create("background", json!({"confirmations": false})),
        )
        .await;
        assert!(!s.confirmations() && s.capture_mode() == "screen");
        let work = act(&s, &["press cmd+delete"]);
        let c = ws.command().await;
        assert_eq!(c["line"], "press cmd+delete");
        ws.ack(&c, true, None).await;
        assert_eq!(lines(work.await.unwrap().unwrap()), ["press cmd+delete (ok)"]);
    });
}

#[test]
fn consent_confirmation_and_revocation() {
    run(async {
        let (mut ws, s) = client(config("fake", "fake", "fake:search"), Factories::default(), create("dry-run", json!({}))).await;
        assert!(s.call("set_mode", &args(json!({"mode": "drive"}))).await.is_err());
        ws.send("client.state", json!({"drive_consent": true})).await;
        ws.send("bad", json!({})).await;
        ws.until("error", json!({})).await;
        s.call("set_mode", &args(json!({"mode": "drive"}))).await.unwrap();
        let work = act(&s, &["press cmd+delete"]);
        let q = ws.until("confirm.request", json!({})).await;
        ws.send("confirm.reply", json!({"confirm_id": q["confirm_id"], "approved": false})).await;
        assert!(lines(work.await.unwrap().unwrap())[0].contains("denied"));
        let work = act(&s, &["press cmd+delete"]);
        ws.until("confirm.request", json!({})).await;
        ws.send("client.state", json!({"drive_consent": false})).await;
        let err = work.await.unwrap().unwrap_err();
        assert_eq!(err.message, "interrupted");
        ws.until("computer.label.updated", json!({"label": "Paused"})).await;
        assert_eq!(s.pending_count(), 0);
        assert_eq!(s.mode(), "dry-run");
    });
}

#[test]
fn stale_replans() {
    run(async {
        let planner = fake(&["click 2 3\npress space\n", "done \"new\""]);
        let (mut ws, _s) =
            client(config("fake", "fake", "fake:search"), with_provider(planner), create("dry-run", json!({}))).await;
        ws.send("input.text.append", json!({"text": "test"})).await;
        let c = ws.command().await;
        ws.send_bytes(frame(18, RED)).await;
        ws.ack(&c, false, Some("stale_target")).await;
        let c = ws.command().await;
        assert_eq!((c["seq"].clone(), c["line"].clone()), (json!(18), json!("done \"new\"")));
        ws.ack(&c, true, None).await;
        ws.until("task.updated", json!({"state": "done"})).await;
    });
}

#[test]
fn wire_gate_honors_risk_check_off_in_dry_run_only() {
    run(async {
        let mut cfg = config("fake", "fake", "fake:search");
        cfg.risk_check = "off".into();
        let s = Session::new(cfg, None);
        let decider = Arc::new(FakeDecider::with(&[("risk", json!(4))]));
        assert_eq!(s.mode(), "dry-run");
        let gate = wire_gate(&s, Some(decider.clone()));
        assert_eq!(gate.mode, "off");
        let v = gate.check(&cmd("type \"hello\""), None, "").await;
        assert!(v.action == "allow" && decider.calls().is_empty());
    });
}

#[test]
fn wire_gate_still_asks_in_live_modes_with_risk_check_off() {
    // A config file must not turn off the send/delete/pay confirmation when input is real.
    for mode in ["background", "drive"] {
        run(async {
            let mut cfg = config("fake", "fake", "fake:search");
            cfg.risk_check = "off".into();
            let s = Session::new(cfg, None);
            s.set_mode_unchecked(mode);
            let decider = Arc::new(FakeDecider::with(&[("risk", json!(4))]));
            let mut gate = wire_gate(&s, Some(decider.clone()));
            assert!(gate.mode == "mutating" && gate.live);
            let asked = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
            let seen = asked.clone();
            gate.confirm = Some(Arc::new(move |c: rustfall_brain::commands::Command, _v| {
                seen.lock().unwrap().push(c.raw.clone());
                Box::pin(async { false }) as futures_util::future::BoxFuture<'static, bool>
            }));
            let v = gate.check(&cmd("click 10 10"), None, "").await;
            assert!(!decider.calls().is_empty() && *asked.lock().unwrap() == ["click 10 10"]);
            assert!(v.action == "deny" && v.reason.contains("not confirmed"), "{v:?}");
        });
    }
}

#[test]
fn region_freshness() {
    let s = Session::new(config("fake", "fake", "fake:search"), None);
    s.media(&frame(17, WHITE)).unwrap();
    let old = s.ring.newest().unwrap();
    let c = cmd("click 5 5");
    s.media(&frame(18, WHITE)).unwrap();
    assert!(!stale(&c, &old, s.ring.newest().as_ref(), old.t + 2.0));
    s.media(&frame(19, RED)).unwrap();
    assert!(!stale(&c, &old, s.ring.newest().as_ref(), old.t + 1.0));
    assert!(stale(&c, &old, s.ring.newest().as_ref(), old.t + 2.0));
}

async fn close_code(ws: &mut Ws) -> Option<u16> {
    loop {
        match tokio::time::timeout(Duration::from_secs(3), ws.next()).await.ok()?? {
            Ok(Message::Close(Some(f))) => return Some(u16::from(f.code)),
            Ok(Message::Close(None)) | Err(_) => return None,
            Ok(_) => continue,
        }
    }
}

#[test]
fn brain_rejects_browser_origins_and_bad_handshakes() {
    run(async {
        let hub = Hub::new(config("fake", "fake", "fake:search"));
        let mut req = request("/v1/session");
        req.headers_mut().insert("origin", "https://example.invalid".parse().unwrap());
        let err = connect(&hub, req).await.unwrap_err();
        assert!(err.contains("403"), "{err}");
        for bad in ["{}", r#"{"type":"session.create","data":null}"#, &"[".repeat(2000)] {
            let mut ws = connect(&hub, request("/v1/session")).await.unwrap();
            ws.send(Message::text(bad.to_string())).await.unwrap();
            assert_eq!(close_code(&mut ws).await, Some(1008), "{bad}");
        }
        let mut ws = connect(&hub, request("/other")).await.unwrap();
        assert_eq!(close_code(&mut ws).await, Some(1008));
        // Drive without consent is refused at session.create.
        let mut ws = connect(&hub, request("/v1/session")).await.unwrap();
        let create = json!({"type": "session.create", "data": {"mode": "drive", "modes": ["drive"]}});
        ws.send(Message::text(create.to_string())).await.unwrap();
        assert_eq!(close_code(&mut ws).await, Some(1008));
        assert!(hub.sessions().is_empty());
    });
}

#[test]
fn confirmation_approval_and_task_events() {
    run(async {
        // A background task needs a non-scripted planner (fake: runs in dry-run
        // only), so stand one in under a real-looking spec.
        let f = with_provider(fake(&[]));
        let (mut ws, s) = client(config("fake", "fake", "fake:search"), f, create("background", json!({}))).await;
        s.set_cfg(|c| c.provider = "openrouter:test/planner".into());
        let work = act(&s, &["press cmd+delete"]);
        let q = ws.until("confirm.request", json!({})).await;
        assert_eq!(q["summary"], "press cmd+delete");
        ws.send("confirm.reply", json!({"confirm_id": q["confirm_id"], "approved": true})).await;
        let c = ws.command().await;
        assert!(c["mode"] == "background" && c["frame_seq"] == 17);
        ws.ack(&c, true, None).await;
        assert_eq!(lines(work.await.unwrap().unwrap()), ["press cmd+delete (ok)"]);
        let task = s.tasks.add("one", false).unwrap();
        ws.send("task.dismiss", json!({"task_id": task.id})).await;
        ws.until("task.updated", json!({"state": "stopped", "task_id": task.id})).await;
        ws.send("task.activate", json!({"task_id": task.id})).await;
        ws.until("task.updated", json!({"state": "active", "task_id": task.id})).await;
        ws.command().await;
        ws.send("task.finish", json!({"task_id": task.id})).await;
        ws.until("task.updated", json!({"state": "done", "task_id": task.id})).await;
    });
}

#[test]
fn dry_run_only_for_a_scripted_planner_outside_dry_run() {
    run(async {
        let (mut ws, s) =
            client(config("fake:demo", "fake", "fake:search"), Factories::default(), create("background", json!({}))).await;
        ws.send("input.text.append", json!({"text": "show me a dry run"})).await;
        let e = ws.until("error", json!({"code": "dry_run_only"})).await;
        assert!(e["message"].as_str().unwrap().contains("dry-run only"));
        assert!(!s.busy());
    });
}

#[test]
fn malformed_media_does_not_end_session() {
    run(async {
        let (mut ws, _s) =
            client(config("fake", "fake", "fake:search"), Factories::default(), create("dry-run", json!({}))).await;
        let mut nan = header(1, f64::NAN, 18).to_vec();
        nan.extend(&frame(18, WHITE)[HEADER_LEN..]);
        let mut odd = header(2, 1.0, 2).to_vec();
        odd.push(b'x');
        let mut corrupt = header(1, 1.0, 18).to_vec();
        corrupt.extend(b"bad");
        let binary = [b"bad".to_vec(), nan, frame(16, WHITE), odd, corrupt];
        for b in binary {
            ws.send_bytes(b).await;
            ws.until("error", json!({"code": "bad_event"})).await;
        }
        let deep = "[".repeat(2000) + &"]".repeat(2000);
        for t in [r#"{"type":"client.state","data":{"held":null}}"#, r#"{"type":"client.state","data":[]}"#, deep.as_str()] {
            ws.send_raw(t).await;
            ws.until("error", json!({"code": "bad_event"})).await;
        }
        ws.send_bytes(frame(18, WHITE)).await;
        ws.send("input.text.append", json!({"text": "continue"})).await;
        assert_eq!(ws.command().await["seq"], 18);
    });
}

#[test]
fn inspect_overlay_and_say() {
    run(async {
        let (mut ws, s) = client(config("fake", "fake", "fake:search"), Factories::default(), create("dry-run", json!({}))).await;
        let result = act(&s, &["inspect 1 2 30 40", "say \"look\""]);
        let ink = ws.until("ink.draw", json!({"shape": "rect"})).await;
        assert_eq!(ink["params"]["w"], 30);
        let c = ws.command().await;
        ws.ack(&c, true, None).await;
        ws.until("say", json!({"text": "look"})).await;
        let c = ws.command().await;
        ws.ack(&c, true, None).await;
        assert_eq!(lines(result.await.unwrap().unwrap()).len(), 2);
    });
}

#[test]
fn session_timeout_reports_a_stopped_task_with_a_timeout_reason() {
    run(async {
        let mut cfg = config("fake", "fake", "fake:search");
        cfg.max_seconds = 0.0;
        let (tx, mut rx) = mpsc::unbounded_channel();
        let s = Session::with_factories(cfg, Some(tx), with_provider(fake(&[])));
        // The planner enforces the limit itself (the outer one is 10 s later), so it needs a frame to run.
        s.media(&frame(17, WHITE)).unwrap();
        let t = s.start("offline test", None, None, None, None).unwrap();
        assert!(s.wait_idle(3.0).await);
        let mut events = vec![];
        while let Ok(Outgoing::Text(t)) = rx.try_recv() {
            events.push(serde_json::from_str::<Value>(&t).unwrap());
        }
        assert!(
            events
                .iter()
                .any(|e| e["type"] == "error"
                    && e["data"] == json!({"code": "timeout", "message": "Task exceeded its time limit"}))
        );
        let id = t["task_id"].as_i64().unwrap();
        let d = s.describe(s.tasks.get(id).unwrap()).unwrap();
        assert_eq!(d["state"], "stopped");
        assert_eq!(d["notes"], json!(["Task exceeded its time limit"]));
        assert!(s.current().is_none() && s.status() == "Listening");
        s.close().await;
    });
}

struct Counted(Arc<std::sync::atomic::AtomicUsize>);

impl LocalCapture for Counted {
    fn start(&mut self) {}
    fn stop(&mut self) {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
}

#[test]
fn closing_a_disconnected_session_releases_resources_without_sending() {
    run(async {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let s = Session::new(config("fake", "fake", "fake:search"), Some(tx));
        let stops = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        s.set_capture(Box::new(Counted(stops.clone())));
        s.close().await;
        assert_eq!(stops.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(rx.try_recv().is_err(), "close sends nothing");
        // And with the client already gone, nothing fails.
        drop(rx);
        s.close().await;
    });
}

// ----------------------------------------------------------- protocol spec
fn spec_events(direction: &str) -> Vec<(String, Value)> {
    let defs = schema::SPEC["$defs"].as_object().unwrap();
    let mut out = vec![];
    for d in defs.values() {
        if d["x-direction"] == direction {
            for e in d["x-events"].as_array().into_iter().flatten() {
                out.push((e.as_str().unwrap().to_string(), d["examples"][0].clone()));
            }
        }
    }
    out
}

#[test]
fn media_header_and_modes_match_the_spec() {
    let media = &schema::SPEC["x-media"];
    assert_eq!(media["header_bytes"], HEADER_LEN);
    assert_eq!(media["header_struct"], ">BdI");
    let h = header(3, 1.5, 7);
    assert_eq!(
        (h[0], f64::from_be_bytes(h[1..9].try_into().unwrap()), u32::from_be_bytes(h[9..13].try_into().unwrap())),
        (3, 1.5, 7)
    );
    assert_eq!(schema::SPEC["x-modes"], json!(MODES));
    assert_eq!(schema::SPEC["x-default-mode"], "dry-run");
}

#[test]
fn brain_handles_every_client_event_and_no_other() {
    run(async {
        let client_events = spec_events("client-to-brain");
        assert!(client_events.len() >= 15);
        for (kind, example) in client_events {
            if kind == "session.create" {
                continue;
            }
            let (tx, _rx) = mpsc::unbounded_channel();
            let s = Session::new(config("fake", "fake", "fake:search"), Some(tx));
            s.create(&args(json!({"modes": ["dry-run"], "target_app": "FixtureApp"}))).unwrap();
            let msg = json!({"type": kind, "data": example}).to_string();
            if let Err(e) = s.receive_text(&msg).await {
                assert_ne!(e.message, "unknown event", "{kind}");
            }
            s.close().await;
        }
        let s = Session::new(config("fake", "fake", "fake:search"), None);
        let e = s.receive_text(r#"{"type":"session.created","data":{}}"#).await.unwrap_err();
        assert_eq!(e.message, "unknown event");
    });
}

#[test]
fn every_frame_of_a_fake_dry_run_session_is_a_brain_event_in_the_spec() {
    run(async {
        let example = schema::SPEC["$defs"]["SessionCreate"]["examples"][0].clone();
        let (mut ws, _s) = client(config("fake:demo", "fake", "fake:search"), Factories::default(), example).await;
        ws.send("input.text.append", json!({"text": "show me a dry run"})).await;
        loop {
            let e = ws.next().await;
            if e["type"] == "computer.commands" {
                let c = e["data"]["cmds"][0].clone();
                ws.ack(&c, true, None).await;
            }
            if e["type"] == "task.updated" && e["data"]["state"] == "done" {
                break;
            }
        }
        let brain: Vec<String> = spec_events("brain-to-client").into_iter().map(|(k, _)| k).collect();
        let kinds: std::collections::BTreeSet<String> = ws.seen.iter().map(|e| e["type"].as_str().unwrap().to_string()).collect();
        assert!(kinds.iter().all(|k| brain.contains(k)), "{kinds:?}");
        for k in
            ["session.created", "computer.label.updated", "computer.commands", "computer.safety.started", "say", "clock.report"]
        {
            assert!(kinds.contains(k), "{k} never sent");
        }
    });
}

#[test]
fn a_provider_error_ends_the_task_with_an_error_event() {
    struct Broken;
    impl Provider for Broken {
        fn name(&self) -> String {
            "fake:broken".into()
        }
        fn coordinate_space(&self) -> &str {
            "pixels"
        }
        fn timing(&self) -> Option<StreamTiming> {
            None
        }
        fn stream(&self, _r: StreamRequest) -> TextStream {
            Box::pin(futures_util::stream::once(async { Err(Error::provider("boom")) }))
        }
    }
    run(async {
        let (mut ws, s) =
            client(config("fake", "fake", "fake:search"), with_provider(Arc::new(Broken)), create("dry-run", json!({}))).await;
        ws.send("input.text.append", json!({"text": "do it"})).await;
        ws.until("error", json!({"code": "error"})).await;
        ws.until("task.updated", json!({"state": "stopped"})).await;
        ws.until("computer.label.updated", json!({"label": "Listening"})).await;
        assert!(!s.busy());
    });
}

/// The frame check is not a rubber stamp: frames outside the spec fail.
#[test]
fn the_spec_check_rejects_frames_outside_the_spec() {
    let envelope = &schema::SPEC["$defs"]["Envelope"];
    let ok = json!({"type": "say", "id": "evt_1", "session": "s_1", "ts": 0.5, "data": {"text": "hi"}});
    assert!(schema::errors(envelope, &ok, "$").is_empty());
    for bad in [
        json!({"type": "say", "id": "evt_1", "session": "s_1", "ts": 0.5, "data": {"text": "hi", "extra": 1}}),
        json!({"type": "say", "id": "evt_1", "session": "s_1", "ts": -1, "data": {"text": "hi"}}),
        json!({"type": "say", "session": "s_1", "ts": 0.5, "data": {"text": "hi"}}),
        json!({"type": "nope", "id": "evt_1", "session": "s_1", "ts": 0.5, "data": {}}),
        json!({"type": "computer.commands", "id": "e", "session": "s", "ts": 0, "data": {"cmds": [{"cmd_id": "c", "line": "x", "seq": 1, "frame_seq": 1, "mode": "turbo"}]}}),
    ] {
        assert!(!schema::errors(envelope, &bad, "$").is_empty(), "{bad}");
    }
}

#[test]
fn brain_requires_a_token_proof_on_the_handshake() {
    use rustfall_client_core::handshake::{self, new_nonce};
    run(async {
        let hub = Hub::new(config("fake", "fake", "fake:search"));
        assert_eq!(hub.token().len(), 64);
        let err = connect_raw(&hub, request("/v1/session")).await.unwrap_err();
        assert!(err.contains("401"), "no proof: {err}");
        // The raw token is no longer accepted, nor a proof of the wrong token.
        for bad in [format!("Bearer {}", hub.token()), "Rustfall-Proof nope".to_string(), hub.token().to_string()] {
            let mut req = request("/v1/session");
            req.headers_mut().insert("authorization", bad.parse().unwrap());
            req.headers_mut().insert(handshake::NONCE_HEADER, new_nonce().unwrap().parse().unwrap());
            let err = connect_raw(&hub, req).await.unwrap_err();
            assert!(err.contains("401"), "{bad}: {err}");
        }
        let mut req = request("/v1/session");
        prove(&mut req, &"0".repeat(64), &new_nonce().unwrap());
        assert!(connect_raw(&hub, req).await.unwrap_err().contains("401"), "wrong token");
        // A proof without its nonce is refused.
        let mut req = request("/v1/session");
        req.headers_mut().insert("authorization", handshake::authorization(hub.token(), &new_nonce().unwrap()).parse().unwrap());
        assert!(connect_raw(&hub, req).await.unwrap_err().contains("401"), "no nonce");
        // A browser is refused before the token is even looked at.
        let mut req = request("/v1/session");
        req.headers_mut().insert("origin", "https://example.invalid".parse().unwrap());
        assert!(connect_raw(&hub, req).await.unwrap_err().contains("403"));
        // The right proof is accepted and answered with the brain's proof.
        let nonce = new_nonce().unwrap();
        let mut req = request("/v1/session");
        prove(&mut req, hub.token(), &nonce);
        let (a, b) = tokio::io::duplex(1 << 22);
        tokio::spawn(hub.clone().websocket(b));
        let (mut ws, resp) = tokio_tungstenite::client_async(req, a).await.expect("the right proof is accepted");
        let proof = resp.headers().get(handshake::SERVER_PROOF_HEADER).map(|v| v.as_bytes());
        assert!(handshake::server_proof_matches(proof, &nonce, hub.token()));
        // The same nonce again is a replay.
        let mut req = request("/v1/session");
        prove(&mut req, hub.token(), &nonce);
        assert!(connect_raw(&hub, req).await.unwrap_err().contains("401"), "replayed nonce");
        let create = json!({"type": "session.create", "data": {"mode": "dry-run", "modes": ["dry-run"]}});
        ws.send(Message::text(create.to_string())).await.unwrap();
        let first = tokio::time::timeout(Duration::from_secs(3), ws.next()).await.unwrap().unwrap().unwrap();
        assert!(first.to_text().unwrap().contains("session.created"), "{first:?}");
    });
}

#[test]
fn brain_tokens_from_the_environment_are_checked() {
    use rustfall_brain::server::token_from_env;
    assert_eq!(token_from_env(None).unwrap().len(), 64);
    assert_ne!(token_from_env(None).unwrap(), token_from_env(None).unwrap());
    assert!(token_from_env(Some("short".into())).is_err());
    assert!(token_from_env(Some(format!("{} ", "a".repeat(40)))).is_err());
    let t = "a".repeat(40);
    assert_eq!(token_from_env(Some(t.clone())).unwrap(), t);
}

#[test]
fn a_client_that_leaves_before_session_create_leaves_nothing_behind() {
    run(async {
        let hub = Hub::new(config("fake", "fake", "fake:search"));
        let (a, b) = tokio::io::duplex(1 << 16);
        let handler = tokio::spawn(hub.clone().websocket(b));
        let mut req = request("/v1/session");
        prove(&mut req, hub.token(), &rustfall_client_core::handshake::new_nonce().unwrap());
        let (ws, _) = tokio_tungstenite::client_async(req, a).await.unwrap();
        drop(ws);
        tokio::time::timeout(Duration::from_secs(1), handler).await.expect("the handler ended").unwrap();
        assert!(hub.sessions().is_empty());
    });
}

#[test]
fn live_mode_starts_and_esc_twice_ends_it() {
    run(async {
        let mut cfg = config("fake", "local", "fake:search");
        (cfg.live_provider, cfg.grounder) = ("fake:fixture".into(), String::new());
        let (mut ws, s) = client(cfg, Factories::default(), create("dry-run", json!({}))).await;
        ws.send("live.start", json!({})).await;
        let on = ws.until("live.state", json!({"on": true})).await;
        assert_eq!(on["audio_rate"], 24000);
        assert!(s.live().is_some());
        // Push-to-talk audio now feeds the live session, not the planner.
        let mut audio = header(2, 0.0, 1).to_vec();
        audio.extend([0u8; 160]);
        ws.send_bytes(audio).await;
        ws.send("computer.input.nack", json!({"scope": "escape", "cmd_ids": []})).await;
        ws.until("live.state", json!({"on": false})).await;
        assert!(s.live().is_none());
        // An unknown live provider is refused before anything starts.
        ws.send("live.start", json!({"provider": "nope:x"})).await;
        ws.until("error", json!({"code": "bad_event"})).await;
        assert!(s.live().is_none());
    });
}

#[test]
fn an_unknown_frame_size_asks_for_window_rects_then_passes() {
    run(async {
        let create = json!({"mode": "dry-run", "modes": ["dry-run"], "target_app": "FixtureApp", "capabilities": ["ax.query"]});
        let (mut ws, s) = client(config("fake", "local", "fake:search"), Factories::default(), create).await;
        s.set_frame_guard(Some(rustfall_brain::privacy::FrameGuard::new(&[[0, 0, 10, 10]], Some((400, 300)), 0.02)));
        ws.send_bytes(frame(18, WHITE)).await;
        let q = ws.until("ax.query", json!({})).await;
        let reply =
            json!({"query_id": q["query_id"], "app": "FixtureApp", "elements": [], "frame": [W, H], "windows": [[0, 0, W, H]]});
        ws.send("ax.result", reply).await;
        for _ in 0..200 {
            if s.with_frame_guard(|g| g.is_some_and(|g| g.by_size.contains_key(&(W, H)))) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        ws.send_bytes(frame(19, WHITE)).await;
        assert!(s.ring.wait_for(|f| f.seq == 19, 2.0).await.is_some());
        assert!(!s.guard_tripped());
    });
}
