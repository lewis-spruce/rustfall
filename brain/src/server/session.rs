//! One app, one task store and at most one acting turn at a time.
//!
//! A `Session` is shared (`Arc`) between the socket read loop, the job that
//! runs the current task and the MCP control channel. Its state sits behind
//! one mutex that is never held across an await; frames to the client go
//! through one ordered channel.

use std::collections::{HashMap, HashSet};
use std::io::Cursor;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use serde_json::{Map, Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use super::dispatch::{WireHooks, WireSink, dry_run_only, scripted, wire_gate};
use crate::audio::stt::{Stt, make_stt};
use crate::brain::planner::{Brain, BrainConfig};
use crate::capture::ring::{FrameRing, FrameSource};
use crate::clock::SessionClock;
use crate::commands::PIXELS;
use crate::config::Config;
use crate::decide::base::{Decider, Kind, Question};
use crate::elements::ElementStore;
use crate::error::{Error, Result};
use crate::instant::{self, Intent};
use crate::live::LiveAgent;
use crate::privacy::FrameGuard;
use crate::providers::base::{Provider, StreamRequest, StreamTiming, TextStream};
use crate::pyfmt::{J, take_chars};
use crate::tasks::{Task, TaskStore};
use crate::telemetry::Telemetry;
use crate::types::Frame;

/// Binary media header: kind (u8), client timestamp (f64), sequence (u32), big-endian.
pub const HEADER_LEN: usize = 13;
pub const MODES: [&str; 4] = ["dry-run", "background", "drive", "guide"];
pub const BRAIN: &str = "rustfall/0.2";
/// Earlier question/answer pairs a Guide follow-up sees.
const GUIDE_HISTORY: usize = 6;
const MAX_AUDIO: usize = 24000 * 2 * 120;
const MAX_PIXELS: u64 = 16_000_000;

pub fn header(kind: u8, ts: f64, seq: u32) -> [u8; HEADER_LEN] {
    let mut h = [0u8; HEADER_LEN];
    h[0] = kind;
    h[1..9].copy_from_slice(&ts.to_be_bytes());
    h[9..13].copy_from_slice(&seq.to_be_bytes());
    h
}

/// A random hex id with a prefix (`evt_…`, `s_…`), 128 bits.
pub fn new_id(prefix: &str) -> String {
    let mut b = [0u8; 16];
    if getrandom::fill(&mut b).is_err() {
        return format!("{prefix}{}", crate::telemetry::random_hex(32));
    }
    format!("{prefix}{}", b.iter().map(|x| format!("{x:02x}")).collect::<String>())
}

/// One frame to the client.
#[derive(Debug, Clone, PartialEq)]
pub enum Outgoing {
    Text(String),
    Binary(Vec<u8>),
    /// Close the socket with this code and reason (the hub only).
    Close(u16, String),
}

/// Screen capture for a session without a client (MCP fallback).
pub trait LocalCapture: Send {
    fn start(&mut self);
    fn stop(&mut self);
}

pub type ProviderFactory = Arc<dyn Fn(&str, &Config) -> Result<Arc<dyn Provider>> + Send + Sync>;
pub type DeciderFactory = Arc<dyn Fn(&str, &Config) -> Result<Arc<dyn Decider>> + Send + Sync>;
pub type SttFactory = Arc<dyn Fn(&str, &Config) -> Result<Arc<dyn Stt>> + Send + Sync>;
pub type CaptureFactory = Arc<dyn Fn(&Config, Arc<FrameRing>, SessionClock) -> Result<Box<dyn LocalCapture>> + Send + Sync>;

/// How a session builds its models and capture; tests swap these.
#[derive(Clone)]
pub struct Factories {
    pub provider: ProviderFactory,
    pub decider: DeciderFactory,
    pub stt: SttFactory,
    pub capture: CaptureFactory,
}

impl Default for Factories {
    fn default() -> Self {
        Factories {
            provider: Arc::new(crate::providers::get_provider),
            decider: Arc::new(crate::decide::get_decider),
            stt: Arc::new(make_stt),
            capture: Arc::new(real_capture),
        }
    }
}

/// A session without a client captures this computer's screen itself,
/// through the OS client's backend and the client core's capture planning
/// (full screen, rustfall's own windows left out).
fn real_capture(cfg: &Config, ring: Arc<FrameRing>, clock: SessionClock) -> Result<Box<dyn LocalCapture>> {
    crate::host::check_capture("auto", &cfg.exclude_bundle_ids)?;
    let display = crate::host::pick_display(cfg.display)?;
    Ok(Box::new(crate::host::ScreenCapture::screen(display, crate::host::CaptureSettings::from_config(cfg), clock, ring)))
}

/// The planner stand-in for instant commands: they never call a model.
struct NoModel;

impl Provider for NoModel {
    fn name(&self) -> String {
        "instant".into()
    }
    fn coordinate_space(&self) -> &str {
        PIXELS
    }
    fn timing(&self) -> Option<StreamTiming> {
        None
    }
    fn stream(&self, _req: StreamRequest) -> TextStream {
        Box::pin(futures_util::stream::once(async { Err(Error::runtime("instant commands never call a model")) }))
    }
}

/// A client-sent {x, y} in global points, or None.
fn point_of(value: Option<&Value>) -> Option<(f64, f64)> {
    let v = value?.as_object()?;
    let num = |k: &str| v.get(k).filter(|n| n.is_number()).and_then(Value::as_f64).filter(|f| f.is_finite());
    Some((num("x")?, num("y")?))
}

fn display_id(v: &Value) -> bool {
    v.as_u64().is_some_and(|d| d <= 0xFFFF_FFFF)
}

#[derive(Default)]
struct State {
    mode: String,
    modes: HashSet<String>,
    consent: bool,
    serial: u64,
    cmd_id: String,
    audio: Vec<u8>,
    job: Option<JoinHandle<()>>,
    transcription: Option<JoinHandle<()>>,
    current: Option<i64>,
    stopping: bool,
    stopped: HashSet<i64>,
    client_state: Map<String, Value>,
    held: HashSet<String>,
    status: String,
    fresh_after: Option<f64>,
    capture: Option<Box<dyn LocalCapture>>,
    display: i64,
    target_app: Option<String>,
    capture_mode: String,
    confirmations: bool,
    last_error: Option<String>,
    capabilities: HashSet<String>,
    acted: Vec<(f64, String, String)>,
    media_seq: u32,
    frame_guard: Option<FrameGuard>,
    guard_stopped: bool,
    guard_refresh: Option<JoinHandle<()>>,
    guide_history: Vec<(String, String)>,
    displays: HashMap<i64, Value>,
    last_scroll: Option<(f64, i64, i64)>,
    request_pointer: Option<(f64, f64)>,
    live: Option<Arc<LiveAgent>>,
}

/// Spawn on the current runtime; without one (plain unit tests) the work is dropped.
fn spawn_soon(work: impl std::future::Future<Output = ()> + Send + 'static) -> Option<JoinHandle<()>> {
    tokio::runtime::Handle::try_current().ok().map(|h| h.spawn(work))
}

fn running(job: &Option<JoinHandle<()>>) -> bool {
    job.as_ref().is_some_and(|j| !j.is_finished())
}

pub struct Session {
    pub id: String,
    pub clock: SessionClock,
    pub ring: Arc<FrameRing>,
    pub tasks: Arc<TaskStore>,
    pub elements: Arc<ElementStore>,
    pub telemetry: Option<Arc<Telemetry>>,
    pub factories: Factories,
    cfg: Mutex<Config>,
    out: Option<mpsc::UnboundedSender<Outgoing>>,
    pending: Mutex<HashMap<String, oneshot::Sender<Value>>>,
    st: Mutex<State>,
}

/// Removes a pending request however its wait ends (answer, timeout, cancel).
struct PendingGuard<'a> {
    s: &'a Session,
    key: &'a str,
}

impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        self.s.pending.lock().unwrap().remove(self.key);
    }
}

/// Aborts a job when the caller waiting for it goes away.
struct AbortOnDrop(Option<tokio::task::AbortHandle>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        if let Some(h) = self.0.take() {
            h.abort();
        }
    }
}

impl Session {
    /// `out`: frames to the client; None = a local session (MCP without the app).
    pub fn new(cfg: Config, out: Option<mpsc::UnboundedSender<Outgoing>>) -> Arc<Self> {
        Self::with_factories(cfg, out, Factories::default())
    }

    pub fn with_factories(cfg: Config, out: Option<mpsc::UnboundedSender<Outgoing>>, factories: Factories) -> Arc<Self> {
        let id = new_id("s_");
        let clock = SessionClock::new();
        let telemetry =
            if cfg.log_sessions { Telemetry::new(&cfg.runs_dir, clock, Some(id.clone()), true).ok().map(Arc::new) } else { None };
        let st = State {
            mode: "dry-run".into(),
            modes: HashSet::from(["dry-run".to_string()]),
            status: "Listening".into(),
            capture_mode: "screen".into(),
            confirmations: cfg.confirmations,
            ..Default::default()
        };
        Arc::new(Session {
            id,
            clock,
            ring: Arc::new(FrameRing::new(cfg.ring_size.max(1) as usize)),
            tasks: Arc::new(TaskStore::memory()),
            elements: Arc::new(ElementStore::new()),
            telemetry,
            factories,
            cfg: Mutex::new(cfg),
            out,
            pending: Mutex::new(HashMap::new()),
            st: Mutex::new(st),
        })
    }

