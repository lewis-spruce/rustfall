//! The always-on live session: one realtime model hears the user and watches
//! the screen; its function calls become rustfall line commands.
//!
//! ```text
//! mic PCM ──────────────┐
//! screen frames (≤fps) ─┼─> LiveBackend (Gemini Live / OpenAI Realtime / Qwen)
//!                       │         │ tool calls          │ transcripts, audio
//!                       │         v                     v
//!                       │   act / find / check / say / task   -> client bubble, speaker
//!                       │     │      │      │            └─ delegate -> planner loop
//!                       │     │      │      └─ Decider
//!                       │     │      └─ Resolver: AX tree -> grounding model
//!                       │     └─ host.live_act -> safety gate -> client commands
//! ```
//!
//! The agent talks to its session through `LiveHost` (the server session
//! implements it; tests use a stub).

use std::io::Cursor;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use futures_util::future::BoxFuture;
use image::{GrayImage, RgbImage};
use regex::Regex;
use serde_json::{Map, Value, json};

use super::base::{LiveBackend, LiveEvent, Usage};
use super::resolve::{Found, Resolver};
use crate::capture::ring::{FrameRing, FrameSource};
use crate::commands::{Args, LineOpts, POINTER, Parsed, parse_line};
use crate::decide::base::{DecideInput, Decider, Kind, Question};
use crate::providers::http::value_str;
use crate::pyfmt::{py_repr, py_round, take_chars};
use crate::types::{Frame, ToolSpec};

pub fn live_prompt() -> String {
    let (os, mod_key) = if cfg!(windows) {
        ("Windows PC", "ctrl")
    } else {
        ("Mac", "cmd")
    };
    format!(
        r#"You are rustfall, a voice and screen assistant on the user's {os}. You hear the user live and see their screen as a video (about one frame per second; the newest frame is the current screen).

Act with tools as soon as the request is clear, even mid-sentence; harmless steps need no permission. Keep spoken replies to a few words and never read out coordinates.

Tools:
- act(lines): run rustfall command lines in order, one per item:
    click @"target"    double @"target"    move @"target"    scroll @"target" 0 5
    type "text"        press enter         press {mod_key}+a       wait 300
  @"target" is a short description of a visible element ("search field", "Search button", "second result"); rustfall locates it. A ref from find (@t1) also works. Never write pixel coordinates.
  To fill a field: click @"the field", then type "text", then press enter if it should submit.
- find(target): check whether an element exists and where; returns a ref like t1.
- check(question): yes/no question about the current screen, answered by a fast verifier. Use it to confirm an outcome instead of guessing.
- say(text): show a short message on screen (for things the user must read).
- task(op, text): op "delegate" hands long or multi-app jobs to the planner (it works while you keep talking; you get a note when it ends), "add" notes a task for later, "status" lists tasks, "stop" stops the delegated job.

If a tool fails, fix it or tell the user in a few words. If the user corrects you, follow the correction. Spelled letters ("J E V") mean that exact word."#
    )
}

pub fn tools() -> Vec<ToolSpec> {
    let t = |name: &str, desc: &str, params: Value| ToolSpec {
        name: name.into(),
        description: desc.into(),
        parameters: params,
    };
    vec![
        t(
            "act",
            "Run rustfall command lines in order (click @\"target\", type \"text\", press KEY, scroll, wait). Use @\"description\" or a find ref instead of coordinates.",
            json!({"type": "object", "properties": {"lines": {"type": "array", "items": {"type": "string"}, "description": "One command per item."}}, "required": ["lines"]}),
        ),
        t(
            "find",
            "Locate a visible UI element by description. Returns a ref (t1, t2...) for act, or found=false.",
            json!({"type": "object", "properties": {"target": {"type": "string"}}, "required": ["target"]}),
        ),
        t(
            "check",
            "Ask a fast verifier a yes/no question about the current screen, e.g. 'Does the result list show Jev?'.",
            json!({"type": "object", "properties": {"question": {"type": "string"}}, "required": ["question"]}),
        ),
        t(
            "say",
            "Show a short message to the user on screen.",
            json!({"type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"]}),
        ),
        t(
            "task",
            "Task list and delegation. op: delegate (planner runs a long job in the background), add, status, stop.",
            json!({"type": "object", "properties": {"op": {"type": "string", "enum": ["delegate", "add", "status", "stop"]}, "text": {"type": "string"}}, "required": ["op"]}),
        ),
    ]
}

