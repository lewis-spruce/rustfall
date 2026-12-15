//! Port of tests/test_live.py (offline: fake backend, scripted sockets, a
//! stub session host) and the non-server parts of tests/test_guide.py that
//! touch Live mode. Cases that need the server session are not here.

use std::collections::VecDeque;
use std::io::Cursor;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rustfall_brain::capture::ring::FrameRing;
use rustfall_brain::config::Config;
use rustfall_brain::decide::get_decider;
use rustfall_brain::env::MapEnv;
use rustfall_brain::error::Result;
use rustfall_brain::live::agent::{AgentOpts, LiveAgent, LiveFrames, LiveHost, voiced};
use rustfall_brain::live::base::{LiveBackend, Usage, resample_pcm16};
use rustfall_brain::live::fake::FakeLiveBackend;
use rustfall_brain::live::gemini::{GeminiLiveBackend, GeminiLiveOpts, MessageSource, usage_from};
use rustfall_brain::live::openai::{Flavor, OpenAIRealtimeBackend, usage_from as oa_usage};
use rustfall_brain::live::resolve::{AxQuery, Candidate, ProviderGrounder, Resolver};
use rustfall_brain::live::{make_backend, match_ax, tools};
use rustfall_brain::providers::base::{Provider, StreamRequest, TextStream};
use rustfall_brain::providers::ws::{MockRecv, MockWs};
use rustfall_brain::types::Frame;
use futures_util::StreamExt;
use futures_util::future::BoxFuture;
use image::{Rgb, RgbImage};
use serde_json::{Map, Value, json};

fn fixture() -> Vec<Candidate> {
    let rows = json!([
        {"role": "AXStaticText", "value": "Fixture", "x": 907, "y": 526, "w": 54, "h": 20},
        {"role": "AXTextField", "placeholder": "Search", "id": "search-field", "x": 907, "y": 558, "w": 259, "h": 20},
        {"role": "AXButton", "label": "Search", "id": "search-button", "x": 1172, "y": 558, "w": 57, "h": 20},
        {"role": "AXStaticText", "id": "result-label", "value": "Results for Jev", "x": 907, "y": 590, "w": 120, "h": 15},
        {"role": "AXButton", "title": "Jev result 1", "id": "result-1", "x": 907, "y": 612, "w": 90, "h": 16},
        {"role": "AXButton", "title": "Jev result 2", "id": "result-2", "x": 907, "y": 632, "w": 90, "h": 16},
        {"role": "AXButton", "title": "Jev result 3", "id": "result-3", "x": 907, "y": 652, "w": 90, "h": 16},
    ]);
    rows.as_array()
        .unwrap()
        .iter()
        .map(|r| r.as_object().unwrap().clone())
        .collect()
}

fn tone(seconds: f64) -> Vec<u8> {
    let rate = 24000.0;
    (0..(seconds * rate) as usize)
        .flat_map(|i| {
            ((0.3 * 32767.0 * (2.0 * std::f64::consts::PI * 220.0 * i as f64 / rate).sin()) as i16)
                .to_le_bytes()
        })
        .collect()
}

fn silence(seconds: f64) -> Vec<u8> {
    vec![0; (seconds * 24000.0) as usize * 2]
}

fn encode(img: &RgbImage) -> Vec<u8> {
    let mut buf = Cursor::new(Vec::new());
    let enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, 75);
    image::DynamicImage::ImageRgb8(img.clone())
        .write_with_encoder(enc)
        .unwrap();
    buf.into_inner()
}

fn jpeg(w: u32, h: u32) -> Vec<u8> {
    encode(&RgbImage::new(w, h))
}

fn cfg() -> Config {
    Config::with_env(MapEnv::new(&[]).arc())
}

#[test]
fn match_ax_targets_and_ordinals() {
    let fx = fixture();
    let get = |t: &str| {
        match_ax(t, &fx, 0.5)
            .and_then(|(c, _)| c.get("id").and_then(Value::as_str).map(str::to_string))
    };
    assert_eq!(get("search field").as_deref(), Some("search-field"));
    assert_eq!(get("the Search button").as_deref(), Some("search-button"));
    assert_eq!(get("second result").as_deref(), Some("result-2"));
    assert_eq!(
        get("the second result in the list").as_deref(),
        Some("result-2")
    );
    assert_eq!(get("last result").as_deref(), Some("result-3"));
    assert_eq!(get("send button"), None);
}

