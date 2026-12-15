//! Port of tests/test_gemini_providers.py, the Gemini cases of
//! tests/test_mouse_hold.py and the Realtime case of
//! tests/test_openai_adapters.py. HTTP goes through MockTransport and
//! WebSockets through the scripted MockWs (plus one loopback server).

use std::sync::{Arc, Mutex};

use base64::Engine as _;
use freefall_brain::commands::{LineOpts, Parsed, parse_line};
use freefall_brain::config::Config;
use freefall_brain::env::MapEnv;
use freefall_brain::error::Error;
use freefall_brain::providers::base::{Provider, StreamRequest};
use freefall_brain::providers::gemini_computer_use::{
    self as cu, DEFAULT_ENVIRONMENT, GeminiComputerUseProvider, PayloadOpts, action_to_lines,
    build_payload, denormalize_coord, denormalize_magnitude, denormalize_point, denormalize_value,
    normalize_gemini_key,
};
use freefall_brain::providers::gemini_live::{
    self as live, Clock, GeminiLiveProvider, LiveSessionConfig, LiveTurnInput,
    RESUMPTION_HANDLE_TTL_S, build_setup_message, build_ws_url,
};
use freefall_brain::providers::get_provider;
use freefall_brain::providers::http::{MockTransport, sse_body};
use freefall_brain::providers::openai_realtime::OpenAIRealtime;
use freefall_brain::providers::ws::{MockRecv, MockWs, WsRecv, default_connector};
use freefall_brain::types::{Frame, Message, ToolSpec};
use futures_util::StreamExt;
use serde_json::{Value, json};

fn frame(w: u32, h: u32) -> Frame {
    Frame::new(b"\xff\xd8\xff\xd9".to_vec(), w, h, 1.0)
}

fn cfg(pairs: &[(&str, &str)]) -> Config {
    Config::with_env(MapEnv::new(pairs).arc())
}

fn lines(action: &str, args: Value) -> Vec<String> {
    action_to_lines(action, Some(&args), 1280, 800, true)
}

fn parses(line: &str, w: i64, h: i64) -> bool {
    matches!(
        parse_line(line, LineOpts::size(w, h)),
        Some(Parsed::Command(_))
    )
}

struct FakeClock(Arc<Mutex<f64>>);

impl FakeClock {
    fn new(start: f64) -> Self {
        FakeClock(Arc::new(Mutex::new(start)))
    }
    fn clock(&self) -> Clock {
        let c = self.0.clone();
        Arc::new(move || *c.lock().unwrap())
    }
    fn advance(&self, d: f64) {
        *self.0.lock().unwrap() += d;
    }
    fn now(&self) -> f64 {
        *self.0.lock().unwrap()
    }
}

async fn drain(mut s: freefall_brain::providers::TextStream) -> Result<Vec<String>, Error> {
    let mut out = vec![];
    while let Some(c) = s.next().await {
        out.push(c?);
    }
    Ok(out)
}

fn t(v: Value) -> MockRecv {
    MockRecv::json(&v)
}

// ------------------------------------------------------------- factories

#[test]
fn protocol_and_factories() {
    let c = cfg(&[("GEMINI_API_KEY", "test-secret-key")]);
    let p = cu::create("", &c).unwrap();
    assert_eq!(p.model, cu::DEFAULT_MODEL);
    assert_eq!(
        p.name(),
        format!("gemini-computer-use:{}", cu::DEFAULT_MODEL)
    );
    assert!(p.supports_images() && !p.supports_audio_in());
    assert_eq!(
        cu::create("models/gemini-4-carbon", &c).unwrap().model,
        "gemini-4-carbon"
    );

    let l = live::create("", &c).unwrap();
    assert_eq!(l.model, live::DEFAULT_MODEL);
    assert_eq!(l.name(), format!("gemini-live:{}", live::DEFAULT_MODEL));
    assert!(l.supports_images() && l.supports_audio_in());
}