static REF: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"@(?:"([^"]+)"|'([^']+)'|(t\d+)\b)"#).unwrap());
pub const RAW_TOLERANCE_PX: i64 = 16;

/// Frames the agent watches.
pub trait LiveFrames: Send + Sync {
    fn newest(&self) -> Option<Frame>;
    fn wait_for<'a>(
        &'a self,
        pred: Box<dyn Fn(&Frame) -> bool + Send + Sync + 'a>,
        timeout: f64,
    ) -> BoxFuture<'a, Option<Frame>>;
}

impl LiveFrames for FrameRing {
    fn newest(&self) -> Option<Frame> {
        FrameSource::newest(self)
    }
    fn wait_for<'a>(
        &'a self,
        pred: Box<dyn Fn(&Frame) -> bool + Send + Sync + 'a>,
        timeout: f64,
    ) -> BoxFuture<'a, Option<Frame>> {
        Box::pin(FrameRing::wait_for(self, move |f| pred(f), timeout))
    }
}

/// What the agent needs from its session (the server session implements it).
pub trait LiveHost: Send + Sync {
    /// session clock seconds
    fn now(&self) -> f64;
    fn frames(&self) -> Arc<dyn LiveFrames>;
    /// Send a protocol event to the client (`kind`, data object).
    fn emit(&self, kind: &str, data: Value) -> BoxFuture<'_, ()>;
    /// Binary media to the client (channel 3 = agent audio).
    fn emit_media(&self, channel: u8, data: Vec<u8>) -> BoxFuture<'_, ()>;
    /// Run lines through the safety gate and the client; one status per line.
    fn live_act(&self, lines: Vec<String>) -> BoxFuture<'_, Vec<String>>;
    /// Start a planner job; Ok({"task_id", "state"}) or Err(message).
    fn start_task(&self, text: String) -> BoxFuture<'_, std::result::Result<Value, String>>;
    /// Add a task and publish the list; returns its id.
    fn add_task(&self, text: String) -> BoxFuture<'_, i64>;
    fn stop(&self) -> BoxFuture<'_, ()>;
    /// `describe()` of every task, oldest first.
    fn describe_tasks(&self) -> Vec<Value>;
    /// Wait for the running job, then `describe()` the task.
    fn wait_delegate(&self, task_id: i64) -> BoxFuture<'_, Value>;
}

#[derive(Debug, Clone, Default)]
pub struct LiveMetrics {
    pub started_t: f64,
    pub frames_sent: u64,
    pub frames_skipped: u64,
    pub crops_sent: u64,
    pub audio_s: f64,
    pub tool_calls: Vec<Value>,
    pub usage: Usage,
    pub decisions: u64,
    pub decision_tokens: u64,
    pub interrupts: u64,
    pub errors: Vec<String>,
    pub speech_events: Vec<(f64, bool)>,
}

/// Cheap energy check on PCM16LE (RMS over full scale) of the first 100 ms.
pub fn voiced(pcm: &[u8], threshold: f64) -> bool {
    let n = (pcm.len() / 2 * 2).min(4800);
    let a: Vec<i16> = pcm[..n]
        .chunks_exact(2)
        .map(|c| i16::from_le_bytes([c[0], c[1]]))
        .collect();
    if a.is_empty() {
        return false;
    }
    let sub: Vec<f64> = a.iter().step_by(4).map(|x| *x as f64).collect();
    (sub.iter().map(|x| x * x).sum::<f64>() / sub.len() as f64).sqrt() / 32768.0 > threshold
}

pub const VOICED_THRESHOLD: f64 = 0.01;