#[test]
fn voiced_and_resample() {
    assert!(voiced(&tone(0.04), 0.01) && !voiced(&silence(0.04), 0.01));
    let out = resample_pcm16(&tone(0.1), 24000, 16000);
    assert!((out.len() as i64 / 2 - 1600).abs() <= 1);
}

#[test]
fn usage_cost() {
    let meta = json!({"promptTokensDetails": [{"modality": "AUDIO", "tokenCount": 1000}, {"modality": "IMAGE", "tokenCount": 2000},
                      {"modality": "TEXT", "tokenCount": 500}], "responseTokenCount": 30, "thoughtsTokenCount": 20});
    let u = usage_from(meta.as_object().unwrap());
    assert_eq!(
        (u.in_audio, u.in_image, u.in_text, u.out_text),
        (1000, 2000, 500, 50)
    );
    assert!(
        (u.cost("gemini-4-live") - (1000.0 * 3.0 + 2000.0 * 1.0 + 500.0 * 0.75 + 50.0 * 4.5) / 1e6)
            .abs()
            < 1e-12
    );
    let o = json!({"input_token_details": {"audio_tokens": 10, "image_tokens": 5}, "output_token_details": {"text_tokens": 3}});
    let o = oa_usage(o.as_object().unwrap());
    assert_eq!((o.in_audio, o.in_image, o.out_text), (10, 5, 3));
    assert_eq!(Usage::default().cost("unknown-model"), 0.0);
}

struct StubGeminiSession(Mutex<VecDeque<Value>>);

impl MessageSource for StubGeminiSession {
    fn recv_message(&self) -> BoxFuture<'_, Result<Map<String, Value>>> {
        let next = self.0.lock().unwrap().pop_front();
        Box::pin(async move {
            match next {
                Some(v) => Ok(v.as_object().unwrap().clone()),
                None => Err(rustfall_brain::error::Error::provider("closed")),
            }
        })
    }
}

#[tokio::test(flavor = "current_thread")]
async fn gemini_events_parsing() {
    let b = GeminiLiveBackend::new("", Some("k".into()), "", GeminiLiveOpts::default()).unwrap();
    let msgs = vec![
        json!({"voiceActivity": {"type": "ACTIVITY_START"}}),
        json!({"serverContent": {"inputTranscription": {"text": "search for Jev"}}}),
        json!({"toolCall": {"functionCalls": [{"id": "c1", "name": "act", "args": {"lines": ["press enter"]}}]}}),
        json!({"serverContent": {"interrupted": true}}),
        json!({"serverContent": {"outputTranscription": {"text": "Done."}, "turnComplete": true},
               "usageMetadata": {"promptTokenCount": 10, "responseTokenCount": 2}}),
    ];
    *b.source.lock().unwrap() = Some(Arc::new(StubGeminiSession(Mutex::new(msgs.into()))));
    let evs: Vec<_> = b.events().collect().await;
    let kinds: Vec<(String, String)> = evs
        .iter()
        .map(|e| {
            (
                e.kind.clone(),
                if e.name.is_empty() {
                    e.text.clone()
                } else {
                    e.name.clone()
                },
            )
        })
        .collect();
    let has = |k: &str, v: &str| kinds.contains(&(k.to_string(), v.to_string()));
    assert!(has("activity", ""));
    assert!(has("transcript_in", "search for Jev"));
    assert!(has("tool_call", "act"));
    assert!(has("interrupted", ""));
    assert!(has("transcript_out", "Done.") && has("turn_complete", ""));
    assert_eq!(kinds.last().unwrap().0, "closed");
}

