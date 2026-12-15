//! A live session on its own thread: the library surface the menu-bar app
//! drives. Replaces `ClientSession` / `BrainConnection` (Swift) by running
//! the shared core [`Client`] and adding what macOS needs around it.
//!
//! The app calls [`start`] and keeps the [`SessionHandle`]: commands go in
//! ([`SessionHandle::send_text`], [`SessionHandle::stop`], ...), events come
//! out ([`SessionEvent`]) for the UI. Backends are built on the session
//! thread, because the core's backends are not `Send`. A mode switch is a
//! new session: stop this one and start another with the new options.
//!
//! When Input Monitoring is granted and `listen` is on, a listen-only tap
//! feeds [`Takeover`]: Esc twice stops the session (NACK scope `escape`,
//! held input released), and the user's own input pauses the agent
//! (`user_input`). Without it the session runs and says so once.

use std::sync::mpsc::{Receiver, Sender, TryRecvError, channel};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use freefall_client_core::backend::Backends;
use freefall_client_core::privacy::CaptureScope;
use freefall_client_core::protocol::{BrainEvent, CommandResult, DEFAULT_BRAIN_URL, Mode};
use freefall_client_core::safety::{ConfirmPolicy, Decision, UserEvent};
use freefall_client_core::session::{Client, ClientConfig};
use freefall_client_core::transport::Transport;

use crate::takeover::{ObservedInput, PointerTolerance, Takeover};

/// What a session is started with.
#[derive(Debug, Clone)]
pub struct SessionOptions {
    pub brain_url: String,
    pub mode: Mode,
    pub scope: CaptureScope,
    pub drive_consent: bool,
    pub confirm: ConfirmPolicy,
    pub tolerance: PointerTolerance,
    /// None: the mode's default (drive interrupts on user input).
    pub interrupt_on_input: Option<bool>,
    /// Time between frames.
    pub frame_interval: Duration,
    /// Start the listen-only tap (only if Input Monitoring is granted).
    pub listen: bool,
    /// One request sent right after the session starts.
    pub text: Option<String>,
}

impl Default for SessionOptions {
    fn default() -> Self {
        SessionOptions {
            brain_url: DEFAULT_BRAIN_URL.into(),
            mode: Mode::DryRun,
            scope: CaptureScope::FullScreen { display: 1 },
            drive_consent: false,
            confirm: ConfirmPolicy::Deny,
            tolerance: PointerTolerance::Standard,
            interrupt_on_input: None,
            frame_interval: Duration::from_millis(250),
            listen: true,
            text: None,
        }
    }
}

/// From the UI to the session thread.
#[derive(Debug, Clone)]
pub enum SessionCommand {
    SendText(String),
    /// A user input event from elsewhere (the app's own monitor, a test).
    UserEvent(UserEvent),
    /// The user pressed Stop: like Esc twice.
    Stop,
    /// Close the connection and end the thread.
    Close,
}

/// From the session thread to the UI.
#[derive(Debug, Clone, PartialEq)]
pub enum SessionEvent {
    Started { session: String, brain: String },
    Say(String),
    Label(String),
    /// `task.updated` state: running, done, stopped, ...
    Task(String),
    Result(CommandResult),
    /// Local-only notes (never sent to the brain).
    Note(String),
    /// The user took over; the agent's in-flight commands were refused.
    Paused,
    /// Stopped for good (Esc twice or Stop). `released`: keys and buttons let go.
    Stopped { released: Vec<String> },
    Error(String),
    Ended,
}

/// Backends plus what the session needs to release held input.
pub struct Built {
    pub backends: Backends,
    /// Releases held keys and buttons on stop. None for fakes.
    pub release: Option<Box<dyn Fn() -> Vec<String>>>,
}

pub struct SessionHandle {
    tx: Sender<SessionCommand>,
    pub events: Receiver<SessionEvent>,
    thread: Option<JoinHandle<()>>,
}

