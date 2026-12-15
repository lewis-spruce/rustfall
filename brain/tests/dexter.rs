//! The Dexter lane of tests/test_pointer.py: wire format, gesture mapping, a
//! fake dexter-server on a loopback port, the frame guard, config and URL
//! rules and the doctor line. No model. The planner and session cases are in
//! pointer.rs and the server tests.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::future::BoxFuture;
use futures_util::{SinkExt, StreamExt};
use image::{Rgb, RgbImage};
use rmpv::Value;
use rustfall_brain::capture::gate::{decode_jpeg, encode_jpeg};
use rustfall_brain::capture::ring::{FrameRing, FrameSource};
use rustfall_brain::cli::doctor::pointer_check_with;
use rustfall_brain::commands::{LineOpts, Parsed, parse_line};
use rustfall_brain::config::{Config, Overrides, load_config_env};
use rustfall_brain::env::MapEnv;
use rustfall_brain::error::{Error, Result};
use rustfall_brain::point::dexter::{Connect, DexterPointer, WsConn, check_url, cleartext_remote, connect_ws, probe};
use rustfall_brain::point::gestures::{Gesture, GestureKind, Lane, classify_default};
use rustfall_brain::point::wire::{Rect, ServerMsg, decode, pack};
use rustfall_brain::point::{PointDispatch, PointResult, Pointer, get_pointer, guard_for, pointer_url};
use rustfall_brain::privacy::box_around;
use rustfall_brain::types::Frame;
use tokio_tungstenite::tungstenite::Message;

const W: u32 = 400;
const H: u32 = 300;
/// The target app's window in frame px; black elsewhere.
const APP: (u32, u32, u32, u32) = (100, 80, 300, 220);

fn fill(im: &mut RgbImage, (x0, y0, x1, y1): (u32, u32, u32, u32), c: [u8; 3]) {
    for y in y0..y1 {
        for x in x0..x1 {
            im.put_pixel(x, y, Rgb(c));
        }
    }
}

fn masked_jpeg(outside: bool) -> Vec<u8> {
    let mut im = RgbImage::new(W, H);
    fill(&mut im, APP, [200, 200, 200]);
    if outside {
        fill(&mut im, (0, 0, 60, 60), [255, 255, 255]); // something that is not the app
    }
    encode_jpeg(&im, 90).unwrap()
}

fn ring_with(jpeg: Vec<u8>) -> Arc<FrameRing> {
    let ring = Arc::new(FrameRing::default());
    ring.push_seq(&mut Frame::new(jpeg, W, H, 0.0), Some(1));
    ring
}

fn v(x: impl Into<Value>) -> Value {
    x.into()
}

fn map(fields: Vec<(&str, Value)>) -> Value {
    Value::Map(fields.into_iter().map(|(k, v)| (Value::from(k), v)).collect())
}

fn server_config(protocol: i64) -> Vec<(&'static str, Value)> {
    vec![
        ("protocol_version", v(protocol)),
        ("control_hz", v(30)),
        (
            "image_schedule",
            map(vec![
                ("request_stride", v(4)),
                ("images_per_request", v(1)),
                ("image_stride", v(1)),
                ("image_on_every_capture", v(true)),
            ]),
        ),
        (
            "play",
            map(vec![
                ("button_threshold", v(0.5)),
                ("cursor_deadzone", v(0.0)),
                ("scroll_threshold", v(0.5)),
                ("scroll_gain", v(1.0)),
            ]),
        ),
        ("combine", map(vec![("name", v("play_steps")), ("numbers", map(vec![]))])),
        ("model", v("dexter-1-0.8b")),
        ("allowed_features", Value::Array(vec![])),
    ]
}

type Rows = Vec<[f64; 5]>;

fn rows(x: f64, y: f64, left: [u8; 4], right: f64, scroll: f64) -> Rows {
    (0..4).map(|i| [x, y, left[i] as f64, if i == 0 { right } else { 0.0 }, if i == 0 { scroll } else { 0.0 }]).collect()
}

fn mv(x: f64, y: f64) -> Rows {
    rows(x, y, [0; 4], 0.0, 0.0)
}

fn rows_value(r: &Rows) -> Value {
    Value::Array(r.iter().map(|row| Value::Array(row.iter().map(|f| Value::F64(*f)).collect())).collect())
}