#[tokio::test(flavor = "current_thread")]
async fn missing_api_key_raises_provider_error() {
    let p = GeminiComputerUseProvider::new("", None, "");
    let e = drain(p.stream(
        StreamRequest::new(vec![Message::user("click search")]).images(vec![frame(1280, 800)]),
    ))
    .await
    .unwrap_err();
    assert!(
        e.kind == "ProviderError" && e.message.contains("GEMINI_API_KEY"),
        "{e:?}"
    );
    let l = GeminiLiveProvider::new("", None, "");
    let e = drain(l.stream(StreamRequest::new(vec![Message::user("hello")])))
        .await
        .unwrap_err();
    assert!(
        e.kind == "ProviderError" && e.message.contains("GEMINI_API_KEY"),
        "{e:?}"
    );
}

#[test]
fn gemini_vendors_registered() {
    let c = cfg(&[("GEMINI_API_KEY", "g")]);
    assert!(
        get_provider("gemini-live:gemini-4-live", &c)
            .unwrap()
            .name()
            .contains("gemini")
    );
    assert!(
        get_provider("gemini-computer-use:gemini-3.5-flash-lite", &c)
            .unwrap()
            .name()
            .contains("gemini")
    );
    let c = cfg(&[("OPENAI_API_KEY", "o")]);
    assert_eq!(
        get_provider("openai-realtime:gpt-realtime-2.1", &c)
            .unwrap()
            .name(),
        "openai-realtime:gpt-realtime-2.1"
    );
}

// ------------------------------------------------------------- grid mapping

#[test]
fn grid_denormalize_points_and_bounds() {
    assert_eq!(denormalize_point(0.0, 0.0, 1280, 800).unwrap(), (0, 0));
    assert_eq!(
        denormalize_point(500.0, 500.0, 1280, 800).unwrap(),
        (640, 400)
    );
    assert_eq!(
        denormalize_point(999.0, 999.0, 1280, 800).unwrap(),
        (1278, 799)
    );
    assert_eq!(denormalize_point(-25.0, -1.0, 1280, 800).unwrap(), (0, 0));
    assert_eq!(
        denormalize_point(1000.0, 1500.0, 1280, 800).unwrap(),
        (1278, 799)
    );
    assert_eq!(denormalize_coord(999.0, 1).unwrap(), 0);
    assert_eq!(
        denormalize_point(250.0, 750.0, 1440, 900).unwrap(),
        (360, 675)
    );
    assert_eq!(
        denormalize_point(999.0, 999.0, 1440, 900).unwrap(),
        (1438, 899)
    );
    assert_eq!(denormalize_magnitude(&json!(300), 800).unwrap(), 240);
    assert!(denormalize_magnitude(&json!(1), 800).unwrap() >= 1);
    assert_eq!(denormalize_magnitude(&json!(1000), 800).unwrap(), 800);
    for bad in [f64::NAN, f64::INFINITY] {
        assert!(denormalize_coord(bad, 1280).is_err());
    }
    for bad in [json!(true), json!("500")] {
        assert!(denormalize_value(&bad, 1280).is_err());
    }
    assert!(denormalize_coord(500.0, 0).is_err());
}

// ------------------------------------------------------------- actions