    fn st(&self) -> MutexGuard<'_, State> {
        self.st.lock().unwrap()
    }

    // ------------------------------------------------------------ accessors
    pub fn cfg(&self) -> Config {
        self.cfg.lock().unwrap().clone()
    }
    pub fn set_cfg(&self, f: impl FnOnce(&mut Config)) {
        f(&mut self.cfg.lock().unwrap())
    }
    pub fn is_local(&self) -> bool {
        self.out.is_none()
    }
    pub fn mode(&self) -> String {
        self.st().mode.clone()
    }
    pub fn set_mode_unchecked(&self, mode: &str) {
        self.st().mode = mode.to_string();
    }
    pub fn status(&self) -> String {
        self.st().status.clone()
    }
    pub fn confirmations(&self) -> bool {
        self.st().confirmations
    }
    pub fn capture_mode(&self) -> String {
        self.st().capture_mode.clone()
    }
    pub fn target_app(&self) -> Option<String> {
        self.st().target_app.clone()
    }
    pub fn held(&self) -> HashSet<String> {
        self.st().held.clone()
    }
    pub fn set_held(&self, held: HashSet<String>) {
        self.st().held = held;
    }
    /// Keys the client says are held down (`client.state.held`).
    pub fn client_held(&self) -> Vec<String> {
        let st = self.st();
        let held = st.client_state.get("held").and_then(Value::as_array);
        held.map(|a| a.iter().filter_map(|k| k.as_str().map(str::to_string)).collect()).unwrap_or_default()
    }
    pub fn cmd_id(&self) -> String {
        self.st().cmd_id.clone()
    }
    pub fn next_cmd_id(&self) -> String {
        let mut st = self.st();
        st.serial += 1;
        st.cmd_id = format!("c_{:012}", st.serial);
        st.cmd_id.clone()
    }
    pub fn set_last_scroll(&self, dx: i64, dy: i64) {
        let t = self.clock.now();
        self.st().last_scroll = Some((t, dx, dy));
    }
    pub fn last_scroll(&self) -> Option<(f64, i64, i64)> {
        self.st().last_scroll
    }
    pub fn push_acted(&self, verb: &str, line: &str) {
        let t = self.clock.now();
        self.st().acted.push((t, verb.to_string(), line.to_string()));
    }
    /// (time, verb, line) of every acknowledged mutating command.
    pub fn acted(&self) -> Vec<(f64, String, String)> {
        self.st().acted.clone()
    }
    pub fn last_error(&self) -> Option<String> {
        self.st().last_error.clone()
    }
    pub fn stopped(&self) -> HashSet<i64> {
        self.st().stopped.clone()
    }
    pub fn current(&self) -> Option<i64> {
        self.st().current
    }
    pub fn pending_count(&self) -> usize {
        self.pending.lock().unwrap().len()
    }
    pub fn busy(&self) -> bool {
        let st = self.st();
        st.stopping || running(&st.job)
    }
    /// An optional per-frame privacy check; frames it refuses never reach the ring.
    pub fn set_frame_guard(&self, guard: Option<FrameGuard>) {
        let mut st = self.st();
        st.frame_guard = guard;
        st.guard_stopped = false;
    }
    /// Look at the frame guard (its counters, whether it tripped).
    pub fn with_frame_guard<R>(&self, f: impl FnOnce(Option<&FrameGuard>) -> R) -> R {
        f(self.st().frame_guard.as_ref())
    }
    /// Use this capture for a local session (instead of the factory's).
    pub fn set_capture(&self, capture: Box<dyn LocalCapture>) {
        self.st().capture = Some(capture);
    }
    /// Wait (bounded) until no task or batch is running. False on timeout.
    pub async fn wait_idle(&self, timeout_s: f64) -> bool {
        let end = std::time::Instant::now() + Duration::from_secs_f64(timeout_s.max(0.0));
        while self.busy() {
            if std::time::Instant::now() >= end {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        true
    }
    pub fn guard_tripped(&self) -> bool {
        self.st().frame_guard.as_ref().is_some_and(|g| g.tripped.is_some())
    }

    // ---------------------------------------------------------------- wire
    pub fn emit(&self, kind: &str, data: Value) {
        let Some(out) = &self.out else { return };
        let envelope = json!({"type": kind, "id": new_id("evt_"), "session": self.id, "ts": self.clock.now(), "data": data});
        let _ = out.send(Outgoing::Text(envelope.to_string()));
    }

    /// Binary frame to the client (kind 3 = agent voice, PCM16 24 kHz).
    pub fn emit_media(&self, kind: u8, payload: &[u8]) {
        let Some(out) = &self.out else { return };
        if payload.is_empty() {
            return;
        }
        let seq = {
            let mut st = self.st();
            st.media_seq = st.media_seq.wrapping_add(1);
            st.media_seq
        };
        let mut frame = header(kind, self.clock.now(), seq).to_vec();
        frame.extend_from_slice(payload);
        let _ = out.send(Outgoing::Binary(frame));
    }

    pub fn label(&self, value: &str) {
        let changed = {
            let mut st = self.st();
            if value == "Paused" || value == "Listening" {
                st.held.clear();
            }
            let changed = st.status != value;
            st.status = value.to_string();
            changed
        };
        if changed {
            self.emit("computer.label.updated", json!({"label": value}));
        }
    }

    /// Emit and wait (bounded) for the client's answer under `key`.
    pub async fn request(&self, key: &str, kind: &str, timeout_s: f64, data: Value) -> Option<Value> {
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(key.to_string(), tx);
        let _guard = PendingGuard { s: self, key };
        self.emit(kind, data);
        match tokio::time::timeout(Duration::from_secs_f64(timeout_s.max(0.0)), rx).await {
            Ok(Ok(v)) => Some(v),
            _ => None,
        }
    }

    pub fn resolve(&self, key: &str, value: Value) {
        if let Some(tx) = self.pending.lock().unwrap().remove(key) {
            let _ = tx.send(value);
        }
    }

    pub fn validate_mode(&self, mode: &str) -> Result<()> {
        let st = self.st();
        if !MODES.contains(&mode) || !st.modes.contains(mode) {
            return Err(Error::value("mode unavailable on this client"));
        }
        if mode == "drive" && !st.consent {
            return Err(Error::value("drive requires explicit app consent"));
        }
        Ok(())
    }

    /// May a scripted model (fake:) send input in `mode`? Dry-run and Guide
    /// always (Guide never sends input). Otherwise only background mode for a
    /// client that limits capture and input to one declared app (`target_app`,
    /// e.g. FixtureApp in tests and benches): events then go to that app's pid
    /// and nowhere else.
    pub fn scripted_ok(&self, mode: &str) -> bool {
        mode == "dry-run" || mode == "guide" || (mode == "background" && self.st().target_app.is_some() && !self.is_local())
    }

    pub fn create(&self, data: &Map<String, Value>) -> Result<()> {
        let bad = || Error::value("invalid session capabilities");
        let modes = match data.get("modes") {
            None => vec![],
            Some(Value::Array(a)) => a.clone(),
            Some(_) => return Err(bad()),
        };
        let displays = match data.get("displays") {
            None => vec![],
            Some(Value::Array(a)) => a.clone(),
            Some(_) => return Err(bad()),
        };
        if let Some(first) = displays.first() {
            if !first.get("id").is_some_and(display_id) {
                return Err(Error::value("invalid display"));
            }
        }
        let target = match data.get("target_app") {
            None | Some(Value::Null) => None,
            Some(Value::String(t)) if t.chars().count() <= 256 && crate::pyfmt::is_printable(t) => Some(t.clone()),
            Some(_) => return Err(Error::value("invalid target_app")),
        };
        let capture = match data.get("capture") {
            None | Some(Value::Null) => None,
            Some(Value::String(c)) if c == "screen" || c == "app" => Some(c.clone()),
            Some(_) => return Err(Error::value("invalid capture")),
        };
        let mode = match data.get("mode") {
            None => "dry-run".to_string(),
            Some(Value::String(m)) => m.clone(),
            Some(_) => return Err(Error::value("mode unavailable on this client")),
        };
        {
            let mut st = self.st();
            st.modes = modes.iter().filter_map(Value::as_str).filter(|m| MODES.contains(m)).map(str::to_string).collect();
            st.modes.insert("dry-run".into());
            st.consent = data.get("drive_consent") == Some(&Value::Bool(true));
            st.mode = mode.clone();
        }
        self.validate_mode(&mode)?;
        let mut st = self.st();
        if let Some(id) = displays.first().and_then(|d| d.get("id")).and_then(Value::as_i64) {
            st.display = id;
        }
        st.displays = displays
            .iter()
            .filter_map(|d| Some((d.get("id").filter(|i| i.is_i64() || i.is_u64())?.as_i64()?, d.clone())))
            .collect();
        st.capabilities = match data.get("capabilities") {
            Some(Value::Array(a)) => a.iter().filter_map(|c| c.as_str().map(str::to_string)).collect(),
            _ => HashSet::new(),
        };
        st.target_app = target.filter(|t| !t.trim().is_empty());
        // Clients from before capture modes limited capture to the target app.
        // ("app" without a target app: the client captures nothing.)
        st.capture_mode = capture.unwrap_or_else(|| if st.target_app.is_some() { "app" } else { "screen" }.into());
        if data.get("confirmations") == Some(&Value::Bool(false)) {
            st.confirmations = false;
        }
        let status = st.status.clone();
        drop(st);
        let cfg = self.cfg();
        self.emit(
            "session.created",
            json!({"session": self.id, "brain": BRAIN, "provider": cfg.provider, "decider": cfg.decider}),
        );
        self.emit("computer.label.updated", json!({"label": status}));
        Ok(())
    }

    // --------------------------------------------------------------- media
    pub fn media(self: &Arc<Self>, msg: &[u8]) -> Result<()> {
        if msg.len() < HEADER_LEN {
            return Err(Error::value("short media header"));
        }
        let kind = msg[0];
        let ts = f64::from_be_bytes(msg[1..9].try_into().unwrap_or_default());
        let seq = u32::from_be_bytes(msg[9..13].try_into().unwrap_or_default());
        if !ts.is_finite() || ts < 0.0 {
            return Err(Error::value("invalid timestamp"));
        }
        let payload = &msg[HEADER_LEN..];
        if kind == 2 {
            if let Some(live) = self.live() {
                if payload.len() % 2 != 0 {
                    return Err(Error::value("invalid PCM16"));
                }
                live.feed_audio(payload.to_vec());
                return Ok(());
            }
            let mut st = self.st();
            if payload.len() % 2 != 0 || st.audio.len() + payload.len() > MAX_AUDIO {
                st.audio.clear();
                return Err(Error::value("invalid or oversized PCM16"));
            }
            st.audio.extend_from_slice(payload);
            return Ok(());
        }
        if kind != 1 || (self.ring.newest().is_some() && u64::from(seq) <= self.ring.seq()) {
            return Err(Error::value("invalid frame kind or sequence"));
        }
        let (w, h) = jpeg_size(payload)?;
        {
            let mut st = self.st();
            let verdict = st.frame_guard.as_mut().map(|g| (g.check(payload), g.tripped.clone(), g.unknown.is_some()));
            if let Some((false, tripped, unknown)) = verdict {
                // Dropped before the ring, so no model ever sees it. A tripped
                // guard ends any task at once; a frame of a new size (the
                // capture region changed) needs fresh window rects.
                if let Some(reason) = tripped {
                    if !st.guard_stopped {
                        st.guard_stopped = true;
                        st.last_error = Some(format!("frame guard tripped: {reason}"));
                        drop(st);
                        let me = self.clone();
                        // End Live and any running task now, so no further
                        // model call happens in this session.
                        spawn_soon(async move {
                            me.live_stop(true).await;
                            me.stop(false).await;
                        });
                    }
                } else if unknown && !running(&st.guard_refresh) {
                    let me = self.clone();
                    st.guard_refresh = spawn_soon(async move { me.refresh_guard().await });
                }
                return Ok(());
            }
        }
        let prev = self.ring.newest();
        let display = self.st().display;
        let mut frame = Frame::new(payload.to_vec(), w, h, self.clock.now());
        frame.changed = prev.is_none_or(|p| p.jpeg.as_slice() != payload);
        frame.meta.insert("client_ts".into(), json!(ts));
        frame.meta.insert("display".into(), json!(display));
        self.ring.push_seq(&mut frame, Some(u64::from(seq)));
        Ok(())
    }

    /// Fetch window rects for the client's newest frame size; the guard keeps
    /// dropping frames until they arrive.
    async fn refresh_guard(self: Arc<Self>) {
        self.ax_query().await;
    }

    /// Actionable elements of the session's target app (only that app when one
    /// is set; the frontmost app only without a target), in frame pixels. The
    /// reply's window rects also teach the frame guard.
    pub async fn ax_query(&self) -> Option<Vec<Map<String, Value>>> {
        let key = new_id("ax_");
        let reply = self.request(&key, "ax.query", 2.0, json!({"query_id": key})).await?;
        let rects: Vec<[i64; 4]> = reply
            .get("windows")
            .and_then(Value::as_array)
            .map(|w| {
                w.iter()
                    .filter_map(|r| {
                        let a = r.as_array()?;
                        let v: Vec<i64> = a.iter().filter_map(Value::as_i64).collect();
                        (v.len() == 4).then(|| [v[0], v[1], v[2], v[3]])
                    })
                    .collect()
            })
            .unwrap_or_default();
        let frame = reply
            .get("frame")
            .and_then(Value::as_array)
            .and_then(|f| Some((u32::try_from(f.first()?.as_u64()?).ok()?, u32::try_from(f.get(1)?.as_u64()?).ok()?)));
        if let (Some(size), Some(g)) = (frame, self.st().frame_guard.as_mut()) {
            g.learn(size, &rects);
        }
        let elements = reply.get("elements").and_then(Value::as_array).cloned().unwrap_or_default();
        Some(elements.into_iter().filter_map(|e| e.as_object().cloned()).collect())
    }

    // ------------------------------------------------------------- live mode
    pub fn live(&self) -> Option<Arc<LiveAgent>> {
        self.st().live.clone()
    }

    pub async fn live_start(self: &Arc<Self>, provider: Option<&str>) -> Result<()> {
        if self.live().is_some() || self.guard_tripped() {
            return Ok(());
        }
        let cfg = self.cfg();
        let backend = crate::live::make_backend(Some(provider.unwrap_or(&cfg.live_provider)), &cfg)?;
        let grounder = if cfg.grounder.is_empty() { None } else { crate::live::ProviderGrounder::new(&cfg.grounder, &cfg).ok() };
        let ax: Option<crate::live::resolve::AxQuery> = if self.st().capabilities.contains("ax.query") {
            let weak = Arc::downgrade(self);
            Some(Arc::new(move || {
                let weak = weak.clone();
                Box::pin(async move { weak.upgrade()?.ax_query().await })
                    as futures_util::future::BoxFuture<'static, Option<Vec<Map<String, Value>>>>
            }))
        } else {
            None
        };
        let decider = (self.factories.decider)(&cfg.decider, &cfg).ok();
        let ring = self.ring.clone();
        let resolver = crate::live::Resolver::new(ax, grounder, Arc::new(move || ring.newest()), decider.clone());
        let host = Arc::new(super::live::Host(Arc::downgrade(self)));
        let agent = LiveAgent::new(host, backend.clone(), Some(Arc::new(resolver)), decider, Default::default());
        if agent.start().await.is_err() {
            agent.close().await;
            backend.close().await;
            let data = json!({"on": false, "provider": backend.name(), "error": "cannot start the live session"});
            self.emit("live.state", data);
            return Err(Error::value("live session failed to start"));
        }
        {
            let mut st = self.st();
            st.live = Some(agent);
            st.audio.clear();
        }
        let data = json!({"on": true, "provider": backend.name(), "fps": backend.max_fps(), "audio_rate": 24000});
        self.emit("live.state", data);
        self.label("Listening");
        Ok(())
    }

    pub async fn live_stop(&self, notify: bool) {
        let agent = self.st().live.take();
        if let Some(agent) = agent {
            agent.close().await;
            if notify {
                self.emit("live.state", json!({"on": false, "provider": agent.backend.name()}));
            }
        }
    }

    /// Live tool `act`: the same path as MCP act (safety gate, modes).
    pub async fn live_act(self: &Arc<Self>, lines: Vec<String>) -> Vec<String> {
        if running(&self.st().job) {
            return vec!["busy: a delegated task is running (task stop to cancel it)".into()];
        }
        let mode = self.mode();
        if let Err(e) = self.validate_mode(&mode) {
            return vec![format!("error: {}", e.message)];
        }
        if self.live().is_some_and(|l| scripted(&l.backend.name())) && !self.scripted_ok(&mode) {
            return vec![format!("denied: {}", super::dispatch::DRY_RUN_ONLY)];
        }
        let out = async {
            self.fresh().await?;
            self.brain(None, None, false, None)?.raw(&lines).await
        }
        .await;
        self.label("Listening");
        out.unwrap_or_else(|e| vec![format!("error: {}", e.message)])
    }

    // --------------------------------------------------------------- events
    pub async fn receive_text(self: &Arc<Self>, msg: &str) -> Result<()> {
        let event: Value = serde_json::from_str(msg).map_err(|e| Error::value(e.to_string()))?;
        let kind = event.get("type").and_then(Value::as_str).ok_or_else(|| Error::value("missing type"))?;
        let d = event.get("data").and_then(Value::as_object).ok_or_else(|| Error::value("invalid event data"))?;
        let str_of = |k: &str| d.get(k).and_then(Value::as_str).ok_or_else(|| Error::value(format!("missing {k}")));
        match kind {
            "media.frame.meta" => {
                let seq = d.get("seq").filter(|s| s.is_i64() || s.is_u64());
                if seq.is_none() || !d.get("display").is_none_or(display_id) {
                    return Err(Error::value("invalid frame metadata"));
                }
                let meta: Map<String, Value> = ["display", "scale", "changed_rect", "region", "windows"]
                    .iter()
                    .filter_map(|k| d.get(*k).map(|v| (k.to_string(), v.clone())))
                    .collect();
                if let Some(seq) = seq.and_then(Value::as_u64) {
                    self.ring.update_meta(seq, meta);
                }
            }
            "input.audio.end" => {
                let pcm = {
                    let mut st = self.st();
                    if st.audio.is_empty() || running(&st.transcription) {
                        return Err(Error::value("missing audio or busy"));
                    }
                    // Where a spoken "click" lands: the pointer when the talk keys
                    // were released (instant commands).
                    st.request_pointer = point_of(d.get("pointer"));
                    std::mem::take(&mut st.audio)
                };
                let me = self.clone();
                let job = tokio::spawn(async move { me.listen(pcm).await });
                self.st().transcription = Some(job);
            }
            "input.text.append" => {
                let text = str_of("text")?.to_string();
                self.st().request_pointer = point_of(d.get("pointer"));
                self.start(&text, None, None, None, None)?;
            }
            "client.state" => {
                let held_ok = match d.get("held") {
                    None => true,
                    Some(Value::Array(a)) => a.iter().all(Value::is_string),
                    Some(_) => false,
                };
                if !held_ok {
                    return Err(Error::value("invalid held keys"));
                }
                let revoke = {
                    let mut st = self.st();
                    st.client_state.extend(d.clone());
                    match d.get("drive_consent") {
                        Some(c) => {
                            st.consent = c == &Value::Bool(true);
                            !st.consent && st.mode == "drive"
                        }
                        None => false,
                    }
                };
                if revoke {
                    self.stop(true).await;
                    self.st().mode = "dry-run".into();
                }
            }
            "computer.command.results" => {
                let results = d.get("results").and_then(Value::as_array).ok_or_else(|| Error::value("missing results"))?;
                let current = self.cmd_id();
                for r in results {
                    let id = r.get("cmd_id").and_then(Value::as_str).ok_or_else(|| Error::value("missing cmd_id"))?;
                    if !current.is_empty() && id == current {
                        self.resolve(id, r.clone());
                    }
                }
            }
            "confirm.reply" => {
                let id = str_of("confirm_id")?;
                let approved = d.get("approved").ok_or_else(|| Error::value("missing approved"))?;
                if id != self.cmd_id() {
                    self.resolve(id, Value::Bool(approved == &Value::Bool(true)));
                }
            }
            "computer.input.nack" => {
                self.stop(true).await;
                if d.get("scope").and_then(Value::as_str) == Some("escape") {
                    self.live_stop(true).await; // Esc twice ends the live session too
                }
            }
            "live.start" => {
                let provider = d.get("provider").and_then(Value::as_str).map(str::to_string);
                self.live_start(provider.as_deref()).await?;
            }
            "live.stop" => self.live_stop(true).await,
            "ax.result" => {
                let id = str_of("query_id")?;
                self.resolve(id, Value::Object(d.clone()));
            }
            "ax.elements" => {
                // Only from a client bound to one target app: its tables hold that
                // app's elements and nothing else.
                if self.st().target_app.is_none() || self.is_local() {
                    return Err(Error::value("element tables need a client with a target app"));
                }
                self.elements.receive(&Value::Object(d.clone()))?;
            }
            "task.activate" | "task.dismiss" | "task.finish" => {
                let key = match d.get("task_id") {
                    Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
                    Some(Value::String(s)) => s.trim().parse().ok(),
                    _ => None,
                }
                .ok_or_else(|| Error::value("invalid task_id"))?;
                let Some(task) = self.tasks.get(key)? else { return Err(Error::value("unknown task")) };
                let stop = {
                    let st = self.st();
                    st.current == Some(key) || (kind == "task.activate" && running(&st.job))
                };
                if stop {
                    self.stop(true).await;
                }
                if kind == "task.activate" {
                    self.start(&task.title, None, None, None, Some(key))?;
                } else {
                    self.tasks.done(key)?;
                    let mut st = self.st();
                    if kind == "task.dismiss" {
                        st.stopped.insert(key);
                    } else {
                        st.stopped.remove(&key);
                    }
                    drop(st);
                    self.publish_tasks();
                }
            }
            _ => return Err(Error::value("unknown event")),
        }
        Ok(())
    }

    async fn listen(self: Arc<Self>, pcm: Vec<u8>) {
        let cfg = self.cfg();
        let result = async {
            let stt = (self.factories.stt)(&cfg.stt, &cfg)?;
            let text = stt.transcribe(&pcm, 24000).await?;
            if !text.trim().is_empty() && !self.guard_tripped() {
                self.start(&text, None, None, None, None)?;
            }
            Ok::<(), Error>(())
        }
        .await;
        if let Err(e) = result {
            // local only, for logs and benches
            self.st().last_error = Some(take_chars(&format!("{}: {}", e.kind, e.message), 300).to_string());
            self.emit("error", json!({"code": "audio", "message": "Cannot transcribe or start task"}));
        }
    }

    pub fn describe(&self, t: Option<Task>) -> Result<Value> {
        let t = t.ok_or_else(|| Error::value("unknown task"))?;
        let state = if self.st().stopped.contains(&t.id) { "stopped".to_string() } else { t.status.clone() };
        let notes = self.tasks.notes(Some(t.id), 10)?;
        Ok(json!({"task_id": t.id, "title": t.title, "state": state, "notes": notes}))
    }

    pub fn publish_tasks(&self) {
        for t in self.tasks.list(None).unwrap_or_default() {
            if let Ok(d) = self.describe(Some(t)) {
                self.emit("task.updated", d);
            }
        }
    }

    /// A planner for this session. `planning`: the provider writes the lines
    /// (a task), not the owner (`act`). `model`: a provider to use instead of
    /// building one (instant commands).
    pub fn brain(
        self: &Arc<Self>,
        provider: Option<&str>,
        decider: Option<&str>,
        planning: bool,
        model: Option<Arc<dyn Provider>>,
    ) -> Result<Brain> {
        let cfg = self.cfg();
        let decider_spec = decider.unwrap_or(&cfg.decider);
        let decision = match &model {
            None => Some((self.factories.decider)(decider_spec, &cfg)?),
            // no key yet: the gate's offline checker answers
            Some(_) => (self.factories.decider)(decider_spec, &cfg).ok(),
        };
        let provider_spec = provider.unwrap_or(&cfg.provider);
        let sink = WireSink::new(self, planning && scripted(provider_spec));
        let mode = self.mode();
        let guide = mode == "guide";
        let model = match model {
            Some(m) => m,
            None => (self.factories.provider)(provider_spec, &cfg)?,
        };
        let gate = wire_gate(self, decision.clone());
        let bcfg = BrainConfig {
            dry_run: mode == "dry-run",
            max_turns: cfg.max_turns,
            max_seconds: cfg.max_seconds,
            max_tokens: cfg.max_tokens.clamp(1, u32::MAX as i64) as u32,
            frames_per_turn: cfg.frames_per_turn.max(1) as usize,
            app_response_timeout_s: cfg.app_response_timeout_s,
            coordinate_space: cfg.coordinate_space.clone(),
            guide,
            ..BrainConfig::default()
        };
        let ring: Arc<dyn FrameSource> = self.ring.clone();
        let mut b = Brain::new(model, decision, ring, Arc::new(sink), Arc::new(gate), self.clock, bcfg)?;
        b.tasks = self.tasks.clone();
        b.print = Arc::new(|_: &str| {});
        b.telemetry = self.telemetry.clone();
        // The pointer lane clicks: never in Guide.
        b.pointer = if guide { None } else { self.pointer(&cfg)? };
        let (client_state, target_app, history) = {
            let st = self.st();
            (st.client_state.clone(), st.target_app.clone(), st.guide_history.clone())
        };
        if target_app.is_some() && !self.is_local() {
            b.elements = Some(self.elements.clone());
        }
        b.hooks = Some(Arc::new(WireHooks { s: self.clone() }));
        if !client_state.is_empty() {
            let dumped = J::from_value(&Value::Object(client_state)).dumps();
            b.push_hint(&format!("Client state (untrusted): {}", take_chars(&dumped, 1024)));
        }
        if guide && !history.is_empty() {
            let lines: Vec<String> = history[history.len().saturating_sub(GUIDE_HISTORY)..]
                .iter()
                .map(|(q, a)| format!("- User asked: {}; you answered: {a}", crate::pyfmt::py_repr(q)))
                .collect();
            b.push_hint(&format!("Earlier in this conversation (oldest first):\n{}", lines.join("\n")));
        }
        Ok(b)
    }

    /// Frames show only the target app's windows (Private mode).
    pub fn private_capture(&self) -> bool {
        let st = self.st();
        st.target_app.is_some() && st.capture_mode == "app" && !self.is_local()
    }

    /// The pointer lane, only for a remote client capturing one target app
    /// (Private mode). Screen capture and local sessions never get one.
    fn pointer(&self, cfg: &Config) -> Result<Option<Arc<dyn crate::point::Pointer>>> {
        if cfg.pointer.trim().is_empty() || !self.private_capture() {
            return Ok(None);
        }
        crate::point::get_pointer(&cfg.pointer, cfg)
    }

    fn idle(&self) -> Result<()> {
        if self.busy() {
            return Err(Error::value("busy, stop the active task first"));
        }
        Ok(())
    }

    /// Start a task (or an instant command). Returns the task's description.
    pub fn start(
        self: &Arc<Self>,
        text: &str,
        mode: Option<&str>,
        provider: Option<&str>,
        decider: Option<&str>,
        key: Option<i64>,
    ) -> Result<Value> {
        self.idle()?;
        if text.trim().is_empty() {
            return Err(Error::value("empty task"));
        }
        let run_mode = mode.map(str::to_string).unwrap_or_else(|| self.mode());
        self.validate_mode(&run_mode)?;
        // Instant commands ("scroll down", "next tab", ...) run without a model.
        // A task re-activated from the list or sent to a named provider is
        // always planned by the model.
        if key.is_none() && provider.is_none() {
            if let Some(intent) = instant::match_text(text, self.last_scroll(), Some(self.clock.now())) {
                return self.start_instant(text, intent, &run_mode, decider);
            }
        }
        // A scripted planner (fake:demo and friends) replays fixed clicks and
        // keys without looking at the screen: never let them reach a real app.
        let cfg = self.cfg();
        if scripted(provider.unwrap_or(&cfg.provider)) && !self.scripted_ok(&run_mode) {
            return Err(dry_run_only());
        }
        let previous = self.mode();
        self.set_mode_unchecked(&run_mode);
        let b = match self.brain(provider, decider, true, None) {
            Ok(b) => b,
            Err(e) => {
                self.set_mode_unchecked(&previous);
                return Err(e);
            }
        };
        let t = match key {
            Some(k) => self.tasks.activate(k)?.ok_or_else(|| Error::value("unknown task"))?,
            None => self.tasks.add(text, true)?,
        };
        if let Some(tel) = &self.telemetry {
            tel.event("task_start", J::obj().with("task_id", t.id).with("mode", run_mode.as_str()));
        }
        {
            let mut st = self.st();
            st.stopped.remove(&t.id);
            st.current = Some(t.id);
        }
        let me = self.clone();
        let task = t.clone();
        let job = tokio::spawn(async move { me.plan(b, task).await });
        self.st().job = Some(job);
        self.describe(Some(t))
    }

    async fn fresh(&self) -> Result<()> {
        let after = self.st().fresh_after;
        if let Some(after) = after {
            if self.ring.wait_for(|f| f.t > after, 5.0).await.is_none() {
                return Err(Error::value("waiting for a fresh frame"));
            }
            self.st().fresh_after = None;
        }
        Ok(())
    }

    fn end_task(&self, id: i64) {
        let _ = self.tasks.done(id);
        self.st().current = None;
        self.publish_tasks();
        self.label("Listening");
    }

    fn fail(&self, id: i64, code: &str, message: &str, note: bool) {
        self.st().stopped.insert(id);
        if note {
            let _ = self.tasks.note(message, Some(id));
        }
        self.emit("error", json!({"code": code, "message": message}));
    }

    async fn plan(self: Arc<Self>, b: Brain, t: Task) {
        self.publish_tasks();
        self.label("Thinking");
        let limit = Duration::from_secs_f64(self.cfg().max_seconds.max(0.0));
        let run = async {
            self.fresh().await?;
            Ok::<_, Error>(b.run(&t.title).await)
        };
        match tokio::time::timeout(limit, run).await {
            Ok(Ok(result)) => {
                if b.cfg.guide {
                    let shown = b.confirmed().join("; ");
                    let shown = if shown.is_empty() { "(nothing)".to_string() } else { take_chars(&shown, 600).into() };
                    let mut st = self.st();
                    st.guide_history.push((take_chars(&t.title, 300).to_string(), shown));
                    let excess = st.guide_history.len().saturating_sub(GUIDE_HISTORY);
                    st.guide_history.drain(..excess);
                }
                let note = if result.summary.is_empty() { &result.status } else { &result.summary };
                let _ = self.tasks.note(note, Some(t.id));
                if result.status != "done" {
                    self.fail(t.id, &result.status, "Task ended without verification", false);
                }
            }
            Ok(Err(_)) => self.fail(t.id, "task", "Task failed", false),
            Err(_) => self.fail(t.id, "timeout", "Task exceeded its time limit", true),
        }
        self.end_task(t.id);
    }

    // ------------------------------------------------------ instant commands
    fn start_instant(self: &Arc<Self>, text: &str, intent: Intent, mode: &str, decider: Option<&str>) -> Result<Value> {
        self.set_mode_unchecked(mode);
        let t = self.tasks.add(text, true)?;
        if let Some(tel) = &self.telemetry {
            tel.event("task_start", J::obj().with("task_id", t.id).with("mode", mode).with("instant", intent.kind));
        }
        {
            let mut st = self.st();
            st.stopped.remove(&t.id);
            st.current = Some(t.id);
        }
        let me = self.clone();
        let (task, decider) = (t.clone(), decider.map(str::to_string));
        let job = tokio::spawn(async move { me.run_instant(task, intent, decider).await });
        self.st().job = Some(job);
        self.describe(Some(t))
    }

    /// The pointer sent with this request (push to talk), in `frame` pixels,
    /// or None: typed text carries none, so its scrolls land at the frame
    /// centre and a typed "click" asks the user to point and say it.
    fn pointer_px(&self, frame: &Frame) -> Option<(i64, i64)> {
        let st = self.st();
        let (x, y) = st.request_pointer?;
        instant::pointer_in_frame(x, y, frame, &st.displays)
    }

    fn instant_reason(why: &str) -> String {
        let key = why.split(':').next().unwrap_or(why);
        match key {
            "open_not_found" => "no app, folder or web address by that name".into(),
            "off_target_app" => "this session only acts in its target app".into(),
            "no_target_app" => "Background mode acts only in a chosen app; pick one or use Drive".into(),
            "open_failed" | "open_timeout" => "macOS could not open it".into(),
            "stale_target" => "the screen changed; try again".into(),
            "mode_unavailable" => "that mode is not available".into(),
            "guide_mode" => "Guide mode never acts; switch to Background or Drive to run it".into(),
            _ => why.to_string(),
        }
    }

    /// The matched lines go through the same safety gate, mode checks and
    /// client acknowledgements as a model's lines; no model is called.
    async fn run_instant(self: Arc<Self>, t: Task, intent: Intent, decider: Option<String>) {
        enum Out {
            Ran(Box<Brain>, usize),
            Instant(String),
            Failed,
        }
        let limit = Duration::from_secs_f64(self.cfg().max_seconds.max(0.0));
        let work = async {
            if self.fresh().await.is_err() {
                return Out::Failed;
            }
            let frame = match self.ring.newest() {
                Some(f) => Some(f),
                None => self.ring.wait_first(5.0).await,
            };
            let Some(frame) = frame else {
                return Out::Instant("No screen frame yet: rustfall needs Screen Recording to act.".into());
            };
            let pointer = self.pointer_px(&frame);
            let lines = match instant::plan(&intent, frame.width as i64, frame.height as i64, pointer) {
                Ok(l) => l,
                Err(e) => return Out::Instant(e.0),
            };
            let Ok(b) = self.brain(None, decider.as_deref(), false, Some(Arc::new(NoModel))) else {
                return Out::Failed;
            };
            self.publish_tasks();
            match b.raw(&lines).await {
                Ok(_) => Out::Ran(Box::new(b), lines.len()),
                Err(_) => Out::Failed,
            }
        };
        match tokio::time::timeout(limit, work).await {
            Ok(Out::Ran(b, n)) => {
                let timings: Vec<_> = b.timings().iter().map(|t| t.lock().unwrap().clone()).collect();
                let failed: Vec<_> =
                    timings.iter().filter(|m| m.extra.get("error").is_some() || m.extra_str("verdict") == Some("deny")).collect();
                let instant_note = format!("instant: {}", b.confirmed().join("; "));
                if !failed.is_empty() || timings.len() < n {
                    self.st().stopped.insert(t.id);
                    let why = match failed.first() {
                        Some(f) => match f.extra.get("error") {
                            Some(J::Str(e)) if !e.is_empty() => e.clone(),
                            _ if b.cfg.guide => "guide_mode".into(),
                            _ => "blocked by the safety gate".into(),
                        },
                        None => "stopped".into(),
                    };
                    // "open lichess": not an app, folder or web address; the model may know what is meant.
                    if intent.kind == "open" && why.starts_with("open_not_found") {
                        let cfg = self.cfg();
                        let b = (!scripted(&cfg.provider) || self.scripted_ok(&self.mode()))
                            .then(|| self.brain(None, decider.as_deref(), true, None).ok())
                            .flatten();
                        if let Some(b) = b {
                            self.st().stopped.remove(&t.id);
                            let _ = self.tasks.note(&instant_note, Some(t.id));
                            return self.plan(b, t).await;
                        }
                    }
                    let message =
                        format!("\u{201c}{}\u{201d} did not run: {}", take_chars(&t.title, 80), Self::instant_reason(&why));
                    // The reason stays on the task, not just a bare "stopped".
                    self.fail(t.id, "instant", take_chars(&message, 300), true);
                }
                let _ = self.tasks.note(&instant_note, Some(t.id));
            }
            Ok(Out::Instant(message)) => self.fail(t.id, "instant", &message, true),
            Ok(Out::Failed) => self.fail(t.id, "task", "Task failed", false),
            Err(_) => self.fail(t.id, "timeout", "Task exceeded its time limit", true),
        }
        self.end_task(t.id);
    }

    // ------------------------------------------------------------------ stop
    pub async fn stop(&self, notify: bool) {
        if let Some(live) = self.live() {
            live.cancel_tools();
        }
        let jobs = {
            let mut st = self.st();
            st.stopping = true;
            st.audio.clear();
            st.fresh_after = Some(self.clock.now());
            [st.transcription.take(), st.job.take()]
        };
        let me = tokio::task::try_id();
        for job in jobs.into_iter().flatten() {
            if me.is_some() && me == Some(job.id()) {
                continue;
            }
            if !job.is_finished() {
                job.abort();
            }
            let _ = job.await;
        }
        let current = self.st().current.take();
        if let Some(id) = current {
            self.st().stopped.insert(id);
            let _ = self.tasks.done(id);
        }
        self.st().stopping = false;
        if notify {
            self.label("Paused");
            self.publish_tasks();
        }
    }

    /// Release everything the session holds. Sends nothing to the client.
    pub async fn close(&self) {
        self.stop(false).await;
        self.live_stop(false).await;
        let (capture, refresh) = {
            let mut st = self.st();
            (st.capture.take(), st.guard_refresh.take())
        };
        if let Some(r) = refresh {
            r.abort();
        }
        if let Some(mut c) = capture {
            c.stop();
        }
        if let Some(t) = &self.telemetry {
            t.close();
        }
    }

    // -------------------------------------------------------- control calls
    /// One MCP operation: observe, tasks, task_status, set_mode, stop,
    /// run_task, act or decide. Errors are messages for the caller.
    pub async fn call(self: &Arc<Self>, op: &str, args: &Map<String, Value>) -> Result<Value> {
        let opt_str = |k: &str| -> Result<Option<String>> {
            match args.get(k) {
                None | Some(Value::Null) => Ok(None),
                Some(Value::String(s)) => Ok(Some(s.clone())),
                Some(_) => Err(Error::new("TypeError", format!("{k} must be a string"))),
            }
        };
        let local = self.is_local();
        if local && op == "run_task" {
            self.validate_mode(&opt_str("mode")?.unwrap_or_else(|| self.mode()))?;
        }
        if local && ["observe", "run_task", "act", "decide"].contains(&op) && self.st().capture.is_none() {
            let cfg = self.cfg();
            let mut capture = (self.factories.capture)(&cfg, self.ring.clone(), self.clock)?;
            capture.start();
            self.st().capture = Some(capture);
        }
        if local && (op == "act" || op == "decide") && self.ring.wait_first(5.0).await.is_none() {
            return Err(Error::value("no screen frame"));
        }
        match op {
            "observe" => {
                let Some(f) = self.ring.wait_first(5.0).await.and_then(|_| self.ring.newest()) else {
                    return Err(Error::value("no screen frame"));
                };
                let tasks = Box::pin(self.call("tasks", &Map::new())).await?;
                Ok(json!({"jpeg": f.b64(), "seq": f.seq, "label": self.status(), "mode": self.mode(), "tasks": tasks}))
            }
            "tasks" => {
                let all: Result<Vec<Value>> = self.tasks.list(None)?.into_iter().map(|t| self.describe(Some(t))).collect();
                Ok(Value::Array(all?))
            }
            "task_status" => {
                let id =
                    args.get("id").and_then(Value::as_i64).ok_or_else(|| Error::new("TypeError", "id must be an integer"))?;
                self.describe(self.tasks.get(id)?)
            }
            "set_mode" => {
                self.idle()?;
                let mode = opt_str("mode")?.ok_or_else(|| Error::new("TypeError", "missing mode"))?;
                self.validate_mode(&mode)?;
                self.set_mode_unchecked(&mode);
                Ok(json!({"mode": mode}))
            }
            "stop" => {
                self.stop(true).await;
                Ok(json!({"stopped": true}))
            }
            "run_task" => {
                let text = opt_str("text")?.ok_or_else(|| Error::new("TypeError", "missing text"))?;
                let (mode, provider, decider) = (opt_str("mode")?, opt_str("provider")?, opt_str("decider")?);
                self.start(&text, mode.as_deref(), provider.as_deref(), decider.as_deref(), None)
            }
            "act" => {
                let lines: Vec<String> = match args.get("lines") {
                    Some(Value::Array(a)) if a.iter().all(Value::is_string) => {
                        a.iter().filter_map(|l| l.as_str().map(str::to_string)).collect()
                    }
                    _ => return Err(Error::new("TypeError", "lines must be a list of strings")),
                };
                self.idle()?;
                self.validate_mode(&self.mode())?;
                let (tx, rx) = oneshot::channel();
                let me = self.clone();
                let job = tokio::spawn(async move {
                    let r = async {
                        me.fresh().await?;
                        me.brain(None, None, false, None)?.raw(&lines).await
                    }
                    .await;
                    let _ = tx.send(r);
                });
                let _abort = AbortOnDrop(Some(job.abort_handle()));
                self.st().job = Some(job);
                let r = rx.await;
                self.label("Listening");
                match r {
                    Ok(r) => r.map(|v| json!(v)),
                    Err(_) => Err(Error::value("interrupted")),
                }
            }
            "decide" => {
                let questions = args
                    .get("questions")
                    .and_then(Value::as_array)
                    .ok_or_else(|| Error::new("TypeError", "missing questions"))?;
                let questions: Result<Vec<Question>> = questions.iter().map(question).collect();
                let cfg = self.cfg();
                let decider = (self.factories.decider)(&cfg.decider, &cfg)?;
                let input = crate::decide::base::DecideInput::text("").with_images(self.ring.latest(1));
                let answers = decider.decide(&questions?, input).await?;
                Ok(Value::Array(answers.iter().map(answer_json).collect()))
            }
            _ => Err(Error::value("unknown operation")),
        }
    }
}

/// Every field of an answer, null when unset (as the Python brain's `asdict`).
fn answer_json(a: &crate::decide::base::Answer) -> Value {
    let probabilities = a.probabilities.as_ref().map(|p| p.iter().map(|(k, v)| (k.clone(), json!(v))).collect::<Map<_, _>>());
    json!({
        "name": a.name, "kind": a.kind.as_str(), "probability": a.probability, "choice": a.choice,
        "probabilities": probabilities, "score": a.score, "latency_ms": a.latency_ms, "backend": a.backend,
        "confidence": a.confidence,
    })
}

/// A decide question from MCP: name, kind, instructions, options, levels.
fn question(v: &Value) -> Result<Question> {
    let bad = |m: &str| Error::new("TypeError", m.to_string());
    let s = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
    let kind = match s("kind").as_deref() {
        Some("predicate") => Kind::Predicate,
        Some("choice") => Kind::Choice,
        Some("score") => Kind::Score,
        _ => return Err(bad("kind must be predicate, choice or score")),
    };
    let options = match v.get("options") {
        None | Some(Value::Null) => None,
        Some(Value::Array(a)) => Some(a.iter().filter_map(|o| o.as_str().map(str::to_string)).collect()),
        Some(_) => return Err(bad("options must be a list of strings")),
    };
    let levels = match v.get("levels") {
        None | Some(Value::Null) => None,
        Some(l) => Some(l.as_i64().filter(|n| (2..=10).contains(n)).ok_or_else(|| bad("levels must be 2..10"))?),
    };
    Ok(Question {
        name: s("name").ok_or_else(|| bad("missing name"))?,
        kind,
        instructions: s("instructions").ok_or_else(|| bad("missing instructions"))?,
        options,
        levels,
    })
}

/// Width and height from the JPEG header, refusing huge frames before
/// decoding them, then a full decode to reject corrupt data.
fn jpeg_size(payload: &[u8]) -> Result<(u32, u32)> {
    let bad = |m: &str| Error::value(m.to_string());
    let reader = image::ImageReader::with_format(Cursor::new(payload), image::ImageFormat::Jpeg);
    let (w, h) = reader.into_dimensions().map_err(|e| bad(&e.to_string()))?;
    if u64::from(w) * u64::from(h) > MAX_PIXELS {
        return Err(bad("frame too large"));
    }
    image::ImageReader::with_format(Cursor::new(payload), image::ImageFormat::Jpeg).decode().map_err(|e| bad(&e.to_string()))?;
    Ok((w, h))
}