fn get<'a>(m: &'a Value, key: &str) -> Option<&'a Value> {
    m.as_map()?.iter().find(|(k, _)| k.as_str() == Some(key)).map(|(_, v)| v)
}

// ------------------------------------------------------------------ fake server
/// Speaks protocol 106. Answers each requested obs with the next scripted step.
#[derive(Default)]
struct Fake {
    steps: Mutex<Vec<(Rows, Option<&'static str>)>>,
    /// (type, message without the frame)
    seen: Mutex<Vec<(String, Value)>>,
    obs_sizes: Mutex<HashSet<(u32, u32)>>,
}

impl Fake {
    fn kinds(&self) -> Vec<String> {
        self.seen.lock().unwrap().iter().map(|(k, _)| k.clone()).collect()
    }
    fn of(&self, kind: &str) -> Vec<Value> {
        self.seen.lock().unwrap().iter().filter(|(k, _)| k == kind).map(|(_, v)| v.clone()).collect()
    }
}

async fn handle(fake: Arc<Fake>, stream: tokio::net::TcpStream) {
    let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
        return;
    };
    while let Some(Ok(msg)) = ws.next().await {
        let Message::Binary(data) = msg else { continue };
        let raw = rmpv::decode::read_value(&mut &data[..]).unwrap();
        let kind = get(&raw, "type").and_then(Value::as_str).unwrap().to_string();
        let without_frame =
            Value::Map(raw.as_map().unwrap().iter().filter(|(k, _)| k.as_str() != Some("frame")).cloned().collect());
        fake.seen.lock().unwrap().push((kind.clone(), without_frame));
        let size = |raw: &Value| {
            let img = decode_jpeg(get(raw, "frame").unwrap().as_slice().unwrap()).unwrap();
            fake.obs_sizes.lock().unwrap().insert(img.dimensions());
        };
        let sid = || get(&raw, "session_id").cloned().unwrap_or(Value::Nil);
        let mut out = vec![];
        match kind.as_str() {
            "config" => out.push(pack("server_config", server_config(106))),
            "view" => out.push(pack("view_set", vec![("capture", Rect::new(50, 40, 300, 220).to_map())])),
            "warmup" => {
                size(&raw);
                out.push(pack("warmup_done", vec![]));
            }
            "session_begin" => out.push(pack("session_ready", vec![("session_id", sid())])),
            "session_end" => out.push(pack("session_ended", vec![("session_id", sid())])),
            "obs" => {
                size(&raw);
                let fid = get(&raw, "frame_id").and_then(Value::as_i64).unwrap();
                out.push(pack("obs_ack", vec![("session_id", sid()), ("frame_id", v(fid))]));
                let step = {
                    let mut steps = fake.steps.lock().unwrap();
                    (get(&raw, "request") == Some(&Value::Boolean(true)) && !steps.is_empty()).then(|| steps.remove(0))
                };
                if let Some((r, status)) = step {
                    let mut fields = vec![
                        ("session_id", sid()),
                        ("rows", rows_value(&r)),
                        ("first_frame_id", v(fid + 2)),
                        ("read_frame_id", v(fid)),
                        ("inference_ms", v(12.5)),
                    ];
                    if let Some(s) = status {
                        fields.push(("step_status", v(s)));
                    }
                    out.push(pack("actions", fields));
                }
            }
            _ => {}
        }
        for m in out {
            if ws.send(Message::Binary(m.into())).await.is_err() {
                return;
            }
        }
    }
}

/// A fake dexter-server on a loopback port, and a connector that reaches it
/// whatever URL the pointer was given.
async fn dexter(steps: Vec<(Rows, Option<&'static str>)>) -> (Arc<Fake>, Connect) {
    let fake = Arc::new(Fake { steps: Mutex::new(steps), ..Fake::default() });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let f = fake.clone();
    tokio::spawn(async move {
        while let Ok((s, _)) = listener.accept().await {
            tokio::spawn(handle(f.clone(), s));
        }
    });
    let connect: Connect = Arc::new(move |_url: &str| connect_ws(&format!("ws://127.0.0.1:{port}/ws"), None));
    (fake, connect)
}

struct Rec {
    lines: Arc<Mutex<Vec<String>>>,
    ok: bool,
}

impl PointDispatch for Rec {
    fn dispatch(&mut self, line: String) -> BoxFuture<'_, bool> {
        self.lines.lock().unwrap().push(line);
        let ok = self.ok;
        Box::pin(async move { ok })
    }
}