#[test]
fn action_to_lines_supported_actions() {
    let cmd_a = if cfg!(windows) {
        "press ctrl+a"
    } else {
        "press cmd+a"
    };
    let backspace = if cfg!(windows) {
        "press backspace"
    } else {
        "press delete"
    };
    let cases: Vec<(&str, Value, Vec<&str>)> = vec![
        (
            "click",
            json!({"x": 500, "y": 250, "intent": "Click search"}),
            vec!["click 640 200"],
        ),
        ("click_at", json!({"x": 0, "y": 999}), vec!["click 0 799"]),
        (
            "double_click",
            json!({"x": 100, "y": 200}),
            vec!["double 128 160"],
        ),
        (
            "triple_click",
            json!({"x": 100, "y": 200}),
            vec!["click 128 160 left x3"],
        ),
        (
            "right_click",
            json!({"x": 250, "y": 500}),
            vec!["click 320 400 right"],
        ),
        (
            "middle_click",
            json!({"x": 250, "y": 500}),
            vec!["click 320 400 middle"],
        ),
        ("move", json!({"x": 750, "y": 125}), vec!["move 960 100"]),
        (
            "hover_at",
            json!({"x": 750, "y": 125}),
            vec!["move 960 100"],
        ),
        (
            "drag_and_drop",
            json!({"start_x": 100, "start_y": 200, "end_x": 500, "end_y": 600}),
            vec!["drag 128 160 640 480"],
        ),
        (
            "drag_and_drop",
            json!({"x": 100, "y": 200, "destination_x": 500, "destination_y": 600}),
            vec!["drag 128 160 640 480"],
        ),
        (
            "scroll",
            json!({"x": 500, "y": 500, "direction": "down", "magnitude_in_pixels": 300}),
            vec!["scroll 640 400 0 240"],
        ),
        (
            "scroll",
            json!({"x": 500, "y": 500, "direction": "up", "magnitude_in_pixels": 250}),
            vec!["scroll 640 400 0 -200"],
        ),
        (
            "scroll",
            json!({"x": 500, "y": 500, "direction": "right", "magnitude_in_pixels": 250}),
            vec!["scroll 640 400 320 0"],
        ),
        (
            "scroll",
            json!({"x": 500, "y": 500, "direction": "left", "magnitude_in_pixels": 250}),
            vec!["scroll 640 400 -320 0"],
        ),
        (
            "scroll_document",
            json!({"direction": "down", "magnitude": 500}),
            vec!["scroll 640 400 0 400"],
        ),
        (
            "type",
            json!({"text": "hello \"world\"", "press_enter": true}),
            vec!["type \"hello \\\"world\\\"\"", "press return"],
        ),
        (
            "type",
            json!({"x": 500, "y": 100, "text": "Freefall", "clear_before_typing": true}),
            vec!["click 640 80", cmd_a, "press delete", "type \"Freefall\""],
        ),
        ("press_key", json!({"key": "Enter"}), vec!["press return"]),
        ("press_key", json!({"key": "BackSpace"}), vec![backspace]),
        (
            "press_key",
            json!({"key": "Delete"}),
            vec!["press forwarddelete"],
        ),
        ("press_key", json!({"key": "ArrowUp"}), vec!["press up"]),
        ("press_key", json!({"key": " "}), vec!["press space"]),
        (
            "hotkey",
            json!({"keys": ["Meta", "Shift", "t"]}),
            vec!["press cmd+shift+t"],
        ),
        (
            "key_combination",
            json!({"keys": "Control_L+c"}),
            vec!["press control+c"],
        ),
        ("key_down", json!({"key": "Shift_L"}), vec!["hold shift"]),
        ("key_up", json!({"key": "Shift_L"}), vec!["release shift"]),
        ("wait", json!({"seconds": 1.5}), vec!["wait 1500"]),
        ("wait", json!({"seconds": 99}), vec!["wait 10000"]),
        ("wait_5_seconds", json!({}), vec!["wait 5000"]),
    ];
    for (action, args, expected) in cases {
        let got = lines(action, args.clone());
        assert_eq!(got, expected, "{action} {args}");
        for l in &got {
            assert!(parses(l, 1280, 800), "failed to parse {l:?}");
        }
    }
}

#[test]
fn unsupported_and_unknown_actions_become_say_lines() {
    let cases = [
        ("take_screenshot", json!({"intent": "Refresh view"})),
        ("navigate", json!({"url": "https://example.com"})),
        ("go_back", json!({})),
        ("go_forward", json!({})),
        ("open_app", json!({"app_name": "Safari"})),
        ("list_apps", json!({})),
        ("long_press", json!({"x": 200, "y": 300, "seconds": 2})),
        (
            "completely_unknown_future_action",
            json!({"foo": "bar", "intent": "Try new thing"}),
        ),
        ("click", json!({"intent": "Missing coordinates"})),
        ("press_key", json!({"key": "HyperKey999"})),
        ("hotkey", json!({"keys": ["cmd", "NotARealKey"]})),
        (
            "scroll",
            json!({"x": 500, "y": 500, "direction": "diagonal"}),
        ),
        ("type", json!({"text": ""})),
    ];
    for (action, args) in cases {
        let got = lines(action, args);
        assert_eq!(got.len(), 1);
        assert!(got[0].starts_with("say \""), "{got:?}");
        let Some(Parsed::Command(c)) = parse_line(&got[0], LineOpts::size(1280, 800)) else {
            panic!("{got:?}")
        };
        assert_eq!(c.verb, "say");
        assert!(c.text().unwrap().contains(action), "{got:?}");
    }
}

