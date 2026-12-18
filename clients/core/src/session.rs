//! One client session with the brain: send frames and element tables, run the
//! brain's commands through the mode gate, answer confirmations and queries.
//!
//! Defaults are the safe ones: dry-run mode (plan, post nothing), full-screen
//! capture unless the user picks Private mode, confirmations denied by a
//! client without UI, Esc twice stops everything.
//!
//! Commands run one at a time on the session thread. The user can cut them
//! short from any thread through [`Safety`]: touching the mouse or keyboard
//! pauses the agent (the running command stops, the rest of its batch is
//! dropped), Esc twice stops everything for good. Either way held keys and
//! buttons are released and the brain gets one `computer.input.nack` naming
//! the dropped commands; those get no result.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::{Value, json};

use crate::backend::{AxAction, Backends, Change, ElementHandle, OpenHow};
use crate::human::{self, Key, Style};
use crate::lines::{self, Line};
use crate::media::{self, MediaKind};
use crate::plan::{self, Mapping};
use crate::privacy::{self, CaptureScope, FrameGuard, TargetBinding};
use crate::protocol::*;
use crate::safety::{self, Cancel, Decision, GUIDE_REFUSAL, Safety, UserEvent};
use crate::transport::{Incoming, Transport};
use crate::ui::{GuideKind, GuideMark, NoUi, Ui, UiEvent};

#[derive(Debug, Clone)]
pub struct ClientConfig {
    /// `client` in session.create, e.g. "rustfall-windows/0.1".
    pub client_name: String,
    pub mode: Mode,
    pub scope: CaptureScope,
    pub drive_consent: bool,
    /// Ask before sending, deleting, paying or entering credentials. Off: the
    /// brain never asks (its deny rules still apply).
    pub confirmations: bool,
    /// Tell the brain the user wants to watch the work: it scripts "open a
    /// site" as the keys a person would press. Off by default; only a client
    /// with macOS key bindings sets it.
    pub show_work: bool,
    /// Fast mode: the brain lets plain clicks on named elements skip its
    /// model risk check.
    pub fast: bool,
    /// Foreman mode: the model plans once and the brain does the steps.
    pub foreman: bool,
    /// Stop a running command when the user touches the mouse or keyboard.
    /// None: by mode, on for drive and dry-run, off for background (the user
    /// keeps working while the agent acts inside another app) and guide
    /// (which never acts). Esc twice always stops everything.
    pub interrupt_on_input: Option<bool>,
    /// An unchanged frame is still sent this often.
    pub heartbeat: Duration,
    /// Act at a person's pace for a UI that shows it: wait for the cursor to
    /// arrive before each command. None: no waiting. Typing is a character
    /// at a time either way (`Pace::TYPING` when None).
    pub pace: Option<Pace>,
}

/// How a person would do it: reach the target before acting on it, and
/// type a letter at a time.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Pace {
    /// Wait after announcing where a command acts, while the UI's cursor
    /// travels there.
    pub travel: Duration,
    /// Between typed characters.
    pub per_char: Duration,
    /// Longer text types faster, to take at most this long.
    pub max_typing: Duration,
    /// How human typing and pointer moves look (see [`human`]).
    pub style: Style,
}

impl Pace {
    pub const HUMAN: Pace = Pace {
        travel: Duration::from_millis(450),
        per_char: Duration::from_millis(28),
        max_typing: Duration::from_millis(2500),
        style: Style::Natural,
    };
    /// No waiting for a cursor, but typed text still goes a character at a
    /// time: an app that is watched or not should see typing, not a paste.
    pub const TYPING: Pace = Pace { travel: Duration::ZERO, style: Style::Fast, ..Pace::HUMAN };
    /// Fast mode: straight moves, quick steady typing, and only a short
    /// lead for the UI's cursor so it is still seen arriving.
    pub const FAST: Pace = Pace { travel: Duration::from_millis(120), style: Style::Fast, ..Pace::HUMAN };

    /// The UI's pace in `style`.
    pub fn with_style(style: Style) -> Pace {
        Pace { style, ..Pace::HUMAN }
    }

    /// The wait while the UI's cursor travels `distance` points.
    fn travel_for(&self, distance: Option<f64>) -> Duration {
        match (self.style, distance) {
            _ if self.travel.is_zero() => Duration::ZERO,
            (Style::Fast, _) | (_, None) => self.travel,
            (style, Some(d)) => Duration::from_secs_f64(human::move_seconds(d, 30.0, style) + 0.05),
        }
    }
}

impl ClientConfig {
    pub fn new(client_name: &str) -> Self {
        ClientConfig {
            client_name: client_name.to_string(),
            mode: Mode::DryRun,
            scope: CaptureScope::FullScreen { display: 1 },
            drive_consent: false,
            confirmations: true,
            show_work: false,
            fast: false,
            foreman: false,
            interrupt_on_input: None,
            heartbeat: Duration::from_secs(1),
            pace: None,
        }
    }

    pub fn interrupts(&self) -> bool {
        self.interrupt_on_input.unwrap_or(!matches!(self.mode, Mode::Background | Mode::Guide))
    }
}

const KEEP_FRAMES: usize = 16;
const KEEP_TABLES: usize = 8;
/// The longest a confirmation waits for the user (Swift caps its countdown at 10 s).
const CONFIRM_MAX: Duration = Duration::from_secs(10);