#[test]
fn openai_session_update_has_tools_and_vad() {
    let b = OpenAIRealtimeBackend::new(
        Flavor::OpenAI,
        "",
        Some("k".into()),
        "https://api.openai.com/v1",
    )
    .unwrap();
    let s = &b.session_update("sys", &tools())["session"];
    let mut names: Vec<&str> = s["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    names.sort();
    assert_eq!(names, ["act", "check", "find", "say", "task"]);
    assert_eq!(
        s["audio"]["input"]["turn_detection"]["interrupt_response"],
        true
    );
    assert!(b.prefers_crops() && b.max_fps() <= 1.0);
}

// ------------------------------------------------------------- stub host

struct ScriptedFrames {
    waits: Mutex<VecDeque<Frame>>,
    newest: Mutex<VecDeque<Frame>>,
}

impl LiveFrames for ScriptedFrames {
    fn newest(&self) -> Option<Frame> {
        self.newest.lock().unwrap().pop_front()
    }
    fn wait_for<'a>(
        &'a self,
        _pred: Box<dyn Fn(&Frame) -> bool + Send + Sync + 'a>,
        _t: f64,
    ) -> BoxFuture<'a, Option<Frame>> {
        let f = self.waits.lock().unwrap().pop_front();
        Box::pin(async move {
            if f.is_none() {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
            f
        })
    }
}

struct Host {
    t0: Instant,
    frames: Arc<dyn LiveFrames>,
    emitted: Mutex<Vec<(String, Value)>>,
}

impl Host {
    fn new(frames: Arc<dyn LiveFrames>) -> Arc<Self> {
        Arc::new(Host {
            t0: Instant::now(),
            frames,
            emitted: Mutex::new(vec![]),
        })
    }
}

impl LiveHost for Host {
    fn now(&self) -> f64 {
        self.t0.elapsed().as_secs_f64()
    }
    fn frames(&self) -> Arc<dyn LiveFrames> {
        self.frames.clone()
    }
    fn emit(&self, kind: &str, data: Value) -> BoxFuture<'_, ()> {
        self.emitted.lock().unwrap().push((kind.into(), data));
        Box::pin(async {})
    }
    fn emit_media(&self, _channel: u8, _data: Vec<u8>) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
    fn live_act(&self, lines: Vec<String>) -> BoxFuture<'_, Vec<String>> {
        Box::pin(async move {
            lines
                .into_iter()
                .map(|l| format!("{l} -> mapped (dry-run)"))
                .collect()
        })
    }
    fn start_task(&self, _text: String) -> BoxFuture<'_, std::result::Result<Value, String>> {
        Box::pin(async { Ok(json!({"task_id": 1, "state": "active"})) })
    }
    fn add_task(&self, _text: String) -> BoxFuture<'_, i64> {
        Box::pin(async { 1 })
    }
    fn stop(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
    fn describe_tasks(&self) -> Vec<Value> {
        vec![]
    }
    fn wait_delegate(&self, task_id: i64) -> BoxFuture<'_, Value> {
        Box::pin(async move { json!({"id": task_id, "state": "done", "notes": []}) })
    }
}

fn crop_frames() -> Vec<Frame> {
    let mut screen = RgbImage::new(320, 160);
    let boxes = [
        None,
        Some((16, 16, 48, 48)),
        Some((256, 96, 288, 128)),
        Some((0, 0, 320, 160)),
        Some((80, 64, 112, 96)),
    ];
    let mut frames = vec![];
    for (i, b) in boxes.iter().enumerate() {
        let seq = i as u64 + 1;
        if let Some((x0, y0, x1, y1)) = b {
            let c = if seq == 5 {
                Rgb([0, 0, 0])
            } else {
                Rgb([255, 255, 255])
            };
            for y in *y0..*y1 {
                for x in *x0..*x1 {
                    screen.put_pixel(x, y, c);
                }
            }
        }
        let mut f = Frame::new(encode(&screen), 320, 160, seq as f64);
        f.seq = seq;
        frames.push(f);
    }
    frames
}