/// (changed fraction 0..1, bounding box x0 y0 x1 y1 in `cur` pixels).
pub fn diff_box(
    prev: Option<&RgbImage>,
    cur: &RgbImage,
    threshold: u8,
) -> (f64, Option<(u32, u32, u32, u32)>) {
    let (cw, ch) = cur.dimensions();
    let Some(prev) = prev.filter(|p| p.dimensions() == (cw, ch)) else {
        return (1.0, Some((0, 0, cw, ch)));
    };
    let w = 160u32;
    let h = ((ch as f64 * w as f64 / cw as f64).round_ties_even() as u32).max(1);
    let gray = |im: &RgbImage| -> GrayImage {
        let g = image::DynamicImage::ImageRgb8(im.clone()).to_luma8();
        image::imageops::resize(&g, w, h, image::imageops::FilterType::CatmullRom)
    };
    let (a, b) = (gray(prev), gray(cur));
    let (mut x0, mut y0, mut x1, mut y1) = (u32::MAX, u32::MAX, 0u32, 0u32);
    for (x, y, p) in a.enumerate_pixels() {
        if p[0].abs_diff(b.get_pixel(x, y)[0]) > threshold {
            x0 = x0.min(x);
            y0 = y0.min(y);
            x1 = x1.max(x + 1);
            y1 = y1.max(y + 1);
        }
    }
    if x0 == u32::MAX {
        return (0.0, None);
    }
    let (sx, sy) = (cw as f64 / w as f64, ch as f64 / h as f64);
    let full = (
        (x0 as f64 * sx) as u32,
        (y0 as f64 * sy) as u32,
        (x1 as f64 * sx) as u32 + 1,
        (y1 as f64 * sy) as u32 + 1,
    );
    (
        (x1 - x0) as f64 * (y1 - y0) as f64 / (w * h) as f64,
        Some(full),
    )
}

#[derive(Default)]
struct AgentState {
    last_voice_t: f64,
    last_tool_t: f64,
    trace: Vec<Value>,
    metrics: LiveMetrics,
    refs: Vec<(String, Found)>,
    last_act_t: Option<f64>,
    agent_text: String,
    user_text: String,
    closed: bool,
}

/// Agent knobs.
#[derive(Debug, Clone, Copy)]
pub struct AgentOpts {
    pub crop_below: f64,
    pub keepalive_s: f64,
    /// one frame per `idle_gap_s` while nobody speaks or acts
    pub idle_gap_s: f64,
    pub busy_hold_s: f64,
}

impl Default for AgentOpts {
    fn default() -> Self {
        AgentOpts {
            crop_below: 0.3,
            keepalive_s: 60.0,
            idle_gap_s: 3.0,
            busy_hold_s: 4.0,
        }
    }
}

pub struct LiveAgent {
    pub host: Arc<dyn LiveHost>,
    pub backend: Arc<dyn LiveBackend>,
    pub resolver: Option<Arc<Resolver>>,
    pub decider: Option<Arc<dyn Decider>>,
    pub opts: AgentOpts,
    /// Overrides `frame_gap()` (tests).
    pub fixed_gap: Mutex<Option<f64>>,
    st: Mutex<AgentState>,
    running_tools: AtomicUsize,
    cancel_epoch: tokio::sync::watch::Sender<u64>,
    tool_tasks: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    loops: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    audio_tx: tokio::sync::mpsc::Sender<Vec<u8>>,
    audio_rx: Mutex<Option<tokio::sync::mpsc::Receiver<Vec<u8>>>>,
    act_lock: tokio::sync::Mutex<()>,
}

fn err_text(e: &crate::error::Error) -> String {
    format!("{}: {}", e.kind, e.message)
}

impl LiveAgent {
    pub fn new(
        host: Arc<dyn LiveHost>,
        backend: Arc<dyn LiveBackend>,
        resolver: Option<Arc<Resolver>>,
        decider: Option<Arc<dyn Decider>>,
        opts: AgentOpts,
    ) -> Arc<Self> {
        let (tx, rx) = tokio::sync::mpsc::channel(500);
        Arc::new(LiveAgent {
            host,
            backend,
            resolver,
            decider,
            opts,
            fixed_gap: Mutex::new(None),
            st: Mutex::new(AgentState {
                last_voice_t: -1e9,
                last_tool_t: -1e9,
                ..Default::default()
            }),
            running_tools: AtomicUsize::new(0),
            cancel_epoch: tokio::sync::watch::channel(0).0,
            tool_tasks: Mutex::new(Vec::new()),
            loops: Mutex::new(Vec::new()),
            audio_tx: tx,
            audio_rx: Mutex::new(Some(rx)),
            act_lock: tokio::sync::Mutex::new(()),
        })
    }

    // ------------------------------------------------------------ lifecycle

    pub async fn start(self: &Arc<Self>) -> crate::error::Result<()> {
        self.backend.connect(&live_prompt(), &tools()).await?;
        self.st.lock().unwrap().metrics.started_t = self.host.now();
        let (a, b, c) = (self.clone(), self.clone(), self.clone());
        let rx = self.audio_rx.lock().unwrap().take();
        let mut loops = self.loops.lock().unwrap();
        loops.push(tokio::spawn(async move { a.events_loop().await }));
        loops.push(tokio::spawn(async move { b.frames_loop().await }));
        if let Some(rx) = rx {
            loops.push(tokio::spawn(async move { c.audio_loop(rx).await }));
        }
        Ok(())
    }

