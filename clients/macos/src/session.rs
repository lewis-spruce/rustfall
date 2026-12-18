//! A live session on its own thread: the library surface the menu-bar app
//! drives. Replaces `ClientSession` / `BrainConnection` (Swift) by running
//! the shared core [`Client`] with the core's loop ([`runner::drive`]) and
//! adding what macOS needs around it: the input tap, the voice, a channel UI.
//!
//! The app calls [`start`] and keeps the [`SessionHandle`]: commands go in
//! ([`SessionHandle::send_text`], [`SessionHandle::confirm`], ...), events
//! come out ([`SessionEvent`]) for the UI. Backends are built on the session
//! thread, because the core's backends are not `Send`. A mode switch is a
//! new session: stop this one and start another with the new options.
//!
//! Safety does not wait for the session thread. When Input Monitoring is
//! granted and `listen` is on, a listen-only tap feeds the core's shared
//! [`Safety`] from its own thread, through [`Takeover`]: Esc twice stops the
//! session (NACK scope `escape`), the user's own input pauses the agent
//! (`user-input`), both mid-command, and held input is released.
//! [`SessionHandle::stop`] and [`SessionHandle::user_event`] reach it the
//! same way. Without the tap the session runs and says so once; drive mode
//! refuses to start without it.

use std::sync::mpsc::{Receiver, Sender, TryRecvError, channel};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use rustfall_client_core::backend::Backends;
use rustfall_client_core::privacy::CaptureScope;
use rustfall_client_core::protocol::{CommandResult, ConfirmRequest, DEFAULT_BRAIN_URL, MemoryClear, MemorySet, Mode, NackScope};
use rustfall_client_core::runner::{self, Drive};
use rustfall_client_core::safety::{Safety, UserEvent};
use rustfall_client_core::session::{Client, ClientConfig};
use rustfall_client_core::transport::Transport;
use rustfall_client_core::ui::{Ui, UiEvent};

use crate::takeover::{ObservedInput, PointerTolerance, Takeover};

/// What a session is started with.
#[derive(Debug, Clone)]
pub struct SessionOptions {
    pub brain_url: String,
    pub mode: Mode,
    /// Set it from a real display ([`crate::full_screen`], [`crate::Target::scope`]);
    /// the default display 1 is the fake backends' display.
    pub scope: CaptureScope,
    pub drive_consent: bool,
    /// Ask before sending, deleting, paying or entering credentials.
    pub confirmations: bool,
    /// The app shows confirmations ([`SessionEvent::Confirm`]) and answers
    /// through [`SessionHandle::confirm`]. Off (headless): every one is denied.
    pub ui_confirms: bool,
    pub tolerance: PointerTolerance,
    /// None: the mode's default (drive and dry-run interrupt on user input).
    pub interrupt_on_input: Option<bool>,
    /// Time between frames.
    pub frame_interval: Duration,
    /// Start the listen-only tap (only if Input Monitoring is granted).
    pub listen: bool,
    /// Play the live agent's voice.
    pub speak_live: bool,
    /// One request sent right after the session starts.
    pub text: Option<String>,
    /// Act at a person's pace for an overlay that shows it (None: at once).
    pub pace: Option<rustfall_client_core::Pace>,
    /// Tell the brain the user wants to watch: sites open as a new tab and typing.
    pub show_work: bool,
    /// Fast mode: plain clicks on named elements skip the brain's risk check.
    pub fast: bool,
    /// Foreman mode: the model plans once and the brain does the steps.
    pub foreman: bool,
}

impl Default for SessionOptions {
    fn default() -> Self {
        SessionOptions {
            brain_url: DEFAULT_BRAIN_URL.into(),
            mode: Mode::DryRun,
            scope: CaptureScope::FullScreen { display: 1 },
            drive_consent: false,
            confirmations: true,
            ui_confirms: false,
            tolerance: PointerTolerance::Standard,
            interrupt_on_input: None,
            frame_interval: Duration::from_millis(250),
            listen: true,
            speak_live: false,
            text: None,
            pace: None,
            show_work: false,
            fast: false,
            foreman: false,
        }
    }
}

/// From the UI to the session thread.
#[derive(Debug, Clone)]
pub enum SessionCommand {
    SendText(String),
    /// The user's answer to [`SessionEvent::Confirm`].
    Confirm {
        confirm_id: String,
        approved: bool,
    },
    StartLive(Option<String>),
    StopLive,
    /// One microphone chunk (PCM16 24 kHz mono, little endian).
    Audio(Vec<u8>),
    /// Push to talk released.
    EndAudio,
    /// `task.activate`: resume a paused task, or continue one that ran out of time.
    Activate(String),
    MemoryGet,
    MemorySet(MemorySet),
    MemoryClear(MemoryClear),
    /// Close the connection and end the thread.
    Close,
}