impl SessionHandle {
    pub fn send_text(&self, text: &str) {
        let _ = self.tx.send(SessionCommand::SendText(text.into()));
    }
    pub fn user_event(&self, e: UserEvent) {
        let _ = self.tx.send(SessionCommand::UserEvent(e));
    }
    pub fn stop(&self) {
        let _ = self.tx.send(SessionCommand::Stop);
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

/// Start a session on a new thread. `connect` opens the transport and
/// `build` the backends, both on that thread.
pub fn start<T, C, B>(client_name: &str, opts: SessionOptions, connect: C, build: B) -> SessionHandle
where
    T: Transport + 'static,
    C: FnOnce(&str) -> Result<T, String> + Send + 'static,
    B: FnOnce() -> Result<Built, String> + Send + 'static,
{
    let (tx, rx) = channel();
    let (etx, events) = channel();
    let name = client_name.to_string();
    let thread = std::thread::Builder::new()
        .name("freefall-session".into())
        .spawn(move || {
            if let Err(e) = run(&name, opts, connect, build, rx, &etx) {
                let _ = etx.send(SessionEvent::Error(e));
            }
            let _ = etx.send(SessionEvent::Ended);
        })
        .expect("spawn the session thread");
    SessionHandle { tx, events, thread: Some(thread) }
}

#[cfg(target_os = "macos")]
fn listen() -> Option<(crate::tap::InputTap, Receiver<ObservedInput>)> {
    crate::tap::InputTap::start().ok()
}

#[cfg(not(target_os = "macos"))]
fn listen() -> Option<((), Receiver<ObservedInput>)> {
    None
}

fn run<T, C, B>(name: &str, opts: SessionOptions, connect: C, build: B, rx: Receiver<SessionCommand>, out: &Sender<SessionEvent>) -> Result<(), String>
where
    T: Transport,
    C: FnOnce(&str) -> Result<T, String>,
    B: FnOnce() -> Result<Built, String>,
{
    let emit = |e: SessionEvent| {
        let _ = out.send(e);
    };
    let built = build()?;
    let t = connect(&opts.brain_url)?;
    let mut cfg = ClientConfig::new(name);
    cfg.mode = opts.mode;
    cfg.scope = opts.scope.clone();
    cfg.drive_consent = opts.drive_consent;
    cfg.confirm = opts.confirm;
    let mut c = Client::new(cfg, t, built.backends);
    let created = c.start(Duration::from_secs(5))?;
    emit(SessionEvent::Started { session: created.session, brain: created.brain });

    let mut takeover = Takeover::new(opts.mode, opts.tolerance, opts.interrupt_on_input);
    let tap = if opts.listen { listen() } else { None };
    if opts.listen && tap.is_none() {
        emit(SessionEvent::Note("Input Monitoring is not granted: Esc-to-stop and takeover detection are off".into()));
    }

    let mut seen = (0usize, 0usize, 0usize, 0usize); // said, labels, results, log
    let mut flush = |c: &Client<T>| {
        for s in &c.said[seen.0..] {
            emit(SessionEvent::Say(s.clone()));
        }
        for l in &c.labels[seen.1..] {
            emit(SessionEvent::Label(l.clone()));
        }
        for r in &c.results[seen.2..] {
            emit(SessionEvent::Result(r.clone()));
        }
        for n in &c.log[seen.3..] {
            emit(SessionEvent::Note(n.clone()));
        }
        seen = (c.said.len(), c.labels.len(), c.results.len(), c.log.len());
    };
    let on_user = |c: &mut Client<T>, e: UserEvent| -> Result<(), String> {
        match c.on_user_event(e)? {
            Decision::Ignore => {}
            Decision::Interrupt => emit(SessionEvent::Paused),
            Decision::KillAll => {
                let released = built.release.as_ref().map(|r| r()).unwrap_or_default();
                emit(SessionEvent::Stopped { released });
            }
        }
        Ok(())
    };

    c.capture_once()?;
    if let Some(text) = &opts.text {
        c.send_text(text)?;
    }
    let mut last_frame = Instant::now();
    loop {
        loop {
            match rx.try_recv() {
                Ok(SessionCommand::SendText(t)) => c.send_text(&t)?,
                Ok(SessionCommand::UserEvent(e)) => on_user(&mut c, e)?,
                Ok(SessionCommand::Stop) => {
                    // Esc twice, as the tap would see it.
                    let t = c.now();
                    let esc = UserEvent { kind: freefall_client_core::safety::UserEventKind::KeyDown { escape: true }, tag: 0, t };
                    on_user(&mut c, esc)?;
                    on_user(&mut c, esc)?;
                }
                Ok(SessionCommand::Close) | Err(TryRecvError::Disconnected) => {
                    flush(&c);
                    return Ok(());
                }
                Err(TryRecvError::Empty) => break,
            }
        }
        if let Some((_, taps)) = &tap {
            while let Ok(o) = taps.try_recv() {
                if let Some(e) = takeover.feed(&o, false) {
                    let t = c.now();
                    on_user(&mut c, UserEvent { t, ..e })?;
                }
            }
        }
        match c.pump(Duration::from_millis(50)) {
            Ok(Some(BrainEvent::TaskUpdated(t))) => emit(SessionEvent::Task(t.state.clone())),
            Ok(_) => {}
            Err(e) => {
                flush(&c);
                return Err(e);
            }
        }
        flush(&c);
        if !c.stopped() && last_frame.elapsed() >= opts.frame_interval {
            c.capture_once()?;
            last_frame = Instant::now();
        }
    }
}