    pub async fn close(&self) {
        self.st.lock().unwrap().closed = true;
        self.cancel_tools();
        let loops: Vec<_> = self.loops.lock().unwrap().drain(..).collect();
        for l in &loops {
            l.abort();
        }
        for l in loops {
            let _ = l.await;
        }
        self.backend.close().await;
    }

    /// Stop running tools; each replies "stopped by the user".
    pub fn cancel_tools(&self) {
        self.cancel_epoch.send_modify(|e| *e += 1);
    }

    pub fn is_closed(&self) -> bool {
        self.st.lock().unwrap().closed
    }

    /// Client mic PCM16 24 kHz. Never blocks the receive loop.
    pub fn feed_audio(&self, pcm: Vec<u8>) {
        let _ = self.audio_tx.try_send(pcm);
    }

    pub fn trace(&self) -> Vec<Value> {
        self.st.lock().unwrap().trace.clone()
    }

    pub fn metrics(&self) -> LiveMetrics {
        self.st.lock().unwrap().metrics.clone()
    }

    pub fn set_last_voice_t(&self, t: f64) {
        self.st.lock().unwrap().last_voice_t = t;
    }

    // ---------------------------------------------------------------- pumps

    async fn audio_loop(&self, mut rx: tokio::sync::mpsc::Receiver<Vec<u8>>) {
        while let Some(pcm) = rx.recv().await {
            {
                let mut st = self.st.lock().unwrap();
                st.metrics.audio_s += pcm.len() as f64 / 2.0 / 24000.0;
                if voiced(&pcm, VOICED_THRESHOLD) {
                    st.last_voice_t = self.host.now();
                }
            }
            if let Err(e) = self.backend.send_audio(&pcm, 24000).await {
                self.st
                    .lock()
                    .unwrap()
                    .metrics
                    .errors
                    .push(take_chars(&err_text(&e), 200).to_string());
            }
        }
    }

    /// Seconds between frames right now: the backend's max fps while the
    /// user speaks or the agent acts, one frame per `idle_gap_s` otherwise.
    pub fn frame_gap(&self) -> f64 {
        if let Some(g) = *self.fixed_gap.lock().unwrap() {
            return g;
        }
        let now = self.host.now();
        let st = self.st.lock().unwrap();
        let busy = now - st.last_voice_t < 1.0
            || now - st.last_tool_t < self.opts.busy_hold_s
            || self.running_tools.load(Ordering::SeqCst) > 0;
        let fast = 1.0 / self.backend.max_fps().max(0.05);
        if busy {
            fast
        } else {
            fast.max(self.opts.idle_gap_s)
        }
    }

    /// Change-gated frames at <= the backend's fps (paced by activity);
    /// crops of small changes for backends that bill each image separately.
    pub async fn frames_loop(&self) {
        let ring = self.host.frames();
        let mut last_seq = 0u64;
        let mut last_sent: Option<Instant> = None;
        let mut prev: Option<RgbImage> = None;
        loop {
            let seq = last_seq;
            let got = ring
                .wait_for(Box::new(move |f: &Frame| f.seq > seq), 5.0)
                .await;
            if got.is_none() {
                let idle = self.backend.idle_s();
                if let Some(f) = ring.newest() {
                    if prev.is_some() && idle > self.opts.keepalive_s {
                        let _ = self.backend.send_frame(&f, "").await; // keeps the idle timer away
                    }
                }
                continue;
            }
            // Wait out the gap, but wake early when the user starts talking.
            loop {
                let since = last_sent.map(|t| t.elapsed().as_secs_f64()).unwrap_or(1e9);
                let wait = self.frame_gap() - since;
                if wait <= 0.0 {
                    break;
                }
                tokio::time::sleep(Duration::from_secs_f64(wait.min(0.1))).await;
            }
            let Some(f) = ring.newest() else { continue };
            last_seq = f.seq;
            let Ok(img) = image::load_from_memory_with_format(&f.jpeg, image::ImageFormat::Jpeg)
            else {
                continue;
            };
            let img = img.to_rgb8();
            let (frac, bx) = diff_box(prev.as_ref(), &img, 24);
            let Some(bx) = bx else {
                self.st.lock().unwrap().metrics.frames_skipped += 1;
                continue;
            };
            let (mut send, mut note) = (f.clone(), String::new());
            if self.backend.prefers_crops() && prev.is_some() && frac < self.opts.crop_below {
                if let Some((c, n)) = crop(&f, &img, bx) {
                    (send, note) = (c, n);
                    self.st.lock().unwrap().metrics.crops_sent += 1;
                }
            }
            if let Ok(true) = self.backend.send_frame(&send, &note).await {
                self.st.lock().unwrap().metrics.frames_sent += 1;
                last_sent = Some(Instant::now());
                prev = Some(img);
            }
        }
    }