/// From the session thread to the UI.
#[derive(Debug, Clone, PartialEq)]
pub enum SessionEvent {
    Started {
        session: String,
        brain: String,
    },
    Say(String),
    Label(String),
    /// `task.updated` state: active, queued, done, stopped.
    Task(String),
    Result(CommandResult),
    /// Local-only notes (never sent to the brain).
    Note(String),
    /// The user took over; the agent's in-flight commands were refused.
    Paused,
    /// Stopped for good (Esc twice or Stop). `released`: keys and buttons let go.
    Stopped {
        released: Vec<String>,
    },
    /// Ask the user; answer with [`SessionHandle::confirm`] (only with `ui_confirms`).
    Confirm(ConfirmRequest),
    /// Points, ink, live state and transcripts, a single Esc: for the overlay.
    Show(UiEvent),
    Error(String),
    Ended,
}

pub struct SessionHandle {
    tx: Sender<SessionCommand>,
    safety: Safety,
    pub events: Receiver<SessionEvent>,
    thread: Option<JoinHandle<()>>,
}

impl SessionHandle {
    pub fn send_text(&self, text: &str) {
        let _ = self.tx.send(SessionCommand::SendText(text.into()));
    }
    pub fn activate_task(&self, task_id: &str) {
        let _ = self.tx.send(SessionCommand::Activate(task_id.into()));
    }
    pub fn memory_get(&self) {
        let _ = self.tx.send(SessionCommand::MemoryGet);
    }
    pub fn memory_set(&self, set: MemorySet) {
        let _ = self.tx.send(SessionCommand::MemorySet(set));
    }
    pub fn memory_clear(&self, clear: MemoryClear) {
        let _ = self.tx.send(SessionCommand::MemoryClear(clear));
    }
    pub fn confirm(&self, confirm_id: &str, approved: bool) {
        let _ = self.tx.send(SessionCommand::Confirm { confirm_id: confirm_id.into(), approved });
    }
    pub fn start_live(&self, provider: Option<String>) {
        let _ = self.tx.send(SessionCommand::StartLive(provider));
    }
    pub fn stop_live(&self) {
        let _ = self.tx.send(SessionCommand::StopLive);
    }
    pub fn send_audio(&self, chunk: Vec<u8>) {
        let _ = self.tx.send(SessionCommand::Audio(chunk));
    }
    pub fn end_audio(&self) {
        let _ = self.tx.send(SessionCommand::EndAudio);
    }
    /// A user input event from elsewhere (the app's own monitor, a test).
    /// Takes effect at once, even mid-command.
    pub fn user_event(&self, e: UserEvent) {
        self.safety.observe(e);
    }
    /// The user pressed Stop: like Esc twice, at once.
    pub fn stop(&self) {
        self.safety.stop();
    }
    /// The session's shared safety state, for another input monitor.
    pub fn safety(&self) -> Safety {
        self.safety.clone()
    }
    /// Close and wait for the thread.
    pub fn close(mut self) {
        let _ = self.tx.send(SessionCommand::Close);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
    pub fn is_finished(&self) -> bool {
        self.thread.as_ref().is_none_or(|t| t.is_finished())
    }
}

impl Drop for SessionHandle {
    fn drop(&mut self) {
        let _ = self.tx.send(SessionCommand::Close);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Plays agent voice. [`crate::audio::VoicePlayer`] on macOS.
pub trait VoiceOut {
    fn play(&mut self, pcm: &[u8]);
    fn flush(&mut self);
}

#[cfg(target_os = "macos")]
impl VoiceOut for crate::audio::VoicePlayer {
    fn play(&mut self, pcm: &[u8]) {
        let _ = crate::audio::VoicePlayer::play(self, pcm);
    }
    fn flush(&mut self) {
        crate::audio::VoicePlayer::flush(self);
    }
}

/// The core's UI seam as session events, plus the voice.
struct ChannelUi {
    out: Sender<SessionEvent>,
    confirms: bool,
    voice: Option<Box<dyn VoiceOut>>,
}

impl ChannelUi {
    fn emit(&self, e: SessionEvent) {
        let _ = self.out.send(e);
    }
}

impl Ui for ChannelUi {
    fn confirm(&mut self, r: &ConfirmRequest) -> Option<bool> {
        if !self.confirms {
            return Some(false);
        }
        self.emit(SessionEvent::Confirm(r.clone()));
        None
    }

    fn event(&mut self, e: UiEvent) {
        let e = match e {
            UiEvent::Say(s) => SessionEvent::Say(s),
            // The full label and task also go out as `Show` (detail, id, title).
            UiEvent::Label(l) => {
                self.emit(SessionEvent::Show(UiEvent::Label(l.clone())));
                SessionEvent::Label(l.label)
            }
            UiEvent::Task(t) => {
                self.emit(SessionEvent::Show(UiEvent::Task(t.clone())));
                SessionEvent::Task(t.state)
            }
            UiEvent::Result(r) => SessionEvent::Result(r),
            UiEvent::Note(n) => SessionEvent::Note(n),
            // The app shows the message when a task ends in an error.
            UiEvent::Error(e) => {
                self.emit(SessionEvent::Show(UiEvent::Error(e.clone())));
                SessionEvent::Note(format!("brain error {}: {}", e.code, e.message))
            }
            UiEvent::Interrupted { scope: NackScope::Escape, released } => SessionEvent::Stopped { released },
            UiEvent::Interrupted { .. } => SessionEvent::Paused,
            UiEvent::Voice(pcm) => {
                if let Some(v) = &mut self.voice {
                    v.play(&pcm);
                }
                return;
            }
            UiEvent::VoiceFlush => {
                if let Some(v) = &mut self.voice {
                    v.flush();
                }
                return;
            }
            other => SessionEvent::Show(other),
        };
        self.emit(e);
    }

    fn plays_voice(&self) -> bool {
        self.voice.is_some()
    }
}

/// Start a session on a new thread. `connect` opens the transport and
/// `build` the backends, both on that thread.
pub fn start<T, C, B>(client_name: &str, opts: SessionOptions, connect: C, build: B) -> SessionHandle
where
    T: Transport + 'static,
    C: FnOnce(&str) -> Result<T, String> + Send + 'static,
    B: FnOnce() -> Result<Backends, String> + Send + 'static,
{
    spawn(client_name, opts, connect, build, None)
}

/// [`start`] with the user's input read from `input` instead of the
/// listen-only tap (`opts.listen` is ignored): another monitor, or a fake
/// tap in tests.
pub fn start_with_input<T, C, B>(
    client_name: &str,
    opts: SessionOptions,
    connect: C,
    build: B,
    input: Receiver<ObservedInput>,
) -> SessionHandle
where
    T: Transport + 'static,
    C: FnOnce(&str) -> Result<T, String> + Send + 'static,
    B: FnOnce() -> Result<Backends, String> + Send + 'static,
{
    spawn(client_name, opts, connect, build, Some(input))
}

fn spawn<T, C, B>(
    client_name: &str,
    opts: SessionOptions,
    connect: C,
    build: B,
    input: Option<Receiver<ObservedInput>>,
) -> SessionHandle
where
    T: Transport + 'static,
    C: FnOnce(&str) -> Result<T, String> + Send + 'static,
    B: FnOnce() -> Result<Backends, String> + Send + 'static,
{
    let (tx, rx) = channel();
    let (etx, events) = channel();
    let safety = Safety::default();
    let name = client_name.to_string();
    let shared = safety.clone();
    let thread = std::thread::Builder::new()
        .name("rustfall-session".into())
        .spawn(move || {
            // A thread of our own has no autorelease pool: give the session
            // one, so Objective-C objects autoreleased by the backends (per
            // frame capture has its own pool) are freed, not leaked.
            in_pool(|| {
                if let Err(e) = run(&name, opts, connect, build, input, shared, rx, &etx) {
                    let _ = etx.send(SessionEvent::Error(e));
                }
            });
            let _ = etx.send(SessionEvent::Ended);
        })
        .expect("spawn the session thread");
    SessionHandle { tx, safety, events, thread: Some(thread) }
}

#[cfg(target_os = "macos")]
fn in_pool<R>(f: impl FnOnce() -> R) -> R {
    objc2::rc::autoreleasepool(|_| f())
}

#[cfg(not(target_os = "macos"))]
fn in_pool<R>(f: impl FnOnce() -> R) -> R {
    f()
}

#[cfg(target_os = "macos")]
fn listen() -> Option<(crate::tap::InputTap, Receiver<ObservedInput>)> {
    crate::tap::InputTap::start().ok()
}

#[cfg(not(target_os = "macos"))]
fn listen() -> Option<((), Receiver<ObservedInput>)> {
    None
}

#[cfg(target_os = "macos")]
fn voice() -> Option<Box<dyn VoiceOut>> {
    crate::audio::VoicePlayer::new().map(|v| Box::new(v) as Box<dyn VoiceOut>)
}

#[cfg(not(target_os = "macos"))]
fn voice() -> Option<Box<dyn VoiceOut>> {
    None
}

/// Feed the tap's events to `safety` on their own thread until the tap stops.
fn forward(taps: Receiver<ObservedInput>, mut takeover: Takeover, safety: Safety) {
    let spawned = std::thread::Builder::new().name("rustfall-takeover".into()).spawn(move || {
        for o in taps {
            if let Some(e) = takeover.feed(&o, safety.busy()) {
                safety.observe(e);
            }
        }
    });
    if let Err(e) = spawned {
        eprintln!("takeover thread: {e}");
    }
}

#[allow(clippy::too_many_arguments)]
fn run<T, C, B>(
    name: &str,
    opts: SessionOptions,
    connect: C,
    build: B,
    input: Option<Receiver<ObservedInput>>,
    safety: Safety,
    rx: Receiver<SessionCommand>,
    out: &Sender<SessionEvent>,
) -> Result<(), String>
where
    T: Transport,
    C: FnOnce(&str) -> Result<T, String>,
    B: FnOnce() -> Result<Backends, String>,
{
    let emit = |e: SessionEvent| {
        let _ = out.send(e);
    };
    // The tap first: drive mode never connects without takeover detection.
    let (tap, taps) = match input {
        Some(taps) => (None, Some(taps)),
        None if opts.listen => listen().map_or((None, None), |(tap, taps)| (Some(tap), Some(taps))),
        None => (None, None),
    };
    if opts.mode == Mode::Drive && taps.is_none() {
        return Err("Drive requires Input Monitoring".into());
    }
    // What clicking and reading other apps needs: said once, so a run that
    // cannot click is explained in the log rather than looking like a miss.
    let p = crate::permissions::status();
    if opts.mode != Mode::DryRun && !(p.accessibility && p.post_events) {
        emit(SessionEvent::Note(format!(
            "permissions: accessibility={} post_events={}: without both, clicks and keys may not reach other apps",
            p.accessibility, p.post_events
        )));
    }
    if opts.listen && taps.is_none() {
        emit(SessionEvent::Note("Input Monitoring is not granted: Esc-to-stop and takeover detection are off".into()));
    }
    let backends = build()?;
    let t = connect(&opts.brain_url)?;
    let mut cfg = ClientConfig::new(name);
    cfg.mode = opts.mode;
    cfg.scope = opts.scope.clone();
    cfg.drive_consent = opts.drive_consent;
    cfg.confirmations = opts.confirmations;
    cfg.interrupt_on_input = opts.interrupt_on_input;
    cfg.pace = opts.pace;
    cfg.show_work = opts.show_work;
    cfg.fast = opts.fast;
    cfg.foreman = opts.foreman;
    let ui = ChannelUi { out: out.clone(), confirms: opts.ui_confirms, voice: if opts.speak_live { voice() } else { None } };
    let mut c = Client::new(cfg, t, backends).with_safety(safety.clone()).with_ui(Box::new(ui));
    // Kept until the session ends: dropping it stops the tap and the forwarder.
    let _tap = tap;
    if let Some(taps) = taps {
        let takeover = Takeover::new(opts.mode, opts.tolerance, opts.interrupt_on_input);
        forward(taps, takeover, safety.clone());
    }
    let created = c.start(Duration::from_secs(5))?;
    emit(SessionEvent::Started { session: created.session, brain: created.brain });

    let d = Drive {
        text: opts.text.clone(),
        frame_interval: opts.frame_interval,
        until: Instant::now() + Duration::from_secs(60 * 60 * 24 * 365),
        end_on_task: false,
    };
    let result = runner::drive(&mut c, &d, |c| {
        loop {
            match rx.try_recv() {
                Ok(SessionCommand::SendText(t)) => c.send_text(&t)?,
                Ok(SessionCommand::Confirm { confirm_id, approved }) => c.reply_confirm(&confirm_id, approved)?,
                Ok(SessionCommand::StartLive(p)) => c.start_live(p)?,
                Ok(SessionCommand::StopLive) => c.stop_live()?,
                Ok(SessionCommand::Activate(id)) => c.activate_task(&id)?,
                Ok(SessionCommand::MemoryGet) => c.memory_get()?,
                Ok(SessionCommand::MemorySet(m)) => c.memory_set(&m)?,
                Ok(SessionCommand::MemoryClear(m)) => c.memory_clear(&m)?,
                Ok(SessionCommand::Audio(chunk)) => c.send_audio(&chunk)?,
                Ok(SessionCommand::EndAudio) => c.end_audio()?,
                Ok(SessionCommand::Close) | Err(TryRecvError::Disconnected) => return Ok(false),
                Err(TryRecvError::Empty) => return Ok(true),
            }
        }
    });
    // Closing or failing: never leave a key or button down.
    c.release_input();
    result.map(|_| ())
}