#[test]
fn safety_decision_handling() {
    let blocked = lines(
        "click",
        json!({"x": 500, "y": 500, "safety_decision": {"decision": "blocked", "explanation": "Disallowed site"}}),
    );
    assert!(blocked.len() == 1 && blocked[0].starts_with("say \"Blocked action click"));
    let confirm = lines(
        "click",
        json!({"x": 500, "y": 500, "safety_decision": {"decision": "require_confirmation", "explanation": "Sends payment"}}),
    );
    assert!(confirm.len() == 1 && confirm[0].contains("Confirmation required"));
    let args = json!({"x": 500, "y": 500, "safety_decision": {"decision": "require_confirmation", "explanation": "Ok"}});
    assert_eq!(
        action_to_lines("click", Some(&args), 1280, 800, false),
        vec!["click 640 400"]
    );
}

#[test]
fn normalize_gemini_key_aliases() {
    assert_eq!(
        normalize_gemini_key("Control_L").as_deref(),
        Some("control")
    );
    assert_eq!(normalize_gemini_key("Super_L").as_deref(), Some("cmd"));
    assert_eq!(
        normalize_gemini_key("Alt_R").as_deref(),
        Some("rightoption")
    );
    assert_eq!(
        normalize_gemini_key("BackSpace").as_deref(),
        Some(if cfg!(windows) { "backspace" } else { "delete" })
    );
    assert_eq!(
        normalize_gemini_key("Delete").as_deref(),
        Some("forwarddelete")
    );
    assert_eq!(normalize_gemini_key("UnknownKeyXYZ"), None);
}

#[test]
fn gemini_mouse_down_up_map_to_hold_release() {
    assert_eq!(
        lines("mouse_down", json!({"x": 500, "y": 500})),
        vec!["move 640 400", "hold mouse left"]
    );
    assert_eq!(
        lines("mouse_up", json!({"x": 500, "y": 500})),
        vec!["move 640 400", "release mouse"]
    );
    assert_eq!(lines("mouse_up", json!({})), vec!["release mouse"]);
    for l in ["move 640 400", "hold mouse left", "release mouse"] {
        assert!(parses(l, 1280, 800));
    }
}

// ------------------------------------------------------------- computer-use SSE

#[tokio::test(flavor = "current_thread")]
async fn computer_use_stream_sse_and_request_shape() {
    let events = [
        json!({"candidates": [{"content": {"parts": [
            {"text": "Internal reasoning", "thought": true},
            {"functionCall": {"name": "click", "args": {"x": 500, "y": 250, "intent": "Focus search"}}}
        ]}}]}),
        json!({"candidates": [{"content": {"parts": [
            {"functionCall": {"name": "type", "args": {"text": "Freefall", "press_enter": true}}},
            {"functionCall": {"name": "teleport_cursor", "args": {"intent": "Unknown tool test"}}}
        ]}}], "usageMetadata": {"promptTokenCount": 1200, "candidatesTokenCount": 45}}),
    ];
    let body = sse_body(&events);
    let mock = MockTransport::new(move |_| (200, body.clone()));
    let mut p =
        GeminiComputerUseProvider::new("gemini-4-neon", Some("super-secret-token".into()), "")
            .with_transport(mock.clone());
    p.opts = PayloadOpts {
        enable_prompt_injection_detection: Some(true),
        ..Default::default()
    };
    let req = StreamRequest {
        messages: vec![
            Message::system("Act safely."),
            Message::user("Search for Freefall"),
        ],
        images: vec![frame(1440, 900)],
        tools: vec![ToolSpec {
            name: "yield_to_user".into(),
            description: "Ask human".into(),
            parameters: Value::Null,
        }],
        max_tokens: 512,
    };
    let chunks = drain(p.stream(req)).await.unwrap();

    let seen = mock.seen();
    assert_eq!(seen.len(), 1);
    let r = &seen[0];
    let (path, query) = r.url.split_once('?').unwrap();
    assert!(path.ends_with("/models/gemini-4-neon:streamGenerateContent"));
    assert_eq!(query, "alt=sse");
    assert!(!r.url.contains("super-secret-token"));
    assert_eq!(r.header("x-goog-api-key"), Some("super-secret-token"));
    let b = r.json();
    assert_eq!(b["systemInstruction"]["parts"][0]["text"], "Act safely.");
    assert_eq!(
        b["tools"][0],
        json!({"computerUse": {"environment": DEFAULT_ENVIRONMENT, "enablePromptInjectionDetection": true}})
    );
    assert_eq!(
        b["tools"][1]["functionDeclarations"][0]["name"],
        "yield_to_user"
    );
    let contents = b["contents"].as_array().unwrap();
    assert_eq!(
        contents.last().unwrap()["parts"][0]["inlineData"]["mimeType"],
        "image/jpeg"
    );

    let joined = chunks.concat();
    assert!(!joined.contains("Internal reasoning"));
    let ls: Vec<&str> = joined.lines().filter(|l| !l.trim().is_empty()).collect();
    assert_eq!(ls[0], "click 720 225");
    assert_eq!(ls[1], "type \"Freefall\"");
    assert_eq!(ls[2], "press return");
    assert!(ls[3].starts_with("say \"Unsupported Gemini action teleport_cursor"));
    for l in &ls {
        assert!(parses(l, 1440, 900));
    }
    let t = p.timing().unwrap();
    assert!(t.headers_at.is_some() && t.first_token_at.is_some() && t.done_at.is_some());
    assert_eq!((t.input_tokens, t.output_tokens), (Some(1200), Some(45)));
}