    async fn events_loop(self: Arc<Self>) {
        let backend = self.backend.clone();
        let mut events = backend.events();
        while let Some(ev) = events.next().await {
            self.on_event(&ev).await;
            if ev.kind == "closed" {
                self.host.emit("live.state", json!({"on": false, "provider": self.backend.name(), "error": "live session closed"})).await;
                return;
            }
        }
    }

    pub async fn on_event(self: &Arc<Self>, ev: &LiveEvent) {
        let h = &self.host;
        let now = h.now();
        match ev.kind.as_str() {
            "tool_call" => self.spawn_tool(ev.clone()),
            "transcript_in" => {
                let text = {
                    let mut st = self.st.lock().unwrap();
                    st.user_text = if ev.is_final {
                        ev.text.clone()
                    } else {
                        format!("{}{}", st.user_text, ev.text)
                    };
                    let u = tail(&st.user_text, 200);
                    st.trace.push(json!({"t": py_round(now, 3), "user": u}));
                    tail(&st.user_text, 400)
                };
                h.emit(
                    "live.transcript",
                    json!({"role": "user", "text": text, "final": ev.is_final}),
                )
                .await;
            }
            "transcript_out" => {
                let text = {
                    let mut st = self.st.lock().unwrap();
                    st.agent_text.push_str(&ev.text);
                    tail(&st.agent_text, 400)
                };
                h.emit(
                    "live.transcript",
                    json!({"role": "agent", "text": text, "final": false}),
                )
                .await;
            }
            "audio_out" => h.emit_media(3, ev.audio.clone()).await,
            "activity" => {
                {
                    let mut st = self.st.lock().unwrap();
                    st.metrics.speech_events.push((now, ev.active));
                    st.trace.push(json!({"t": py_round(now, 3), "vad": if ev.active { "start" } else { "end" }}));
                    if ev.active {
                        st.user_text.clear();
                    }
                }
                h.emit("live.activity", json!({"who": "user", "active": ev.active}))
                    .await;
            }
            "interrupted" => {
                self.st.lock().unwrap().metrics.interrupts += 1;
                h.emit(
                    "live.activity",
                    json!({"who": "agent", "active": false, "interrupted": true}),
                )
                .await;
            }
            "turn_complete" => {
                let text = {
                    let mut st = self.st.lock().unwrap();
                    let t = std::mem::take(&mut st.agent_text);
                    if t.trim().is_empty() {
                        None
                    } else {
                        st.trace
                            .push(json!({"t": py_round(now, 3), "agent": tail(&t, 200)}));
                        Some(tail(&t, 400))
                    }
                };
                if let Some(text) = text {
                    h.emit(
                        "live.transcript",
                        json!({"role": "agent", "text": text, "final": true}),
                    )
                    .await;
                }
            }
            "usage" => {
                if let Some(u) = &ev.usage {
                    self.st.lock().unwrap().metrics.usage.add(u);
                }
            }
            "error" => self
                .st
                .lock()
                .unwrap()
                .metrics
                .errors
                .push(take_chars(&ev.text, 200).to_string()),
            _ => {}
        }
    }

    // ---------------------------------------------------------------- tools