#[tokio::test(flavor = "current_thread")]
async fn openai_crops_keep_a_full_screen_in_context() {
    for (limit, expected) in [(1usize, "FFFFF"), (2, "FCFFC"), (3, "FCCFC")] {
        let frames = crop_frames();
        let ring = Arc::new(ScriptedFrames {
            waits: Mutex::new(frames.clone().into()),
            newest: Mutex::new(frames.clone().into()),
        });
        let ws = MockWs::new(vec![vec![MockRecv::Hang]]);
        let mut backend = OpenAIRealtimeBackend::new(
            Flavor::OpenAI,
            "",
            Some("k".into()),
            "https://api.openai.com/v1",
        )
        .unwrap()
        .with_connector(ws.clone());
        backend.keep_images = limit;
        backend.connect("sys", &[]).await.unwrap();
        let agent = LiveAgent::new(
            Host::new(ring),
            Arc::new(backend),
            None,
            None,
            AgentOpts::default(),
        );
        *agent.fixed_gap.lock().unwrap() = Some(0.0);
        let _ = tokio::time::timeout(Duration::from_millis(400), agent.frames_loop()).await;

        // Replay the wire messages. Even between deletes a crop needs its full screen.
        let mut retained: Vec<(String, char)> = vec![];
        let mut sent = String::new();
        for m in ws.sent_json(0).into_iter().skip(1) {
            if m["type"] == "conversation.item.delete" {
                retained.retain(|(id, _)| id != m["item_id"].as_str().unwrap());
            } else {
                assert!(retained.len() <= limit);
                let content = m["item"]["content"].as_array().unwrap();
                let kind = if content[0]["type"] == "input_text" {
                    'C'
                } else {
                    'F'
                };
                if kind == 'F' {
                    assert_eq!(
                        content.last().unwrap()["image_url"],
                        frames[sent.len()].data_url()
                    );
                }
                retained.push((m["item"]["id"].as_str().unwrap().to_string(), kind));
                sent.push(kind);
            }
            assert_eq!(retained.first().unwrap().1, 'F');
        }
        assert_eq!(sent, expected, "limit {limit}");
        assert!(retained.len() <= limit);
    }
}