#[tokio::test(flavor = "current_thread")]
async fn computer_use_error_does_not_leak_key() {
    let mock = MockTransport::new(|_| {
        (
            403,
            br#"{"error": {"status": "PERMISSION_DENIED"}}"#.to_vec(),
        )
    });
    let p =
        GeminiComputerUseProvider::new("", Some("do-not-leak-me".into()), "").with_transport(mock);
    let e = drain(
        p.stream(StreamRequest::new(vec![Message::user("hi")]).images(vec![frame(1280, 800)])),
    )
    .await
    .unwrap_err();
    assert_eq!(e.kind, "ProviderError");
    assert!(!e.to_string().contains("do-not-leak-me"));
}

#[test]
fn build_payload_minimal() {
    let p = build_payload(&[], &[], &[], 800, &PayloadOpts::default());
    assert_eq!(p["contents"][0]["role"], "user");
    assert_eq!(
        p["tools"][0]["computerUse"]["environment"],
        DEFAULT_ENVIRONMENT
    );
}

// ------------------------------------------------------------- Gemini Live

#[test]
fn live_ws_url_and_setup_payload() {
    assert_eq!(
        build_ws_url("https://generativelanguage.googleapis.com/v1beta"),
        "wss://generativelanguage.googleapis.com/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent"
    );
    assert_eq!(
        build_ws_url("https://generativelanguage.googleapis.com/v1alpha"),
        "wss://generativelanguage.googleapis.com/ws/google.ai.generativelanguage.v1alpha.GenerativeService.BidiGenerateContent"
    );
    let custom = "wss://proxy.example/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent";
    assert_eq!(build_ws_url(custom), custom);

    let cfg = LiveSessionConfig {
        compression_trigger_tokens: Some(7000),
        compression_target_tokens: Some(4000),
        silence_duration_ms: Some(400),
        proactive_video: true,
        ..Default::default()
    };
    let tools = [ToolSpec {
        name: "act".into(),
        description: "Execute an action".into(),
        parameters: Value::Null,
    }];
    let msg = build_setup_message(
        "gemini-4-live",
        &cfg,
        "Be brief.",
        &tools,
        Some(400),
        Some("resume-tok-1"),
    );
    let s = &msg["setup"];
    assert_eq!(s["model"], "models/gemini-4-live");
    assert_eq!(
        s["generationConfig"]["responseModalities"],
        json!(["AUDIO"])
    );
    assert_eq!(s["generationConfig"]["maxOutputTokens"], 400);
    assert_eq!(s["outputAudioTranscription"], json!({}));
    assert_eq!(
        s["contextWindowCompression"],
        json!({"slidingWindow": {"targetTokens": "4000"}, "triggerTokens": "7000"})
    );
    assert_eq!(s["sessionResumption"], json!({"handle": "resume-tok-1"}));
    assert_eq!(
        s["realtimeInputConfig"]["activityHandling"],
        "START_OF_ACTIVITY_INTERRUPTS"
    );
    assert_eq!(
        s["realtimeInputConfig"]["automaticActivityDetection"]["silenceDurationMs"],
        400
    );
    assert_eq!(
        s["proactivity"],
        json!({"proactiveAudio": true, "proactiveVideo": true})
    );
    assert_eq!(s["tools"][0]["functionDeclarations"][0]["name"], "act");
}