    fn spawn_tool(self: &Arc<Self>, ev: LiveEvent) {
        let me = self.clone();
        self.running_tools.fetch_add(1, Ordering::SeqCst);
        let mut cancel = self.cancel_epoch.subscribe();
        let handle = tokio::spawn(async move {
            let t0 = me.host.now();
            me.st.lock().unwrap().last_tool_t = t0;
            let result = tokio::select! {
                r = me.run_tool(&ev.name, &ev.args) => Some(r),
                _ = cancel.changed() => None,
            };
            match result {
                None => {
                    me.reply(&ev, json!({"ok": false, "error": "stopped by the user"}))
                        .await;
                }
                Some(result) => {
                    let done = me.host.now();
                    {
                        let mut st = me.st.lock().unwrap();
                        st.last_tool_t = done;
                        let ok = result.get("ok").and_then(Value::as_bool).unwrap_or(true);
                        let args = Value::Object(ev.args.clone());
                        st.metrics.tool_calls.push(json!({"t": t0, "done_t": done, "name": ev.name, "args": args, "ok": ok}));
                        st.trace.push(json!({"t": py_round(t0, 3), "ms": ((done - t0) * 1000.0).round_ties_even() as i64,
                                             "tool": ev.name, "args": args, "result": result}));
                    }
                    me.reply(&ev, result).await;
                }
            }
            me.running_tools.fetch_sub(1, Ordering::SeqCst);
        });
        let mut tasks = self.tool_tasks.lock().unwrap();
        tasks.retain(|t| !t.is_finished());
        tasks.push(handle);
    }

    /// Run one tool by name; errors become `{"ok": false, "error": ...}`.
    pub async fn run_tool(self: &Arc<Self>, name: &str, args: &Map<String, Value>) -> Value {
        let allowed: &[&str] = match name {
            "act" => &["lines"],
            "find" => &["target"],
            "check" => &["question"],
            "say" => &["text"],
            "task" => &["op", "text"],
            _ => return json!({"ok": false, "error": format!("unknown tool {name}")}),
        };
        if let Some(k) = args.keys().find(|k| !allowed.contains(&k.as_str())) {
            let msg = format!(
                "bad arguments: tool_{name}() got an unexpected keyword argument {}",
                py_repr(k)
            );
            return json!({"ok": false, "error": take_chars(&msg, 200)});
        }
        let s = |k: &str, d: &str| args.get(k).map(value_str).unwrap_or_else(|| d.to_string());
        match name {
            "act" => {
                let lines: Vec<String> = match args.get("lines") {
                    Some(Value::String(t)) => t
                        .lines()
                        .filter(|l| !l.trim().is_empty())
                        .map(str::to_string)
                        .collect(),
                    Some(Value::Array(a)) => a.iter().map(value_str).collect(),
                    _ => vec![],
                };
                self.tool_act(lines).await
            }
            "find" => self.tool_find(&s("target", "")).await,
            "check" => self.tool_check(&s("question", "")).await,
            "say" => self.tool_say(&s("text", "")).await,
            _ => self.tool_task(&s("op", "status"), &s("text", "")).await,
        }
    }

    async fn reply(&self, ev: &LiveEvent, result: Value) {
        if let Err(e) = self
            .backend
            .send_tool_result(&ev.call_id, &ev.name, result)
            .await
        {
            self.st
                .lock()
                .unwrap()
                .metrics
                .errors
                .push(take_chars(&format!("tool reply: {}", e.message), 200).to_string());
        }
    }

    fn add_ref(&self, f: Found) -> String {
        let mut st = self.st.lock().unwrap();
        let key = format!("t{}", st.refs.len() + 1);
        st.refs.push((key.clone(), f));
        key
    }

    pub async fn tool_find(&self, target: &str) -> Value {
        let Some(r) = &self.resolver else {
            return json!({"ok": false, "error": "no resolver"});
        };
        let Some(f) = r.find(target, 0.6).await else {
            return json!({"ok": true, "found": false, "target": target});
        };
        let params = json!({"x": f.x - 14, "y": f.y - 14, "w": 28, "h": 28});
        self.host
            .emit(
                "ink.draw",
                json!({"shape": "circle", "params": params, "color": "#4285ff", "ttl_ms": 900}),
            )
            .await;
        let (label, via) = (f.label.clone(), f.via.clone());
        json!({"ok": true, "found": true, "ref": self.add_ref(f), "label": label, "via": via})
    }