fn pointer(connect: Connect, guard: Option<rustfall_brain::point::dexter::Guard>) -> DexterPointer {
    let mut p = DexterPointer::new("ws://127.0.0.1:8770/ws").unwrap();
    p.guard = guard;
    p.max_seconds = 3.0;
    p.connect = Some(connect);
    p
}

struct Run {
    steps: Vec<(Rows, Option<&'static str>)>,
    guard: Option<rustfall_brain::point::dexter::Guard>,
    jpeg: Option<Vec<u8>>,
    ok: bool,
    stop_after_press: bool,
}

impl Run {
    fn new(steps: Vec<(Rows, Option<&'static str>)>) -> Self {
        Run { steps, guard: None, jpeg: None, ok: true, stop_after_press: false }
    }
    async fn go(self) -> (PointResult, Vec<String>, Arc<Fake>) {
        let (fake, connect) = dexter(self.steps).await;
        let lines = Arc::new(Mutex::new(vec![]));
        let mut rec = Rec { lines: lines.clone(), ok: self.ok };
        let p = pointer(connect, self.guard);
        let frames: Arc<dyn FrameSource> = ring_with(self.jpeg.unwrap_or_else(|| masked_jpeg(false)));
        let result = p.point("Click the \"Search\" button", frames, &mut rec, &|| false, self.stop_after_press).await;
        tokio::time::sleep(Duration::from_millis(50)).await; // let session_end land
        let lines = lines.lock().unwrap().clone();
        (result, lines, fake)
    }
}

fn app_guard() -> rustfall_brain::point::dexter::Guard {
    let b = box_around(&[(APP.0 as i64, APP.1 as i64, (APP.2 - APP.0) as i64, (APP.3 - APP.1) as i64)], 0, 0);
    let cfg = Config { pointer_guard_box: format!("{},{},{},{}", b.0, b.1, b.2, b.3), ..Config::default() };
    guard_for(&cfg).unwrap().unwrap()
}

// ------------------------------------------------------------------ wire
#[test]
fn decode_rejects_malformed_server_messages() {
    let ServerMsg::ServerConfig(cfg) = decode(&pack("server_config", server_config(106))).unwrap() else { panic!() };
    assert!(cfg.control_hz == 30 && cfg.request_stride == 4);
    assert!(decode(&pack("server_config", server_config(105))).is_err());
    let good = |over: Vec<(&'static str, Value)>| {
        let mut f: Vec<(&str, Value)> = vec![
            ("session_id", v("s1")),
            ("rows", rows_value(&mv(0.5, 0.5))),
            ("first_frame_id", v(3)),
            ("read_frame_id", v(1)),
            ("inference_ms", v(9.0)),
        ];
        for (k, val) in over {
            match f.iter_mut().find(|(n, _)| *n == k) {
                Some(slot) => slot.1 = val,
                None => f.push((k, val)),
            }
        }
        pack("actions", f)
    };
    let ServerMsg::Actions(a) = decode(&good(vec![])).unwrap() else { panic!() };
    assert_eq!(a.rows[0][..2], [0.5, 0.5]);
    let arr = |vals: Vec<Value>| Value::Array(vec![Value::Array(vals)]);
    for bad in [
        vec![("rows", arr(vec![v(0.5), v(0.5), v(0), v(0)]))],
        vec![("rows", arr(vec![v(f64::NAN), v(0.5), v(0), v(0), v(0)]))],
        vec![("first_frame_id", v(1))],
        vec![("step_status", v("maybe"))],
        vec![("session_id", v("../x"))],
        vec![("rows", arr(vec![v(true), v(0.5), v(0), v(0), v(0)]))],
    ] {
        assert!(decode(&good(bad)).is_err());
    }
    assert!(decode(b"\xc1not msgpack").is_err());
    assert!(decode(&pack("shell", vec![("cmd", v("rm"))])).is_err());
}

// -------------------------------------------------------------- gestures
#[test]
fn classify_reads_each_dexter_gesture() {
    use GestureKind::*;
    let k = |r: Rows, held| classify_default(&r, held).kind;
    assert_eq!(k(mv(0.2, 0.3), false), Move);
    assert_eq!(k(rows(0.2, 0.3, [1, 0, 0, 0], 0.0, 0.0), false), Click);
    assert_eq!(k(rows(0.2, 0.3, [1, 0, 1, 0], 0.0, 0.0), false), Double);
    assert_eq!(k(rows(0.2, 0.3, [0; 4], 1.0, 0.0), false), Right);
    let up = classify_default(&rows(0.2, 0.3, [0; 4], 0.0, 1.0), false);
    let down = classify_default(&rows(0.2, 0.3, [0; 4], 0.0, -1.0), false);
    assert_eq!((up.kind, up.ticks, down.ticks), (Scroll, 1, -1));
    assert_eq!(k(rows(0.2, 0.3, [1; 4], 0.0, 0.0), false), Hold);
    assert_eq!(k(rows(0.2, 0.3, [1; 4], 0.0, 0.0), true), Hold);
    assert_eq!(k(rows(0.2, 0.3, [1, 0, 0, 0], 0.0, 0.0), true), Release);
}

#[test]
fn lane_maps_gestures_to_gated_rustfall_lines() {
    use GestureKind::*;
    let mut lane = Lane::new(Rect::new(50, 40, 300, 200));
    let g = Gesture::new;
    assert_eq!(lane.lines(g(Move, 0.5, 0.5)), ["move 200 140"]);
    assert!(lane.lines(g(Move, 0.501, 0.5)).is_empty()); // under 3 px
    assert_eq!(lane.lines(g(Click, 0.0, 0.0)), ["click 50 40"]);
    assert_eq!(lane.lines(g(Double, 1.0, 1.0)), ["double 349 239"]); // clamped inside the capture
    assert_eq!(lane.lines(g(Right, 0.5, 0.5)), ["click 200 140 right"]);
    assert_eq!(lane.lines(Gesture::scroll(0.5, 0.5, 2)), ["scroll 200 140 0 -80"]); // up
    assert_eq!(lane.lines(Gesture::scroll(0.5, 0.5, -1)), ["scroll 200 140 0 40"]); // down
    // A hold presses nothing; the release sends one drag (or a click if it did not move).
    assert!(lane.lines(g(Hold, 0.1, 0.1)).is_empty());
    assert!(lane.lines(g(Hold, 0.5, 0.1)).is_empty());
    assert_eq!(lane.lines(g(Release, 0.9, 0.1)), ["drag 80 60 320 60"]);
    assert!(lane.lines(g(Hold, 0.1, 0.1)).is_empty());
    assert_eq!(lane.lines(g(Release, 0.1, 0.1)), ["click 80 60"]);
    for line in &lane.sent {
        assert!(matches!(parse_line(line, LineOpts::size(400, 300)), Some(Parsed::Command(_))), "{line}");
    }
}

// ------------------------------------------------------------ end to end
#[tokio::test(flavor = "current_thread")]
async fn pointer_streams_masked_capture_and_maps_steps_to_lines() {
    let steps = vec![
        (mv(0.5, 0.5), None),                           // move toward the button
        (rows(0.5, 0.5, [1, 0, 0, 0], 0.0, 0.0), None), // click it
        (mv(0.5, 0.5), Some("complete")),
    ];
    let (result, lines, fake) = Run::new(steps).go().await;
    assert_eq!(result.status, "done", "{result:?}");
    assert_eq!(lines, ["click 200 150"]); // the move is under 3 px from the start point
    assert!(result.steps == 3 && result.step_ms.len() == 3 && result.inference_ms == [12.5; 3]);
    let kinds = fake.kinds();
    assert_eq!(kinds[..5], ["config", "view", "warmup", "session_begin", "instruction"]);
    assert_eq!(kinds.last().unwrap(), "session_end");
    let view = &fake.of("view")[0];
    let r = |m: &Value, k: &str| get(m, k).and_then(Value::as_i64).unwrap();
    let display = get(view, "display").unwrap();
    assert_eq!((r(display, "x"), r(display, "y"), r(display, "w"), r(display, "h")), (0, 0, W as i64, H as i64));
    // The view asks for the lit (unmasked) app region only.
    let wanted = get(view, "wanted").unwrap();
    assert!((r(wanted, "x") - APP.0 as i64).abs() <= 2 && (r(wanted, "w") - (APP.2 - APP.0) as i64).abs() <= 3);
    assert_eq!(*fake.obs_sizes.lock().unwrap(), HashSet::from([(300, 220)])); // cropped to the capture
    let instruction = &fake.of("instruction")[0];
    assert_eq!(get(instruction, "text").and_then(Value::as_str), Some("Click the \"Search\" button"));
    let obs = fake.of("obs");
    assert!(obs.iter().all(|o| get(o, "state").and_then(Value::as_array).unwrap().len() == 5));
    let ids: Vec<i64> = obs.iter().map(|o| r(o, "frame_id")).collect();
    let mut sorted: Vec<i64> = ids.iter().copied().collect::<HashSet<_>>().into_iter().collect();
    sorted.sort();
    assert_eq!(ids, sorted);
}

#[tokio::test(flavor = "current_thread")]
async fn dry_run_stops_after_the_first_press() {
    let mut steps = vec![(mv(0.2, 0.2), None), (rows(0.2, 0.2, [1, 0, 1, 0], 0.0, 0.0), None)];
    steps.extend((0..20).map(|_| (mv(0.2, 0.2), None)));
    let (result, lines, _) = Run { stop_after_press: true, ..Run::new(steps) }.go().await;
    assert_eq!(result.status, "pressed");
    assert_eq!(lines, ["move 110 84", "double 110 84"]);
    assert!(result.first_press_ms.is_some());
}

#[tokio::test(flavor = "current_thread")]
async fn frame_guard_refuses_before_anything_is_sent() {
    let r = Run { guard: Some(app_guard()), jpeg: Some(masked_jpeg(true)), ..Run::new(vec![(mv(0.5, 0.5), Some("complete"))]) };
    let (result, lines, fake) = r.go().await;
    assert!(result.status == "error" && result.detail.contains("frame guard"), "{result:?}");
    assert!(fake.kinds().is_empty() && lines.is_empty()); // no connection, no frame
    let (ok, _, fake) = Run { guard: Some(app_guard()), ..Run::new(vec![(mv(0.5, 0.5), Some("complete"))]) }.go().await;
    assert_eq!(ok.status, "done");
    assert!(!fake.obs_sizes.lock().unwrap().is_empty());
}

struct SlowFirst {
    lines: Arc<Mutex<Vec<String>>>,
    ring: Arc<FrameRing>,
}

impl PointDispatch for SlowFirst {
    fn dispatch(&mut self, line: String) -> BoxFuture<'_, bool> {
        Box::pin(async move {
            let n = {
                let mut l = self.lines.lock().unwrap();
                l.push(line);
                l.len()
            };
            if n == 1 {
                tokio::time::sleep(Duration::from_millis(400)).await; // the second click gets queued meanwhile
                self.ring.push_seq(&mut Frame::new(masked_jpeg(true), W, H, 1.0), Some(2));
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            true
        })
    }
}

#[tokio::test(flavor = "current_thread")]
async fn guard_failure_mid_run_has_its_own_error_and_drops_queued_lines() {
    let ring = ring_with(masked_jpeg(false));
    let lines = Arc::new(Mutex::new(vec![]));
    let mut steps = vec![(rows(0.3, 0.3, [1, 0, 0, 0], 0.0, 0.0), None), (rows(0.6, 0.6, [1, 0, 0, 0], 0.0, 0.0), None)];
    steps.extend((0..30).map(|_| (mv(0.6, 0.6), None)));
    let (_fake, connect) = dexter(steps).await;
    let p = pointer(connect, Some(app_guard()));
    let mut d = SlowFirst { lines: lines.clone(), ring: ring.clone() };
    let result = p.point("Click OK", ring, &mut d, &|| false, false).await;
    assert!(result.status == "error" && result.detail.starts_with("frame guard refused a frame mid-run"), "{result:?}");
    assert_eq!(*lines.lock().unwrap(), ["click 140 106"]); // the queued second click was dropped
}

#[tokio::test(flavor = "current_thread")]
async fn a_denied_line_stops_the_pointer() {
    let mut steps = vec![(rows(0.3, 0.3, [1, 0, 0, 0], 0.0, 0.0), None)];
    steps.extend((0..20).map(|_| (mv(0.3, 0.3), None)));
    let (result, lines, _) = Run { ok: false, ..Run::new(steps) }.go().await;
    assert_eq!(result.status, "stopped");
    assert_eq!(lines, ["click 140 106"]);
}

#[tokio::test(flavor = "current_thread")]
async fn repeated_presses_stop_at_the_limit() {
    // The app shows no effect (locked screen, slow app): Dexter keeps clicking.
    let steps = (0..20).map(|_| (rows(0.3, 0.3, [1, 0, 0, 0], 0.0, 0.0), None)).collect();
    let (result, lines, _) = Run::new(steps).go().await;
    assert!(result.status == "stopped" && result.detail.contains("press limit"), "{result:?}");
    assert_eq!(lines, ["click 140 106", "click 140 106"]);
}

#[tokio::test(flavor = "current_thread")]
async fn unreachable_server_is_an_error_not_a_crash() {
    let refuse: Connect = Arc::new(|_url: &str| {
        Box::pin(async { Err::<WsConn, _>(Error::new("ConnectionRefusedError", "refused")) })
            as BoxFuture<'static, Result<WsConn>>
    });
    let mut p = DexterPointer::new("ws://127.0.0.1:9/ws").unwrap();
    p.connect = Some(refuse);
    let mut rec = Rec { lines: Arc::new(Mutex::new(vec![])), ok: true };
    let result = p.point("Click OK", ring_with(masked_jpeg(false)), &mut rec, &|| false, false).await;
    assert!(result.status == "error" && result.detail.contains("cannot reach"), "{result:?}");
    // And with no server at all on a real port.
    let p = DexterPointer::new("ws://127.0.0.1:9/ws").unwrap();
    let result = p.point("Click OK", ring_with(masked_jpeg(false)), &mut rec, &|| false, false).await;
    assert!(result.status == "error" && result.detail.contains("cannot reach"), "{result:?}");
}

// ------------------------------------------------------ config and urls
fn empty_config(env: &[(&str, &str)]) -> Config {
    let dir: PathBuf = std::env::temp_dir().join(format!("ff-dexter-{}", rustfall_brain::telemetry::random_hex(8)));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("empty.toml");
    std::fs::write(&path, "").unwrap();
    let cfg = load_config_env(Some(&path), &Overrides::default(), MapEnv::new(env).arc(), None).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    cfg
}

#[test]
fn pointer_config_and_url_rules() {
    let cfg = empty_config(&[("RUSTFALL_POINTER", "dexter"), ("RUSTFALL_DEXTER_URL", "ws://127.0.0.1:8770/ws")]);
    assert_eq!(pointer_url(&cfg.pointer, &cfg).unwrap(), "ws://127.0.0.1:8770/ws");
    assert_eq!(pointer_url("dexter:wss://gpu.example:443/ws", &cfg).unwrap(), "wss://gpu.example:443/ws");
    for bad in ["dexter:http://x/ws", "dexter:ws://x/other", "dexter:ws://x/ws?a=1", "other"] {
        let e = pointer_url(bad, &cfg).unwrap_err();
        assert_eq!(e.kind, "PointerError", "{bad}");
    }
    assert!(pointer_url("dexter", &Config::default()).is_err());
    assert!(get_pointer("", &cfg).unwrap().is_none() && get_pointer("off", &cfg).unwrap().is_none());
    assert_eq!(get_pointer(&cfg.pointer, &cfg).unwrap().unwrap().name(), "dexter");
    assert!(cleartext_remote("ws://10.0.0.5:8765/ws") && !cleartext_remote("ws://127.0.0.1:8770/ws"));
    assert!(!cleartext_remote("wss://gpu.example/ws"));
    for local in ["ws://127.0.0.2:8770/ws", "ws://localhost:8770/ws", "ws://[::1]:8770/ws"] {
        assert!(!cleartext_remote(local) && pointer_url(&format!("dexter:{local}"), &cfg).is_ok(), "{local}");
    }
    assert!(cleartext_remote("ws://gpu.local:8765/ws")); // a name may resolve anywhere
    let e = pointer_url(&format!("dexter:wss://me:secret{}gpu.example/ws", '@'), &cfg).unwrap_err();
    assert!(e.message.contains("user or password"), "{e}");
}

#[test]
fn url_errors_never_print_a_secret() {
    let at = '@';
    let bad = [
        format!("http://user:hunter2{at}gpu.example/ws"), // wrong scheme and a password
        format!("wss://user:hunter2{at}gpu.example/ws"),
        format!("user:hunter2{at}gpu.example/ws"), // no scheme at all
        format!("ftp://hunter2{at}gpu.example"),
        format!("ws://hunter2{at}gpu.example:99999/ws"),
        "ws://[hunter2/ws".to_string(),          // not a URL
        "http://hunter2.example/ws".to_string(), // wrong scheme: the host must not be echoed either
    ];
    for url in bad {
        let e = check_url(&url).unwrap_err();
        assert!(!e.message.contains("hunter2"), "{url}: {e}");
        let e = pointer_url(&format!("dexter:{url}"), &Config::default()).unwrap_err();
        assert!(!e.message.contains("hunter2"));
        let cfg = Config { pointer: format!("dexter:{url}"), ..Config::default() };
        let (line, fix) = pointer_check_with(&cfg, &|_, _| Ok("x".into()));
        assert!(!line.contains("hunter2") && !fix.unwrap_or_default().contains("hunter2"));
    }
}

#[test]
fn remote_cleartext_needs_an_explicit_opt_in() {
    let cfg = empty_config(&[]);
    assert!(pointer_url("dexter:ws://10.0.0.5:8765/ws", &cfg).unwrap_err().message.contains("unencrypted"));
    assert!(pointer_url("dexter:ws://gpu.example:8765/ws", &cfg).unwrap_err().message.contains("unencrypted"));
    let cfg = empty_config(&[("RUSTFALL_DEXTER_ALLOW_CLEARTEXT", "1")]);
    assert!(cfg.dexter_allow_cleartext);
    assert_eq!(pointer_url("dexter:ws://10.0.0.5:8765/ws", &cfg).unwrap(), "ws://10.0.0.5:8765/ws");
}

#[test]
fn doctor_pointer_check() {
    let up = |_: &str, _: Option<String>| -> Result<String> { Ok("model dexter-1-0.8b, 30 Hz, handshake 4 ms".into()) };
    let down = |_: &str, _: Option<String>| -> Result<String> { Err(Error::new("PointerError", "cannot reach it")) };
    let with = |p: &str| Config { pointer: p.into(), ..Config::default() };
    let (line, fix) = pointer_check_with(&Config::default(), &up);
    assert!(line.starts_with("off") && fix.is_none());
    let (line, fix) = pointer_check_with(&with("dexter"), &up);
    assert!(line.contains("MISCONFIGURED") && fix.unwrap().contains("RUSTFALL_DEXTER_URL"));
    let (line, fix) = pointer_check_with(&with("dexter:ws://127.0.0.1:8770/ws"), &up);
    assert!(line.contains("ok, model dexter-1-0.8b") && fix.is_none(), "{line}");
    let (line, fix) = pointer_check_with(&with("dexter:ws://10.1.2.3:8765/ws"), &up);
    assert!(line.contains("MISCONFIGURED") && fix.unwrap().contains("unencrypted"));
    let cfg = Config { dexter_allow_cleartext: true, ..with("dexter:ws://10.1.2.3:8765/ws") };
    let (line, fix) = pointer_check_with(&cfg, &up);
    assert!(line.contains("WARNING") && line.contains("unencrypted") && fix.is_none());
    let (line, fix) = pointer_check_with(&with("dexter:ws://127.0.0.1:8770/ws"), &down);
    assert!(line.contains("NOT REACHABLE") && fix.unwrap().contains("dexter-server"));
}

#[tokio::test(flavor = "current_thread")]
async fn probe_handshake_sends_no_frames() {
    let (fake, connect) = dexter(vec![]).await;
    let status = probe("ws://127.0.0.1:8770/ws", None, 3.0, Some(connect)).await.unwrap();
    assert!(status.contains("dexter-1-0.8b") && status.contains("30 Hz"), "{status}");
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(fake.kinds(), ["config"]);
}