/// One element-table row: what the brain saw, and the OS handle to act on.
type Row = (AxElement, Option<ElementHandle>);

pub struct Client<T: Transport> {
    pub cfg: ClientConfig,
    t: T,
    b: Backends,
    ui: Box<dyn Ui>,
    safety: Safety,
    started: Instant,
    ids: u64,
    pub session: Option<String>,
    seq: u32,
    audio_seq: u32,
    last_sent: Option<Instant>,
    frames: VecDeque<(u32, Mapping)>,
    /// The first frame sent with the current mapping.
    mapping_since: u32,
    /// Where the last command acted, for how far the cursor travels next.
    last_at: Option<(f64, f64)>,
    guard: FrameGuard,
    /// Tables sent, newest last: id, the app instance read, rows.
    tables: VecDeque<(String, TargetBinding, Vec<Row>)>,
    /// The last table sent: its elements, frame size and app.
    last_table: Option<(Vec<AxElement>, [u32; 2], Option<String>)>,
    table_serial: u32,
    /// Whole-screen session that sends the frontmost app's tables (set by `start`).
    front_tables: bool,
    /// Confirmations the UI will answer later, with their deadlines.
    confirms: Vec<(String, Instant)>,
    live: bool,
    /// Local-only notes (never sent to the brain or a model).
    pub log: Vec<String>,
    pub said: Vec<String>,
    pub labels: Vec<String>,
    pub results: Vec<CommandResult>,
}

impl<T: Transport> Client<T> {
    pub fn new(cfg: ClientConfig, t: T, mut b: Backends) -> Self {
        b.input.set_style(cfg.pace.map_or(Style::Fast, |p| p.style));
        let guard = FrameGuard::new(&cfg.scope);
        let safety = Safety::new(cfg.interrupts());
        Client {
            cfg,
            t,
            b,
            ui: Box::new(NoUi),
            safety,
            started: Instant::now(),
            ids: 0,
            session: None,
            seq: 0,
            audio_seq: 0,
            last_sent: None,
            frames: VecDeque::new(),
            mapping_since: 0,
            last_at: None,
            guard,
            tables: VecDeque::new(),
            last_table: None,
            table_serial: 0,
            front_tables: false,
            confirms: Vec::new(),
            live: false,
            log: Vec::new(),
            said: Vec::new(),
            labels: Vec::new(),
            results: Vec::new(),
        }
    }

    /// Use `ui` for confirmations, speech, points, ink and voice. Set it
    /// before [`Client::start`]: it decides the `live` capabilities.
    pub fn with_ui(mut self, ui: Box<dyn Ui>) -> Self {
        self.ui = ui;
        self
    }

    /// Share `safety` with an input monitor created before the client.
    pub fn with_safety(mut self, safety: Safety) -> Self {
        safety.set_interrupts(self.cfg.interrupts());
        self.safety = safety;
        self
    }

    /// The shared safety state: feed user input to it from any thread.
    pub fn safety(&self) -> Safety {
        self.safety.clone()
    }

    pub fn now(&self) -> f64 {
        self.started.elapsed().as_secs_f64()
    }

    pub fn stopped(&self) -> bool {
        self.safety.stopped()
    }

    fn send(&mut self, kind: &str, data: &impl Serialize) -> Result<(), String> {
        self.ids += 1;
        let text = encode(kind, self.session.as_deref(), self.now(), self.ids, data);
        self.t.send_text(text)
    }

    fn emit(&mut self, e: UiEvent) {
        self.ui.event(e);
    }

    fn note(&mut self, msg: String) {
        self.log.push(msg.clone());
        self.emit(UiEvent::Note(msg));
    }

    fn binding(&self) -> Option<TargetBinding> {
        self.cfg.scope.binding()
    }

    fn target_name(&self) -> Option<String> {
        match &self.cfg.scope {
            CaptureScope::Private { name, .. } => Some(name.clone()),
            CaptureScope::FullScreen { .. } => None,
        }
    }