#[tokio::test(flavor = "current_thread")]
async fn openai_crops_cannot_outlive_their_screen() {
    let ws = MockWs::new(vec![vec![MockRecv::Hang], vec![MockRecv::Hang]]);
    let backend = OpenAIRealtimeBackend::new(
        Flavor::OpenAI,
        "",
        Some("k".into()),
        "https://api.openai.com/v1",
    )
    .unwrap()
    .with_connector(ws.clone());
    let full = Frame::new(jpeg(320, 160), 320, 160, 0.0);
    let mut crop = Frame::new(jpeg(16, 16), 16, 16, 1.0);
    crop.meta.insert("crop".into(), json!([8, 8, 16, 16]));
    backend.connect("sys", &[]).await.unwrap();
    assert!(backend.send_frame(&full, "").await.unwrap());
    assert!(backend.send_frame(&crop, "update").await.unwrap());
    assert!(!backend.send_frame(&crop, "update").await.unwrap());
    backend.close().await;
    backend.connect("sys", &[]).await.unwrap();
    assert!(!backend.send_frame(&crop, "update").await.unwrap());
    assert!(backend.send_frame(&full, "").await.unwrap());
    backend.close().await;
    let kinds: Vec<String> = ws
        .sent_json(1)
        .iter()
        .map(|m| m["type"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(kinds, ["session.update", "conversation.item.create"]);
}

/// A live agent on a fake backend, a frame ring with one black frame and
/// the FixtureApp AX table.
fn local_agent() -> (Arc<LiveAgent>, Arc<FakeLiveBackend>, Arc<Mutex<usize>>) {
    let ring = Arc::new(FrameRing::new(8));
    ring.push(Frame::new(jpeg(1280, 831), 1280, 831, 0.0));
    let seen = Arc::new(Mutex::new(0usize));
    let s2 = seen.clone();
    let ax: AxQuery = Arc::new(move || {
        *s2.lock().unwrap() += 1;
        Box::pin(async { Some(fixture()) })
    });
    let r2 = ring.clone();
    let resolver = Resolver::new(
        Some(ax),
        None,
        Arc::new(move || rustfall_brain::capture::ring::FrameSource::newest(&*r2)),
        None,
    );
    let backend = Arc::new(FakeLiveBackend::new("fixture", None, 300, 0.0));
    let decider = get_decider("local", &cfg()).unwrap();
    let agent = LiveAgent::new(
        Host::new(ring),
        backend.clone(),
        Some(Arc::new(resolver)),
        Some(decider),
        AgentOpts::default(),
    );
    (agent, backend, seen)
}

#[tokio::test(flavor = "current_thread")]
async fn live_agent_end_to_end_with_fake_backend() {
    let (agent, backend, seen) = local_agent();
    agent.start().await.unwrap();
    // utterance 1, pause, utterance 2, pause: sent like a client mic
    for chunk in [tone(0.6), silence(0.5), tone(0.6), silence(0.5)] {
        for c in chunk.chunks(1920) {
            agent.feed_audio(c.to_vec());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    for _ in 0..100 {
        if backend.results().len() >= 3 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let results = backend.results();
    let trace = agent.trace();
    agent.close().await;
    let acts: Vec<&Value> = results
        .iter()
        .filter(|(n, _)| n == "act")
        .map(|(_, r)| r)
        .collect();
    assert!(
        acts.len() == 2 && acts.iter().all(|a| a["ok"] == true),
        "{results:?}"
    );
    assert!(
        acts[0]["done"][0]
            .as_str()
            .unwrap()
            .starts_with("click 1036 568")
    ); // search field center
    assert!(
        acts[1]["done"][0]
            .as_str()
            .unwrap()
            .starts_with("click 952 640")
    ); // second result center
    assert!(*seen.lock().unwrap() > 0 && trace.iter().any(|t| t.get("vad") == Some(&json!("end"))));
}

#[tokio::test(flavor = "current_thread")]
async fn act_rejects_raw_coordinates_and_unknown_refs() {
    let (a, _, _) = local_agent();
    let raw = a.tool_act(vec!["click 100 100".into()]).await;
    let unknown = a.tool_act(vec!["click @t9".into()]).await;
    let found = a.tool_find("Search button").await;
    let by_ref = a
        .tool_act(vec![format!("click @{}", found["ref"].as_str().unwrap())])
        .await;
    let near = a.tool_act(vec!["click 1200 567".into()]).await; // within 16 px of a find result
    assert!(raw["ok"] == false && raw["error"].as_str().unwrap().contains("raw coordinates"));
    assert!(unknown["ok"] == false && unknown["error"].as_str().unwrap().contains("unknown ref"));
    assert!(found["found"] == true && found["via"] == "ax");
    assert!(
        by_ref["ok"] == true && near["ok"] == true,
        "{by_ref} {near}"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn frame_pacing_fast_when_speaking_slow_when_idle() {
    let (a, _, _) = local_agent();
    let idle = a.frame_gap();
    a.set_last_voice_t(a.host.now());
    let talking = a.frame_gap();
    assert_eq!((idle, talking), (3.0, 1.0));
}

struct Stub {
    space: &'static str,
    reply: &'static str,
    prompt: Arc<Mutex<String>>,
}

impl Provider for Stub {
    fn name(&self) -> String {
        "stub".into()
    }
    fn coordinate_space(&self) -> &str {
        self.space
    }
    fn stream(&self, req: StreamRequest) -> TextStream {
        *self.prompt.lock().unwrap() = req.messages.last().unwrap().content.clone();
        let reply = self.reply.to_string();
        Box::pin(futures_util::stream::iter(vec![Ok(reply)]))
    }
}

#[tokio::test(flavor = "current_thread")]
async fn grounder_follows_the_provider_coordinate_space() {
    let frame = Frame::new(jpeg(1000, 800), 1000, 800, 0.0);
    let p1 = Arc::new(Mutex::new(String::new()));
    let grid = ProviderGrounder::with_provider(
        "g",
        Arc::new(Stub {
            space: "norm1000",
            reply: "click 500 500",
            prompt: p1.clone(),
        }),
    );
    assert_eq!(
        grid.locate("Search", &frame).await.unwrap(),
        Some((500, 400))
    );
    assert!(p1.lock().unwrap().contains("0-1000 grid"));
    let p2 = Arc::new(Mutex::new(String::new()));
    let px = ProviderGrounder::with_provider(
        "p",
        Arc::new(Stub {
            space: "pixels",
            reply: "click 500 500",
            prompt: p2.clone(),
        }),
    );
    assert_eq!(px.locate("Search", &frame).await.unwrap(), Some((500, 500)));
    assert!(p2.lock().unwrap().contains("1000x800"));
}

#[test]
fn make_backend_specs() {
    assert_eq!(
        make_backend(Some("fake:fixture"), &cfg()).unwrap().name(),
        "fake:fixture"
    );
    let e = make_backend(Some("nope:x"), &cfg()).err().unwrap();
    assert!(e.message.contains("unknown live provider"));
}