#[tokio::test(flavor = "current_thread")]
async fn live_stream_audio_frames_rate_limit_and_transcription() {
    let clock = FakeClock::new(100.0);
    let audio_received = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
    let b64 = base64::engine::general_purpose::STANDARD.encode(b"\x01\x02");
    let ws = MockWs::new(vec![vec![
        t(json!({"setupComplete": {}})),
        MockRecv::Binary(
            json!({"serverContent": {
                "modelTurn": {"parts": [
                    {"text": "hidden thought", "thought": true},
                    {"inlineData": {"mimeType": "audio/pcm;rate=24000", "data": b64}}
                ]},
                "outputTranscription": {"text": "Clicking "}
            }})
            .to_string()
            .into_bytes(),
        ),
        t(
            json!({"serverContent": {"outputTranscription": {"text": "search."}, "turnComplete": true, "interactionStatus": "IN_PROGRESS"}}),
        ),
        t(
            json!({"serverContent": {"outputTranscription": {"text": " Done."}, "turnComplete": true, "interactionStatus": "IDLE"},
                 "usageMetadata": {"promptTokenCount": 512, "responseTokenCount": 24}}),
        ),
    ]]);
    let mut p = GeminiLiveProvider::new("gemini-4-live", Some("live-secret-key".into()), "")
        .with_connector(ws.clone());
    let sink = audio_received.clone();
    p.callbacks.on_audio = Some(Arc::new(move |b: &[u8]| {
        sink.lock().unwrap().push(b.to_vec())
    }));
    p.clock = clock.clock();
    let audio = futures_util::stream::iter(vec![b"\x00\x01".repeat(160), b"\x02\x03".repeat(160)]);
    let req = StreamRequest::new(vec![Message::system("Voice assistant")]).images(vec![
        frame(1280, 800),
        frame(1280, 800),
        frame(1440, 900),
    ]);
    let out = drain(p.stream_live(
        req,
        LiveTurnInput {
            audio: Some(Box::pin(audio)),
            ..Default::default()
        },
    ))
    .await
    .unwrap();

    let conn = &ws.conns()[0];
    assert!(!conn.url.contains("live-secret-key"));
    assert_eq!(
        conn.headers,
        vec![("x-goog-api-key".to_string(), "live-secret-key".to_string())]
    );
    assert_eq!(out, vec!["Clicking ", "search.", " Done."]);
    assert_eq!(*audio_received.lock().unwrap(), vec![b"\x01\x02".to_vec()]);
    let st = p.state();
    assert_eq!(
        (
            st.frames_sent,
            st.frames_dropped_rate_limit,
            st.audio_bytes_sent
        ),
        (1, 2, 640)
    );
    let tm = p.timing().unwrap();
    assert_eq!((tm.input_tokens, tm.output_tokens), (Some(512), Some(24)));

    let sent = ws.sent_json(0);
    assert!(sent[0].get("setup").is_some());
    assert_eq!(sent[1]["realtimeInput"]["video"]["mimeType"], "image/jpeg");
    assert_eq!(
        sent[2]["realtimeInput"]["audio"]["mimeType"],
        "audio/pcm;rate=16000"
    );
    assert_eq!(
        sent[3]["realtimeInput"]["audio"]["mimeType"],
        "audio/pcm;rate=16000"
    );
    assert_eq!(sent[4]["realtimeInput"], json!({"audioStreamEnd": true}));
}