    /// Send `session.create` and wait for `session.created`.
    pub fn start(&mut self, timeout: Duration) -> Result<SessionCreated, String> {
        let mut modes = vec![Mode::DryRun];
        if self.cfg.mode != Mode::DryRun {
            modes.push(self.cfg.mode);
        }
        let target_app = self.target_name();
        let mut capabilities = vec![CAPABILITIES[0].to_string()];
        if target_app.is_some() {
            capabilities.push(CAPABILITIES[1].to_string()); // element tables of the bound target
        } else if self.b.ax.reads_frontmost() {
            // Whole screen: tables of the frontmost app, for the brain's safety checks.
            capabilities.extend(CAPABILITIES[1..3].iter().map(|c| c.to_string()));
            self.front_tables = true;
        }
        if self.ui.plays_voice() {
            capabilities.extend(CAPABILITIES[3..].iter().map(|c| c.to_string()));
        }
        let input_backend = match self.cfg.mode {
            Mode::DryRun => "dry-run".into(),
            Mode::Guide => "none".into(),
            Mode::Background | Mode::Drive => self.b.input.name().into(),
        };
        let create = SessionCreate {
            client: self.cfg.client_name.clone(),
            displays: self.b.capture.displays(),
            modes,
            mode: self.cfg.mode,
            input_backend,
            capture: Some(if target_app.is_some() { "app" } else { "screen" }.into()),
            target_app,
            capabilities,
            drive_consent: (self.cfg.mode == Mode::Drive).then_some(self.cfg.drive_consent),
            confirmations: (!self.cfg.confirmations).then_some(false),
            show_work: self.cfg.show_work.then_some(true),
            fast: self.cfg.fast.then_some(true),
            foreman: self.cfg.foreman.then_some(true),
        };
        self.send(ev::SESSION_CREATE, &create)?;
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Some(BrainEvent::SessionCreated(c)) = self.pump(deadline - Instant::now())? {
                return Ok(c);
            }
        }
        Err("no session.created from the brain".into())
    }

    pub fn send_text(&mut self, text: &str) -> Result<(), String> {
        self.send(ev::INPUT_TEXT_APPEND, &json!({ "text": text }))
    }

    /// Resume or restart a task (`task.activate`): a paused task, or one that ran out of time.
    pub fn activate_task(&mut self, task_id: &str) -> Result<(), String> {
        self.send(ev::TASK_ACTIVATE, &json!({ "task_id": task_id }))
    }

    /// Ask for what rustfall remembers; the answer is a `memory.state`.
    pub fn memory_get(&mut self) -> Result<(), String> {
        self.send(ev::MEMORY_GET, &json!({}))
    }

    /// Replace the parts given; the answer is a `memory.state`.
    pub fn memory_set(&mut self, set: &MemorySet) -> Result<(), String> {
        self.send(ev::MEMORY_SET, set)
    }

    /// Forget some or all of it; the answer is a `memory.state`.
    pub fn memory_clear(&mut self, clear: &MemoryClear) -> Result<(), String> {
        self.send(ev::MEMORY_CLEAR, clear)
    }

    /// One chunk of microphone audio: PCM16 24 kHz mono, little endian.
    pub fn send_audio(&mut self, pcm: &[u8]) -> Result<(), String> {
        self.audio_seq = self.audio_seq.wrapping_add(1);
        self.t.send_binary(media::encode(MediaKind::AudioIn, self.now(), self.audio_seq, pcm))
    }

    /// Push to talk released.
    pub fn end_audio(&mut self) -> Result<(), String> {
        self.send(ev::INPUT_AUDIO_END, &json!({}))
    }

    /// Start the always-on live session (voice and screen).
    pub fn start_live(&mut self, provider: Option<String>) -> Result<(), String> {
        self.send(ev::LIVE_START, &LiveStart { provider })
    }

    pub fn stop_live(&mut self) -> Result<(), String> {
        self.emit(UiEvent::VoiceFlush);
        self.send(ev::LIVE_STOP, &json!({}))
    }

    /// Whether the brain says Live is on.
    pub fn live(&self) -> bool {
        self.live
    }

    /// Capture and send one frame if the scope allows it, then the target's
    /// element table (Private mode). Returns whether a frame was sent. An
    /// unchanged frame is skipped unless the heartbeat is due.
    pub fn capture_once(&mut self) -> Result<bool, String> {
        if self.stopped() || self.guard.tripped().is_some() {
            return Ok(false);
        }
        let display = self.cfg.scope.display();
        let bounds = self.b.capture.display_bounds(display).ok_or("unknown display")?;
        let windows = self.b.capture.windows();
        let plan = match privacy::plan_capture(&self.cfg.scope, bounds, &windows) {
            Ok(p) => p,
            Err(why) => {
                self.note(format!("no frame: {why:?}"));
                return Ok(false);
            }
        };
        let frame = self.b.capture.grab(display, &plan)?;
        if !self.guard.allow(frame.owner, self.b.probe.as_ref()) {
            let why = format!("capture stopped: {}", self.guard.tripped().unwrap_or("guard"));
            self.note(why);
            return Ok(false);
        }
        let changed_rect = match frame.change {
            Change::Unknown => None,
            Change::Changed(r) => Some(r.to_vec()),
            // A heartbeat: same picture, nothing to re-check.
            Change::Unchanged if self.last_sent.is_none_or(|t| t.elapsed() >= self.cfg.heartbeat) => Some(Vec::new()),
            Change::Unchanged => return Ok(false),
        };
        self.seq += 1;
        let seq = self.seq;
        let size = [frame.width, frame.height];
        self.t.send_binary(media::encode(MediaKind::ScreenFrame, self.now(), seq, &frame.jpeg))?;
        self.last_sent = Some(Instant::now());
        let private = plan.keep.is_some();
        let meta = FrameMeta {
            seq,
            width: frame.width,
            height: frame.height,
            display,
            scale: frame.width as f64 / plan.region[2],
            changed_rect,
            region: private.then_some(plan.region),
            windows: plan.windows,
        };
        self.send(ev::FRAME_META, &meta)?;
        let mapping = Mapping { region: plan.region, frame: size };
        if self.frames.back().is_none_or(|(_, m)| *m != mapping) {
            self.mapping_since = seq;
        }
        self.frames.push_back((seq, mapping));
        while self.frames.len() > KEEP_FRAMES {
            self.frames.pop_front();
        }
        if let Some(target) = self.binding() {
            self.send_table(target, None, seq, plan.region, size)?;
        } else if self.front_tables {
            self.send_front_table(seq, plan.region, size)?;
        }
        Ok(true)
    }

    /// The frontmost app's table for this frame (whole-screen sessions). An
    /// app that cannot be read costs the table, never the frame: the brain
    /// ignores a table older than the frame it plans on, and asks.
    fn send_front_table(&mut self, seq: u32, region: [f64; 4], size: [u32; 2]) -> Result<(), String> {
        let Some(front) = self.b.ax.frontmost() else { return Ok(()) };
        self.send_table(front.binding, Some((front.name, front.bundle)), seq, region, size)
    }

    fn send_table(
        &mut self,
        target: TargetBinding,
        app: Option<(String, Option<String>)>,
        seq: u32,
        region: [f64; 4],
        size: [u32; 2],
    ) -> Result<(), String> {
        let tree = match self.b.ax.tree(target, region, size) {
            Ok(tree) => tree,
            // The frontmost app may refuse a read (no permission, a sandboxed app): no table, the frame stands.
            Err(e) if app.is_some() => {
                self.note(format!("no element table: {e}"));
                return Ok(());
            }
            Err(e) => return Err(e),
        };
        let (rows, truncated) =
            if app.is_some() { privacy::front_rows(&tree, target, size) } else { privacy::element_rows(&tree, target, size) };
        let elements: Vec<AxElement> = rows.iter().map(|(e, _)| e.clone()).collect();
        let (app, bundle) = match app {
            Some((name, bundle)) => (Some(name), bundle),
            None => (None, None),
        };
        if self.last_table.as_ref() == Some(&(elements.clone(), size, app.clone()))
            && let Some((table, _, held)) = self.tables.back_mut()
        {
            // Same table: keep the fresher handles under the same id.
            *held = rows;
            let table = table.clone();
            return self.send(
                ev::AX_ELEMENTS,
                &AxElements {
                    table,
                    frame_seq: seq,
                    frame: size,
                    app,
                    bundle: None,
                    elements: None,
                    truncated: None,
                    unchanged: Some(true),
                },
            );
        }
        self.table_serial += 1;
        let table = format!("t{}", self.table_serial);
        self.tables.push_back((table.clone(), target, rows));
        while self.tables.len() > KEEP_TABLES {
            self.tables.pop_front();
        }
        self.last_table = Some((elements.clone(), size, app.clone()));
        self.send(
            ev::AX_ELEMENTS,
            &AxElements {
                table,
                frame_seq: seq,
                frame: size,
                app,
                bundle,
                elements: Some(elements),
                truncated: truncated.then_some(true),
                unchanged: None,
            },
        )
    }

    /// Act on what the user did since the last call (pause, stop, Esc) and on
    /// confirmations that ran out of time.
    pub fn service(&mut self) -> Result<(), String> {
        if self.safety.take_escape() {
            self.emit(UiEvent::VoiceFlush);
            self.emit(UiEvent::Escape);
        }
        if let Some(scope) = self.safety.take_pending() {
            self.halt(Some(scope), Vec::new())?;
        }
        let now = Instant::now();
        let expired: Vec<String> = self.confirms.iter().filter(|(_, d)| *d <= now).map(|(id, _)| id.clone()).collect();
        for id in expired {
            self.note(format!("confirmation {id} timed out: denied"));
            self.reply_confirm(&id, false)?;
        }
        Ok(())
    }

    /// Receive and handle at most one message.
    pub fn pump(&mut self, timeout: Duration) -> Result<Option<BrainEvent>, String> {
        self.service()?;
        let text = match self.t.recv(timeout)? {
            None => return Ok(None),
            Some(Incoming::Binary(b)) => {
                self.media(&b);
                return Ok(None);
            }
            Some(Incoming::Closed) => return Err("brain closed the session".into()),
            Some(Incoming::Text(t)) => t,
        };
        let event = BrainEvent::parse(&text)?;
        self.handle(&event)?;
        Ok(Some(event))
    }

    fn media(&mut self, frame: &[u8]) {
        match media::decode(frame) {
            Ok((MediaKind::VoiceOut, _, _, pcm)) if !self.stopped() => self.emit(UiEvent::Voice(pcm.to_vec())),
            Ok(_) => {}
            Err(e) => self.note(format!("bad media frame from the brain: {e}")),
        }
    }

    fn handle(&mut self, event: &BrainEvent) -> Result<(), String> {
        match event {
            BrainEvent::SessionCreated(c) => self.session = Some(c.session.clone()),
            BrainEvent::Label(l) => {
                self.labels.push(l.label.clone());
                if l.label == "Paused" || l.label == "Listening" {
                    self.halt(None, Vec::new())?;
                }
                self.emit(UiEvent::Label(l.clone()));
            }
            BrainEvent::Say(s) => {
                self.said.push(s.text.clone());
                self.emit(UiEvent::Say(s.text.clone()));
            }
            BrainEvent::Error(e) => {
                self.log.push(format!("brain error {}: {}", e.code, e.message));
                self.emit(UiEvent::Error(e.clone()));
            }
            BrainEvent::Commands(c) => {
                let cmds: Vec<WireCommand> =
                    c.cmds.iter().map(|w| WireCommand { frame_seq: w.frame_seq.or(c.frame_seq), ..w.clone() }).collect();
                self.run_batch(&cmds)?;
            }
            BrainEvent::ConfirmRequest(r) => self.confirm(r)?,
            BrainEvent::AxQuery(q) => self.answer_query(q)?,
            BrainEvent::TaskUpdated(t) => self.emit(UiEvent::Task(t.clone())),
            BrainEvent::TaskInput(i) => self.emit(UiEvent::TaskInput(i.clone())),
            BrainEvent::MemoryState(m) => self.emit(UiEvent::Memory(m.clone())),
            BrainEvent::Ink(i) => {
                let mapping = self.frames.back().map(|(_, m)| *m);
                self.emit(UiEvent::Ink { ink: i.clone(), mapping });
            }
            BrainEvent::LiveState(l) => {
                self.live = l.on;
                if !l.on {
                    self.emit(UiEvent::VoiceFlush);
                }
                self.emit(UiEvent::Live(l.clone()));
            }
            BrainEvent::LiveTranscript(t) => self.emit(UiEvent::Transcript(t.clone())),
            BrainEvent::LiveActivity(a) => {
                if a.interrupted == Some(true) {
                    self.emit(UiEvent::VoiceFlush);
                }
                self.emit(UiEvent::Activity(a.clone()));
            }
            BrainEvent::Other(_) => {}
        }
        Ok(())
    }

    fn answer_query(&mut self, q: &AxQuery) -> Result<(), String> {
        // Only the bound target's elements; without one, nothing (no other app is read).
        let (elements, windows, frame) = match (self.binding(), self.frames.back().map(|(_, m)| *m)) {
            (Some(target), Some(m)) => {
                let tree = self.b.ax.tree(target, m.region, m.frame)?;
                let windows = self
                    .b
                    .capture
                    .windows()
                    .iter()
                    .filter(|w| w.owner == target && w.on_screen)
                    .filter_map(|w| m.rect_to_frame(w.rect))
                    .collect();
                (privacy::element_table(&tree, target, m.frame).0, Some(windows), Some(m.frame))
            }
            _ => (Vec::new(), None, None),
        };
        let app = self.target_name();
        self.send(ev::AX_RESULT, &AxResult { query_id: q.query_id.clone(), app, elements, windows, frame })
    }

    // ------------------------------------------------------------ confirmations

    fn confirm(&mut self, r: &ConfirmRequest) -> Result<(), String> {
        if self.stopped() {
            return self.send(ev::CONFIRM_REPLY, &ConfirmReply { confirm_id: r.confirm_id.clone(), approved: false });
        }
        match self.ui.confirm(r) {
            Some(approved) => {
                self.note(format!("confirm {approved}: {}", r.summary));
                self.send(ev::CONFIRM_REPLY, &ConfirmReply { confirm_id: r.confirm_id.clone(), approved })
            }
            None => {
                let wait = Duration::try_from_secs_f64(r.countdown_s.max(0.0)).unwrap_or(CONFIRM_MAX).min(CONFIRM_MAX);
                self.confirms.push((r.confirm_id.clone(), Instant::now() + wait));
                Ok(())
            }
        }
    }

    /// The user's answer to a confirmation the UI showed. Late or unknown
    /// answers are ignored; nothing is approved once the session is stopped.
    pub fn reply_confirm(&mut self, confirm_id: &str, approved: bool) -> Result<(), String> {
        let Some(i) = self.confirms.iter().position(|(id, _)| id == confirm_id) else {
            return Ok(());
        };
        self.confirms.remove(i);
        let approved = approved && !self.stopped();
        self.send(ev::CONFIRM_REPLY, &ConfirmReply { confirm_id: confirm_id.into(), approved })
    }

    fn deny_pending(&mut self) -> Result<(), String> {
        for (id, _) in std::mem::take(&mut self.confirms) {
            self.send(ev::CONFIRM_REPLY, &ConfirmReply { confirm_id: id, approved: false })?;
        }
        Ok(())
    }

    // ------------------------------------------------------------ commands

    fn run_batch(&mut self, cmds: &[WireCommand]) -> Result<(), String> {
        self.service()?; // input from before this batch is not this batch's
        let cancel = self.safety.begin();
        self.safety.set_busy(true);
        // A batch that arrives after a stop gets refusals, not a NACK.
        let live = !self.stopped();
        let mut cut = None;
        for (i, c) in cmds.iter().enumerate() {
            if live && cancel.is_cancelled() {
                cut = Some(i);
                break;
            }
            let at = self.announce(c);
            let distance = at.zip(self.last_at).map(|(a, b)| (a.0 - b.0).hypot(a.1 - b.1));
            if at.is_some() {
                self.last_at = at;
            }
            let travel = self.cfg.pace.filter(|_| at.is_some()).map_or(Ok(()), |p| cancel.sleep(p.travel_for(distance)));
            let r = match travel {
                Ok(()) => self.execute(c, &cancel),
                Err(error) => {
                    CommandResult { cmd_id: c.cmd_id.clone(), ok: false, at: self.now(), error: Some(error), observed: None }
                }
            };
            if live && cancel.is_cancelled() || r.error.as_deref() == Some(safety::INTERRUPTED) {
                cut = Some(i);
                break;
            }
            self.results.push(r.clone());
            self.emit(UiEvent::Result(r.clone()));
            self.send(ev::COMMAND_RESULTS, &CommandResults { results: vec![r] })?;
        }
        if let Some(i) = cut {
            let ids = cmds[i..].iter().map(|c| c.cmd_id.clone()).collect();
            let scope =
                self.safety.take_pending().unwrap_or(if self.stopped() { NackScope::Escape } else { NackScope::UserInput });
            self.halt(Some(scope), ids)?;
        }
        self.update_busy();
        Ok(())
    }

    fn update_busy(&mut self) {
        let held = !self.b.input.held().is_empty();
        self.safety.set_busy(held);
    }

    /// Release held input and, with a scope, tell the brain which commands
    /// were dropped (Swift `halt`).
    fn halt(&mut self, scope: Option<NackScope>, cmd_ids: Vec<String>) -> Result<(), String> {
        let released = self.b.input.release_all();
        self.update_busy();
        if scope == Some(NackScope::Escape) {
            self.emit(UiEvent::VoiceFlush);
            self.emit(UiEvent::Escape);
            self.deny_pending()?;
        }
        let Some(scope) = scope else { return Ok(()) };
        self.emit(UiEvent::Interrupted { scope, released: released.clone() });
        if cmd_ids.is_empty() && scope != NackScope::Escape && released.is_empty() {
            return Ok(());
        }
        self.log.push(format!("nack {scope:?} cmds={cmd_ids:?} released={released:?}"));
        self.send(ev::INPUT_NACK, &InputNack { scope, cmd_ids, released })
    }

    /// Let go of every held key and button now (closing, an error).
    pub fn release_input(&mut self) -> Vec<String> {
        let released = self.b.input.release_all();
        self.update_busy();
        released
    }

    /// Tell the UI which command runs next and where on screen it acts
    /// (global points), so an overlay can show it: the point of a pointer
    /// line, the element of an element line, the focused field for keys.
    /// True when the UI was told a point.
    fn announce(&mut self, c: &WireCommand) -> Option<(f64, f64)> {
        let line = lines::parse(&c.line).ok();
        let at = line.as_ref().and_then(|l| self.where_acts(c, l));
        self.emit(UiEvent::Command { cmd_id: c.cmd_id.clone(), line: c.line.clone(), at });
        at
    }

    fn where_acts(&mut self, c: &WireCommand, line: &Line) -> Option<(f64, f64)> {
        if let Some((x, y)) = line.point() {
            return self.mapping_for(c)?.to_global(x, y).ok();
        }
        match line {
            Line::PressElement { .. } | Line::TypeElement { .. } | Line::FocusElement { .. } => {
                let r = c.element.as_ref()?;
                let (_, _, table) = self.tables.iter().find(|(t, _, _)| *t == r.table)?;
                let (el, _) = table.iter().find(|(e, _)| e.n == Some(r.n))?;
                let m = self.mapping_for(c).or_else(|| self.frames.back().map(|(_, m)| *m))?;
                let (x, y) = m.clamp(el.x + el.w / 2, el.y + el.h / 2);
                m.to_global(x, y).ok()
            }
            Line::Type { .. } | Line::Press { .. } | Line::Hold { .. } => {
                let [x, y, w, h] = self.b.ax.focused(self.binding())?;
                Some((x + w / 2.0, y + h / 2.0))
            }
            _ => None,
        }
    }

    fn execute(&mut self, c: &WireCommand, cancel: &Cancel) -> CommandResult {
        let outcome = self.run(c, cancel);
        let at = self.now();
        match outcome {
            Ok(observed) => CommandResult { cmd_id: c.cmd_id.clone(), ok: true, at, error: None, observed: Some(observed) },
            Err(error) => CommandResult { cmd_id: c.cmd_id.clone(), ok: false, at, error: Some(error), observed: None },
        }
    }

    fn mapping_for(&self, c: &WireCommand) -> Option<Mapping> {
        let seq = c.frame_seq.or(c.seq)?;
        if let Some((_, m)) = self.frames.iter().find(|(s, _)| *s == seq) {
            return Some(*m);
        }
        // A slow reply planned on a frame that has since been dropped: its
        // pixels still mean the same if every frame since used one mapping.
        let (oldest, _) = self.frames.front()?;
        (seq < *oldest && seq >= self.mapping_since && seq <= self.seq).then(|| self.frames.back().map(|(_, m)| *m)).flatten()
    }

    fn run(&mut self, c: &WireCommand, cancel: &Cancel) -> Result<Value, String> {
        if self.stopped() {
            return Err("bad_command: stopped by the user".into());
        }
        let line = lines::parse(&c.line).map_err(|e| format!("bad_command: {e}"))?;
        // Guide never acts: refused before anything is planned, read or opened.
        if self.cfg.mode == Mode::Guide && !line.guide_safe() {
            return Err(GUIDE_REFUSAL.into());
        }
        match &line {
            Line::NoInput { .. } => return Ok(json!({ "via": "noop" })),
            Line::Wait { ms } => {
                cancel.sleep(Duration::from_millis(*ms))?;
                return Ok(json!({ "via": "noop" }));
            }
            _ => {}
        }
        let target = self.binding();
        safety::check_mode(self.cfg.mode, c.mode, self.cfg.drive_consent)?;
        if line.is_show() {
            return self.run_show(c, &line);
        }
        if let Line::Open { name } = &line {
            return self.run_open(name);
        }
        if line.is_element() {
            return self.run_element(c, &line, cancel);
        }
        // A pointer line needs the exact frame it was planned on (its pixels
        // mean nothing on another). A key or typing line has no point: the
        // newest mapping does, however many frames went by while it waited.
        let mapping = match line.point() {
            Some(_) => self.mapping_for(c),
            None => self.mapping_for(c).or_else(|| self.frames.back().map(|(_, m)| *m)),
        }
        .ok_or("no_frame_mapping")?;
        if self.cfg.mode == Mode::DryRun {
            let events = plan::plan(&line, &mapping)?;
            let planned: Vec<String> = events.iter().map(ToString::to_string).collect();
            return Ok(json!({ "via": "dry-run", "planned": planned }));
        }
        if let Line::Type { text } = &line {
            let pace = self.cfg.pace.unwrap_or(Pace::TYPING);
            return self.type_paced(text, &mapping, target, cancel, pace);
        }
        let events = plan::plan_held(&line, &mapping, &self.b.input.held())?;
        let via = self.b.input.post(&events, self.cfg.mode, target, cancel)?;
        Ok(json!({ "via": via }))
    }

    /// Type a character at a time, as a person would (see [`typing`]). The
    /// stop check runs before every character, so Esc or the user's own
    /// input cuts a word short, and the UI is told every few characters so
    /// the cursor can tap along.
    fn type_paced(
        &mut self,
        text: &str,
        mapping: &Mapping,
        target: Option<TargetBinding>,
        cancel: &Cancel,
        pace: Pace,
    ) -> Result<Value, String> {
        let mut via = "";
        let mut typed = 0usize;
        for (gap, key) in human::type_plan(text, pace.style, true) {
            cancel.sleep(gap)?;
            let line = match &key {
                Key::Text(chunk) => Line::Type { text: chunk.clone() },
                Key::Backspace => Line::Press { keys: vec!["delete".into()] },
            };
            let events = plan::plan_held(&line, mapping, &self.b.input.held())?;
            via = self.b.input.post(&events, self.cfg.mode, target, cancel)?;
            typed += 1;
            if typed % 3 == 0 {
                self.emit(UiEvent::Typing);
            }
        }
        Ok(json!({ "via": via }))
    }

    /// Points and ink: the UI shows them; nothing is posted in any mode.
    fn run_show(&mut self, c: &WireCommand, line: &Line) -> Result<Value, String> {
        let mapping = self.mapping_for(c).or_else(|| self.frames.back().map(|(_, m)| *m)).ok_or("no_frame_mapping")?;
        let mark = match line {
            Line::PointElement { n, label } => {
                // Read again on the latest frame; listed elements may reach past its edges.
                let (el, _) = self.find_element(c, *n)?;
                let m = self.frames.back().map(|(_, m)| *m).ok_or("no_frame_mapping")?;
                let (ax, ay) = m.clamp(el.x, el.y);
                let (bx, by) = m.clamp(el.x + el.w - 1, el.y + el.h - 1);
                let (a, b) = (m.to_global(ax, ay)?, m.to_global(bx, by)?);
                let rect = [a.0, a.1, b.0 - a.0, b.1 - a.1];
                GuideMark {
                    kind: GuideKind::Point,
                    point: Some((rect[0] + rect[2] / 2.0, rect[1] + rect[3] / 2.0)),
                    rect: Some(rect),
                    label: Some(label.clone()).filter(|l| !l.is_empty()),
                }
            }
            _ => GuideMark::of(line, &mapping)?,
        };
        self.emit(UiEvent::Guide(mark));
        Ok(json!({ "via": "overlay" }))
    }

    fn run_open(&mut self, name: &str) -> Result<Value, String> {
        let how = match self.cfg.mode {
            Mode::DryRun => OpenHow::Resolve,
            Mode::Background => OpenHow::Background,
            Mode::Drive => OpenHow::Foreground,
            Mode::Guide => return Err(GUIDE_REFUSAL.into()),
        };
        let kind = self.b.open.open(name, self.binding(), how)?;
        let via = if how == OpenHow::Resolve { "dry-run" } else { "workspace" };
        Ok(json!({ "via": via, "open": kind.as_str() }))
    }

    /// Element `n` of the table the command names, read again now: it must
    /// still be there with the same role, name and frame. Returns the element
    /// as it is now and the handle listed with it.
    fn find_element(&mut self, c: &WireCommand, n: u32) -> Result<(AxElement, Option<ElementHandle>), String> {
        let target = self.element_target(c)?;
        let r = c.element.as_ref().ok_or("bad_command: element line without a table")?;
        if n != r.n {
            return Err("bad_command: element id differs from the table reference".into());
        }
        let (_, _, table) = self.tables.iter().find(|(t, _, _)| *t == r.table).ok_or("stale_target")?;
        let (el, handle) = table.iter().find(|(e, _)| e.n == Some(n)).cloned().ok_or("stale_target")?;
        let m = self.frames.back().map(|(_, m)| *m).ok_or("no_frame_mapping")?;
        let tree = self.b.ax.tree(target, m.region, m.frame)?;
        let (now, _) = privacy::element_table(&tree, target, m.frame);
        let same = |e: &AxElement| {
            e.role == el.role
                && (e.title.as_ref(), e.label.as_ref(), e.placeholder.as_ref(), e.id.as_ref())
                    == (el.title.as_ref(), el.label.as_ref(), el.placeholder.as_ref(), el.id.as_ref())
                && (e.x - el.x).abs() <= 1
                && (e.y - el.y).abs() <= 1
                && (e.w - el.w).abs() <= 1
                && (e.h - el.h).abs() <= 1
        };
        let current = now.into_iter().find(same).ok_or("stale_target")?;
        Ok((current, handle))
    }

    /// The app an element line acts on: the bound target, or in a
    /// whole-screen session the frontmost app its table was read from, which
    /// must still be in front.
    fn element_target(&mut self, c: &WireCommand) -> Result<TargetBinding, String> {
        if let Some(target) = self.binding() {
            return Ok(target);
        }
        if !self.front_tables {
            return Err("no_target_app".into());
        }
        let r = c.element.as_ref().ok_or("bad_command: element line without a table")?;
        let (_, owner, _) = self.tables.iter().find(|(t, _, _)| *t == r.table).ok_or("stale_target")?;
        let owner = *owner;
        match self.b.ax.frontmost() {
            Some(front) if front.binding == owner => Ok(owner),
            _ => Err("stale_target".into()),
        }
    }

    fn run_element(&mut self, c: &WireCommand, line: &Line, cancel: &Cancel) -> Result<Value, String> {
        let target = self.element_target(c)?;
        let (n, action) = match line {
            Line::PressElement { n } => (*n, AxAction::Press),
            Line::FocusElement { n } => (*n, AxAction::Focus),
            Line::TypeElement { n, text } => (*n, AxAction::Insert(text.clone())),
            _ => return Err("bad_command: not an element command".into()),
        };
        let (current, handle) = self.find_element(c, n)?;
        if current.enabled == Some(false) && action != AxAction::Focus {
            return Err("element_disabled".into());
        }
        let read_back = json!({ "role": current.role, "title": current.title, "label": current.label });
        if self.cfg.mode == Mode::DryRun {
            let verb = match action {
                AxAction::Press => "press",
                AxAction::Focus => "focus",
                AxAction::Insert(_) => "insert",
            };
            return Ok(json!({ "via": "dry-run", "planned": [format!("ax {verb} #{n}")], "element": read_back }));
        }
        let handle = handle.ok_or("stale_target")?;
        cancel.check()?;
        let via = match &action {
            AxAction::Insert(text) => self.insert_paced(target, &current, &handle, text, cancel)?,
            _ => self.b.ax.act(target, &current, &handle, &action, cancel)?,
        };
        Ok(json!({ "via": via, "element": read_back }))
    }

    /// `type #N "text"`: focus the field once, then put the text in a
    /// character at a time on the same schedule as typed keys, so an app
    /// that takes text by accessibility is not handed it in one go.
    fn insert_paced(
        &mut self,
        target: TargetBinding,
        element: &AxElement,
        handle: &ElementHandle,
        text: &str,
        cancel: &Cancel,
    ) -> Result<&'static str, String> {
        let pace = self.cfg.pace.unwrap_or(Pace::TYPING);
        let mut via = self.b.ax.act(target, element, handle, &AxAction::Focus, cancel)?;
        let mut typed = 0usize;
        // Text put in by accessibility cannot be backspaced: the rhythm, no slips.
        let plan = human::type_plan(text, pace.style, false)
            .into_iter()
            .filter_map(|(gap, key)| if let Key::Text(t) = key { Some((gap, t)) } else { None });
        for (gap, chunk) in plan {
            cancel.sleep(gap)?;
            let n = chunk.chars().count();
            via = self.b.ax.act(target, element, handle, &AxAction::Insert(chunk), cancel)?;
            if (typed + n) / 3 > typed / 3 {
                self.emit(UiEvent::Typing);
            }
            typed += n;
        }
        Ok(via)
    }

    // ------------------------------------------------------------ user input

    /// Feed one user input event on the session thread (an input monitor on
    /// another thread calls [`Safety::observe`] on [`Client::safety`]). Esc
    /// twice stops the session for good; other user input pauses the agent.
    pub fn on_user_event(&mut self, e: UserEvent) -> Result<Decision, String> {
        let d = self.safety.observe(e);
        self.service()?;
        Ok(d)
    }

    /// `client.state` with the pointer and held keys. `frontmost` is the
    /// frontmost app instance; only the target's name is ever sent.
    pub fn send_state(&mut self, held: Vec<String>, pointer: Point, frontmost: Option<TargetBinding>) -> Result<(), String> {
        let state = ClientState {
            held,
            frontmost_app: privacy::frontmost_for_wire(frontmost, &self.cfg.scope),
            pointer,
            drive_consent: (self.cfg.mode == Mode::Drive).then_some(self.cfg.drive_consent),
        };
        self.send(ev::CLIENT_STATE, &state)
    }
}

impl<T: Transport> Drop for Client<T> {
    /// Never leave a key or button down when the session goes away.
    fn drop(&mut self) {
        self.b.input.release_all();
    }
}