    /// Replace @"target" / @tN with coordinates. Ok(line) or Err(message).
    async fn resolve_line(&self, line: &str) -> std::result::Result<String, String> {
        if let Some(m) = REF.captures(line) {
            let whole = m.get(0).unwrap();
            let desc = m.get(1).or(m.get(2)).map(|d| d.as_str().to_string());
            let f = match desc {
                Some(desc) => {
                    let r = self.resolver.as_ref().ok_or("no resolver")?;
                    let f = r
                        .find(&desc, 1.5)
                        .await
                        .ok_or_else(|| format!("could not find {} on screen", py_repr(&desc)))?;
                    self.add_ref(f.clone());
                    f
                }
                None => {
                    let key = m.get(3).unwrap().as_str();
                    let st = self.st.lock().unwrap();
                    st.refs
                        .iter()
                        .find(|(k, _)| k == key)
                        .map(|(_, f)| f.clone())
                        .ok_or_else(|| format!("unknown ref {key}"))?
                }
            };
            return Ok(format!(
                "{}{} {}{}",
                &line[..whole.start()],
                f.x,
                f.y,
                &line[whole.end()..]
            ));
        }
        let frame = self.host.frames().newest();
        let opts = LineOpts {
            width: frame.as_ref().map(|f| f.width as i64),
            height: frame.as_ref().map(|f| f.height as i64),
            ..Default::default()
        };
        let cmd = match parse_line(line, opts) {
            None => return Err(format!("not a command: {}", py_repr(line))),
            Some(Parsed::Rejected(r)) => {
                return Err(format!("bad line {}: {}", py_repr(line), r.reason));
            }
            Some(Parsed::Command(c)) => c,
        };
        if POINTER.contains(&cmd.verb.as_str()) {
            let xy = match cmd.args {
                Args::Xy { x, y }
                | Args::Click { x, y, .. }
                | Args::Scroll { x, y, .. }
                | Args::Rect { x, y, .. } => Some((x, y)),
                Args::Line { x1, y1, .. } => Some((x1, y1)),
                _ => None,
            };
            let near = xy.is_some_and(|(x, y)| {
                self.st.lock().unwrap().refs.iter().any(|(_, f)| {
                    (f.x - x).abs() <= RAW_TOLERANCE_PX && (f.y - y).abs() <= RAW_TOLERANCE_PX
                })
            });
            if !near {
                return Err(format!(
                    "{}: use @\"description\" or a find ref, not raw coordinates",
                    py_repr(line)
                ));
            }
        }
        Ok(line.to_string())
    }

    pub async fn tool_act(&self, lines: Vec<String>) -> Value {
        if lines.is_empty() {
            return json!({"ok": false, "error": "no lines"});
        }
        let mut done: Vec<String> = vec![];
        let _g = self.act_lock.lock().await;
        for line in lines.iter().take(12) {
            let resolved = match self.resolve_line(line.trim()).await {
                Ok(l) => l,
                Err(e) => return json!({"ok": false, "done": done, "error": e}),
            };
            let out = self.host.live_act(vec![resolved]).await;
            let status = out.last().cloned().unwrap_or_else(|| "no result".into());
            done.push(status.clone());
            self.st.lock().unwrap().last_act_t = Some(self.host.now());
            if ["denied", "error", "skipped", "busy"]
                .iter()
                .any(|w| status.contains(w))
            {
                return json!({"ok": false, "done": done, "error": status});
            }
        }
        json!({"ok": true, "done": done})
    }

    pub async fn tool_check(&self, question: &str) -> Value {
        let ring = self.host.frames();
        let last = self.st.lock().unwrap().last_act_t;
        if let Some(t) = last {
            // look at a frame taken after the last action
            ring.wait_for(Box::new(move |f: &Frame| f.t > t + 0.15), 1.2)
                .await;
        }
        let Some(frame) = ring.newest() else {
            return json!({"ok": false, "error": "no screen frame"});
        };
        let Some(decider) = &self.decider else {
            return json!({"ok": false, "error": "no decider"});
        };
        let q = Question {
            name: "check".into(),
            kind: Kind::Predicate,
            instructions: if question.is_empty() {
                "Is the task done?".into()
            } else {
                question.into()
            },
            options: None,
            levels: None,
        };
        let input = DecideInput::default().with_images(vec![frame]);
        let answers = match tokio::time::timeout(
            Duration::from_secs(8),
            decider.decide(std::slice::from_ref(&q), input),
        )
        .await
        {
            Err(_) => return json!({"ok": false, "error": "TimeoutError: "}),
            Ok(Err(e)) => return json!({"ok": false, "error": take_chars(&err_text(&e), 200)}),
            Ok(Ok(a)) => a,
        };
        self.st.lock().unwrap().metrics.decisions += 1;
        match answers.first().and_then(|a| a.probability) {
            None => json!({"ok": false, "error": "no answer"}),
            Some(p) => {
                json!({"ok": true, "answer": if p >= 0.5 { "yes" } else { "no" }, "probability": py_round(p, 2)})
            }
        }
    }