#[tokio::test(flavor = "current_thread")]
async fn live_frame_rate_cap_allows_after_one_second() {
    let clock = FakeClock::new(50.0);
    let ws = MockWs::new(vec![vec![t(json!({"setupComplete": {}}))]]);
    let mut p = GeminiLiveProvider::new("", Some("k".into()), "").with_connector(ws);
    p.clock = clock.clock();
    let s = p.open_session("", &[], None).unwrap();
    s.connect(None).await.unwrap();
    assert!(s.send_frame(&frame(1280, 800), false).await.unwrap());
    clock.advance(0.4);
    assert!(!s.send_frame(&frame(1280, 800), false).await.unwrap());
    clock.advance(0.6);
    assert!(s.send_frame(&frame(1440, 900), false).await.unwrap());
    let st = s.state.lock().unwrap().clone();
    assert_eq!((st.frames_sent, st.frames_dropped_rate_limit), (2, 1));
    s.close().await;
}

#[tokio::test(flavor = "current_thread")]
async fn live_server_barge_in_and_tool_cancellation() {
    let flags = Arc::new(Mutex::new(Vec::<bool>::new()));
    let ws = MockWs::new(vec![vec![
        t(json!({"setupComplete": {}})),
        t(json!({"serverContent": {"outputTranscription": {"text": "Starting..."}}})),
        t(json!({"toolCallCancellation": {"ids": ["call-42"]}})),
        t(json!({"serverContent": {"interrupted": true}})),
        t(json!({"serverContent": {"outputTranscription": {"text": "Should not yield"}}})),
    ]]);
    let mut p = GeminiLiveProvider::new("", Some("k".into()), "").with_connector(ws);
    let f = flags.clone();
    p.callbacks.on_interrupt = Some(Arc::new(move || f.lock().unwrap().push(true)));
    let out = drain(p.stream(StreamRequest::new(vec![Message::user("go")])))
        .await
        .unwrap();
    assert_eq!(out, vec!["Starting..."]);
    assert_eq!(*flags.lock().unwrap(), vec![true]);
    let st = p.state();
    assert_eq!(st.interrupted_count, 1);
    assert_eq!(st.cancelled_tool_ids, vec!["call-42"]);
}

#[tokio::test(flavor = "current_thread")]
async fn live_client_barge_in_cancel() {
    let ws = MockWs::new(vec![vec![
        t(json!({"setupComplete": {}})),
        t(json!({"serverContent": {"outputTranscription": {"text": "Part 1 "}}})),
        MockRecv::Hang,
    ]]);
    let p = GeminiLiveProvider::new("", Some("k".into()), "").with_connector(ws.clone());
    let mut s = p.stream(StreamRequest::new(vec![Message::user("talk")]));
    let mut out = vec![];
    while let Some(d) = s.next().await {
        out.push(d.unwrap());
        p.cancel().await;
    }
    assert_eq!(out, vec!["Part 1 "]);
    let sent = ws.sent_json(0);
    assert!(sent.iter().any(|m| {
        m.get("clientContent")
            .is_some_and(|c| c["turnComplete"] == json!(false))
    }));
}

#[tokio::test(flavor = "current_thread")]
async fn live_session_resumption_on_goaway_and_socket_drop() {
    let clock = FakeClock::new(1000.0);
    let ws = MockWs::new(vec![
        vec![
            t(json!({"setupComplete": {}})),
            t(json!({"sessionResumptionUpdate": {"newHandle": "handle-v1", "resumable": true}})),
            t(json!({"serverContent": {"outputTranscription": {"text": "Before drop. "}}})),
            t(json!({"goAway": {"timeLeft": "45s"}})),
            MockRecv::Closed(1000),
        ],
        vec![
            t(json!({"setupComplete": {}})),
            t(json!({"sessionResumptionUpdate": {"newHandle": "handle-v2", "resumable": true}})),
            t(
                json!({"serverContent": {"outputTranscription": {"text": "After resume."}, "turnComplete": true}}),
            ),
        ],
    ]);
    let mut p = GeminiLiveProvider::new("", Some("k".into()), "").with_connector(ws.clone());
    p.clock = clock.clock();
    let out = drain(p.stream(StreamRequest::new(vec![Message::user("keep going")])))
        .await
        .unwrap();
    assert_eq!(out, vec!["Before drop. ", "After resume."]);
    let st = p.state();
    assert_eq!(st.reconnect_count, 1);
    assert_eq!(st.resumption_handle.as_deref(), Some("handle-v2"));
    let setup1 = &ws.sent_json(0)[0]["setup"];
    let setup2 = &ws.sent_json(1)[0]["setup"];
    assert_eq!(setup1["sessionResumption"], json!({}));
    assert_eq!(setup2["sessionResumption"], json!({"handle": "handle-v1"}));
    assert!(
        setup1["contextWindowCompression"]
            .get("slidingWindow")
            .is_some()
    );
    clock.advance(RESUMPTION_HANDLE_TTL_S + 1.0);
    assert_eq!(p.state().valid_handle(clock.now()), None);
}

// ------------------------------------------------------------- OpenAI Realtime

#[tokio::test(flavor = "current_thread")]
async fn realtime() {
    let ws = MockWs::new(vec![vec![
        MockRecv::Text(r#"{"type":"response.output_text.delta","delta":"OK"}"#.into()),
        MockRecv::Text(r#"{"type":"response.done","response":{"status":"completed"}}"#.into()),
    ]]);
    let p = OpenAIRealtime::new("", Some("test".into()), "https://api.openai.com/v1")
        .with_connector(ws.clone());
    let audio = futures_util::stream::iter(vec![b"abcd".to_vec(), b"efgh".to_vec()]);
    let req = StreamRequest::new(vec![]).images(vec![Frame::new(b"abc".to_vec(), 2, 1, 0.0)]);
    let out = drain(p.stream_audio(req, Some(Box::pin(audio))))
        .await
        .unwrap();
    assert_eq!(out, vec!["OK"]);
    let conn = &ws.conns()[0];
    assert_eq!(
        conn.url,
        "wss://api.openai.com/v1/realtime?model=gpt-realtime-2.1"
    );
    assert_eq!(
        conn.headers,
        vec![("Authorization".to_string(), "Bearer test".to_string())]
    );
    let events = ws.sent_json(0);
    assert_eq!(events[1]["item"]["content"][0]["type"], "input_image");
    let kinds: Vec<&str> = events[2..]
        .iter()
        .map(|e| e["type"].as_str().unwrap())
        .collect();
    assert_eq!(
        kinds,
        [
            "input_audio_buffer.append",
            "input_audio_buffer.append",
            "input_audio_buffer.commit",
            "response.create"
        ]
    );
}

/// The real tungstenite connector against a loopback server: headers go
/// through, text and binary frames arrive, and a close is reported.
#[tokio::test(flavor = "current_thread")]
async fn tungstenite_connector_loopback() {
    use tokio_tungstenite::tungstenite;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let seen = Arc::new(Mutex::new(String::new()));
        let s2 = seen.clone();
        let cb = move |req: &tungstenite::handshake::server::Request, resp| {
            *s2.lock().unwrap() = req
                .headers()
                .get("x-goog-api-key")
                .map(|v| v.to_str().unwrap().to_string())
                .unwrap_or_default();
            Ok(resp)
        };
        let mut ws = tungstenite::accept_hdr(stream, cb).unwrap();
        let first = ws.read().unwrap().into_text().unwrap().to_string();
        ws.send(tungstenite::Message::text(format!("echo:{first}")))
            .unwrap();
        ws.send(tungstenite::Message::binary(b"{\"a\":1}".to_vec()))
            .unwrap();
        ws.close(None).unwrap();
        seen.lock().unwrap().clone()
    });
    let c = default_connector();
    let mut pair = c
        .connect(
            &format!("ws://127.0.0.1:{port}/x"),
            &[("x-goog-api-key".into(), "k1".into())],
            Some(1 << 20),
        )
        .await
        .unwrap();
    pair.tx.send("hi".into()).await.unwrap();
    assert_eq!(
        pair.rx.recv().await.unwrap(),
        WsRecv::Text("echo:hi".into())
    );
    assert_eq!(
        pair.rx.recv().await.unwrap(),
        WsRecv::Text("{\"a\":1}".into())
    );
    assert!(matches!(pair.rx.recv().await.unwrap(), WsRecv::Closed(_)));
    assert_eq!(server.join().unwrap(), "k1");
}