    pub async fn tool_say(&self, text: &str) -> Value {
        self.host
            .emit("say", json!({"text": take_chars(text, 300)}))
            .await;
        json!({"ok": true})
    }

    pub async fn tool_task(self: &Arc<Self>, op: &str, text: &str) -> Value {
        let h = &self.host;
        match op {
            "delegate" => {
                if text.trim().is_empty() {
                    return json!({"ok": false, "error": "delegate needs text"});
                }
                let t = match h.start_task(text.to_string()).await {
                    Ok(t) => t,
                    Err(e) => return json!({"ok": false, "error": e}),
                };
                let id = t.get("task_id").and_then(Value::as_i64).unwrap_or(0);
                let me = self.clone();
                self.running_tools.fetch_add(1, Ordering::SeqCst);
                let watcher = tokio::spawn(async move {
                    let d = me.host.wait_delegate(id).await;
                    let note = d
                        .get("notes")
                        .and_then(Value::as_array)
                        .and_then(|n| n.last())
                        .map(value_str)
                        .unwrap_or_default();
                    let state = d.get("state").map(value_str).unwrap_or_default();
                    let msg =
                        format!("[rustfall note] Delegated task #{id} ended ({state}): {note}");
                    let _ = me.backend.send_text(take_chars(&msg, 500)).await;
                    me.running_tools.fetch_sub(1, Ordering::SeqCst);
                });
                self.tool_tasks.lock().unwrap().push(watcher);
                json!({"ok": true, "task_id": id, "state": t.get("state").cloned().unwrap_or(Value::Null),
                       "note": "the planner is working; you will get a note when it ends"})
            }
            "add" => json!({"ok": true, "task_id": h.add_task(text.to_string()).await}),
            "stop" => {
                h.stop().await;
                json!({"ok": true})
            }
            _ => {
                let all = h.describe_tasks();
                let skip = all.len().saturating_sub(8);
                json!({"ok": true, "tasks": all[skip..].to_vec()})
            }
        }
    }

    // ---------------------------------------------------------------- report

    pub fn summary(&self) -> Value {
        let st = self.st.lock().unwrap();
        let m = &st.metrics;
        let mins = ((self.host.now() - m.started_t) / 60.0).max(1e-6);
        let skip = m.errors.len().saturating_sub(5);
        json!({
            "provider": self.backend.name(),
            "frames_sent": m.frames_sent,
            "frames_per_min": py_round(m.frames_sent as f64 / mins, 1),
            "crops_sent": m.crops_sent,
            "audio_s": py_round(m.audio_s, 1),
            "tool_calls": m.tool_calls.len(),
            "usage": m.usage.to_json(),
            "cost_usd": py_round(m.usage.cost(&self.backend.model()), 5),
            "resolver": self.resolver.as_ref().map(|r| r.stats_json()).unwrap_or(json!({})),
            "decisions": m.decisions,
            "interrupts": m.interrupts,
            "errors": m.errors[skip..].to_vec(),
        })
    }
}

fn tail(s: &str, n: usize) -> String {
    let count = s.chars().count();
    s.chars().skip(count.saturating_sub(n)).collect()
}

/// The changed region (padded) as its own JPEG frame, and the note that
/// says where it sits.
pub fn crop(f: &Frame, img: &RgbImage, bx: (u32, u32, u32, u32)) -> Option<(Frame, String)> {
    let pad = 24;
    let (w, h) = img.dimensions();
    let (x0, y0) = (bx.0.saturating_sub(pad), bx.1.saturating_sub(pad));
    let (x1, y1) = ((bx.2 + pad).min(w), (bx.3 + pad).min(h));
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    let sub = image::imageops::crop_imm(img, x0, y0, x1 - x0, y1 - y0).to_image();
    let mut buf = Cursor::new(Vec::new());
    let enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, 75);
    image::DynamicImage::ImageRgb8(sub)
        .write_with_encoder(enc)
        .ok()?;
    let note = format!(
        "Screen update: only the region x={x0} y={y0} w={} h={} of the {w}x{h} screen changed; this image is that region.",
        x1 - x0,
        y1 - y0
    );
    let mut out = Frame::new(buf.into_inner(), x1 - x0, y1 - y0, f.t);
    out.seq = f.seq;
    out.meta = f.meta.clone();
    out.meta
        .insert("crop".into(), json!([x0, y0, x1 - x0, y1 - y0]));
    Some((out, note))
}
