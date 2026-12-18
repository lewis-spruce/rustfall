//! The app: status item and composer, windows, the overlay, push to talk,
//! the brain and the session. One `App` lives on the main thread; AppKit
//! callbacks and the 60 Hz timer reach it through [`with`].

use std::cell::RefCell;
use std::collections::HashMap;
use std::ptr::NonNull;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Bool, NSObject, ProtocolObject};
use objc2::{MainThreadOnly, Message, define_class, msg_send, sel};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSApplicationDelegate, NSBackingStoreType, NSBezierPath, NSColor, NSEvent,
    NSEventMask, NSEventModifierFlags, NSEventType, NSImage, NSMenu, NSMenuItem, NSPasteboard, NSPasteboardTypeString,
    NSStatusBar, NSStatusItem, NSWindow, NSWindowStyleMask, NSWindowTitleVisibility, NSWorkspace,
};
use objc2_foundation::{
    MainThreadMarker, NSBundle, NSNotification, NSObjectProtocol, NSPoint, NSRect, NSSize, NSString, NSTimer, NSURL, ns_string,
};
use objc2_web_kit::WKWebView;
use serde_json::{Value, json};

use rustfall_client_core::protocol::{MemoryClear, MemorySet, MemoryState, Mode};
use rustfall_client_core::transport::WsTransport;
use rustfall_client_core::ui::{GuideKind, UiEvent};
use rustfall_macos::audio::MicStreamer;
use rustfall_macos::brain_launch;
use rustfall_macos::brain_process::{BrainProcess, Outcome};
use rustfall_macos::keychain::KeychainStore;
use rustfall_macos::permissions::{self, MicStatus, Permission};
use rustfall_macos::session::{self, SessionEvent, SessionHandle, SessionOptions};
use rustfall_macos::speech::{self, SpeechEngine, SpeechSettings};
use rustfall_macos::takeover::PointerTolerance;

use super::composer::Composer;
use super::dock;
use super::hotkey::{self, Hotkey};
use super::overlay::{self, Overlay};
use super::web;
use crate::model::buddy::{Buddy, Mark, Out, State, dock_arrow_out};
use crate::model::composer::{self, Activity, Cmd, PillControl};
use crate::model::flow::{Flow, TaskState};
use crate::model::history::{self, History};
use crate::model::settings::{self, Settings, Store};
use crate::model::{TALK_SHORTCUT, VERSION, disclosure};

/// How the app was launched.
#[derive(Debug, Clone, Default)]
pub struct Launch {
    /// `--demo`: in-memory settings and history, a throwaway Keychain
    /// service, the Demo model and Dry-run. For trying the app safely.
    pub demo: bool,
}

#[derive(Debug, Clone, PartialEq)]
enum Status {
    Off,
    Connecting,
    Connected,
    Unreachable(String),
}

#[derive(Debug, Clone, PartialEq)]
enum Demo {
    Idle,
    Running,
    Done { planned: usize, said: String },
    Failed(String),
}

enum BrainMsg {
    Ensured(u64, Outcome),
    Restarted,
}

pub struct App {
    mtm: MainThreadMarker,
    launch: Launch,
    store: Store,
    history_path: Option<std::path::PathBuf>,
    keychain: KeychainStore,
    pub settings: Settings,
    history: History,
    buddy: overlay::Shared,
    overlay: Overlay,
    status_item: Option<Retained<NSStatusItem>>,
    delegate: Option<Retained<Delegate>>,
    icons: Vec<Retained<NSImage>>,
    composer: Option<Composer>,
    windows: HashMap<String, (Retained<NSWindow>, Retained<WKWebView>)>,
    rendered: HashMap<String, String>,
    status: Status,
    brain_note: Option<String>,
    session: Option<SessionHandle>,
    pending: Vec<String>,
    /// Text added to a running task, the queue and how runs ended.
    flow: Flow,
    /// What rustfall remembers, as the brain last said.
    memory: Option<MemoryState>,
    /// `--shot`: the buddy's clock, held still for the frame.
    shot_clock: Option<f64>,
    /// The Dock tile shows the icon without its arrow: the arrow is out.
    arrow_out: bool,
    /// The cursor is out of its slot, working: the page folds the slot away.
    slot_away: bool,
    /// The pointer is over the composer: it shows its close button.
    composer_hover: bool,
    /// Opened from the Dock (or Finder): the tick at which the arrow flies
    /// out of the Dock icon to the composer, once the icon has settled.
    summon_at: Option<u64>,
    /// Asked for click permission this launch already.
    asked_perms: bool,
    brain: Arc<Mutex<BrainProcess>>,
    brain_tx: Sender<BrainMsg>,
    brain_rx: Receiver<BrainMsg>,
    attempt: u64,
    listening: bool,
    /// Listening because the talk keys are held (not the mic button).
    held: bool,
    mic: Option<MicStreamer>,
    mic_rx: Option<Receiver<Vec<u8>>>,
    level: Arc<AtomicU64>,
    speech: Option<Box<dyn SpeechEngine>>,
    started: HashMap<String, Instant>,
    demo: Demo,
    demo_task: Option<String>,
    demo_said: String,
    forced_dry_run: bool,
    key_failed: bool,
    hotkey: Option<Hotkey>,
    ticks: u64,
    dirty: bool,
    quit: bool,
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

/// Run `f` on the app, unless it is not there or already borrowed (a
/// re-entrant AppKit callback): then nothing happens.
pub fn with<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
    APP.with(|a| a.try_borrow_mut().ok()?.as_mut().map(f))
}

pub fn mode_parse(s: &str) -> Mode {
    Mode::parse(s).unwrap_or(Mode::DryRun)
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements; no Drop.
    #[unsafe(super = NSObject)]
    #[thread_kind = MainThreadOnly]
    pub struct Delegate;

    unsafe impl NSObjectProtocol for Delegate {}

    unsafe impl NSApplicationDelegate for Delegate {
        #[unsafe(method(applicationDidFinishLaunching:))]
        fn did_finish(&self, _n: &NSNotification) {
            with(|a| a.launched(self));
        }

        /// A click on the Dock icon: show the composer, like the menu-bar item.
        #[unsafe(method(applicationShouldHandleReopen:hasVisibleWindows:))]
        fn should_reopen(&self, _app: &NSApplication, _visible: Bool) -> Bool {
            with(|a| {
                if a.buddy.borrow().launch.is_none() {
                    a.toggle_composer();
                }
            });
            Bool::NO
        }

        #[unsafe(method(applicationWillTerminate:))]
        fn will_terminate(&self, _n: &NSNotification) {
            with(|a| a.shutdown());
        }
    }

    impl Delegate {
        /// Primary click: summon or hide the composer. Secondary (or
        /// Control) click: the menu.
        #[unsafe(method(statusClicked:))]
        fn status_clicked(&self, _sender: Option<&AnyObject>) {
            let mtm = self.mtm();
            let secondary = NSApplication::sharedApplication(mtm).currentEvent().is_some_and(|e| {
                e.r#type() == NSEventType::RightMouseUp || e.modifierFlags().contains(NSEventModifierFlags::Control)
            });
            if !secondary {
                with(|a| a.toggle_composer());
                return;
            }
            let button = with(|a| a.status_item.as_ref().and_then(|i| i.button(mtm))).flatten();
            if let Some(b) = button {
                let at = NSPoint::new(0.0, b.bounds().size.height + 5.0);
                pop_menu(self, at, &b);
            }
        }

        #[unsafe(method(menuHistory:))]
        fn menu_history(&self, _sender: Option<&AnyObject>) {
            with(|a| a.show("history"));
        }

        #[unsafe(method(menuSettings:))]
        fn menu_settings(&self, _sender: Option<&AnyObject>) {
            with(|a| a.show("settings"));
        }

        #[unsafe(method(menuStop:))]
        fn menu_stop(&self, _sender: Option<&AnyObject>) {
            with(|a| a.stop());
        }

        #[unsafe(method(menuQuit:))]
        fn menu_quit(&self, _sender: Option<&AnyObject>) {
            with(|a| a.quit = true);
        }
    }
);

impl Delegate {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        // SAFETY: NSObject's init.
        unsafe { msg_send![Self::alloc(mtm), init] }
    }
}

/// Make `app` the one [`with`] reaches.
pub fn install(app: App) {
    APP.with(|a| *a.borrow_mut() = Some(app));
}

/// Ticks (60 Hz) between launch and the first summon: the Dock icon has
/// stopped bouncing and its frame can be read.
const SUMMON_DELAY_TICKS: u64 = 30;

/// Start the app (Dock icon and menu-bar item) and run until quit.
pub fn run(launch: Launch) {
    let mtm = MainThreadMarker::new().expect("the app runs on the main thread");
    let _ = rustfall_macos::keyboard_layout::warm_up();
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Regular);
    install(App::new(mtm, launch));
    let delegate = Delegate::new(mtm);
    app.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
    app.run();
}

impl App {
    pub fn new(mtm: MainThreadMarker, launch: Launch) -> App {
        let (store, history_path, keychain) = if launch.demo {
            (Store::Memory, None, KeychainStore::new("io.github.lewis-spruce.rustfall.demo"))
        } else {
            (Store::default_file(), Some(settings::support_dir().join("app-history.json")), KeychainStore::default())
        };
        let settings = store.load();
        let history = History { tasks: history_path.as_deref().and_then(settings::read_json).unwrap_or_default() };
        let mut b = Buddy::new(overlay::pointer(mtm));
        b.visible = settings.show_buddy;
        b.fast = settings.fast_mode;
        let buddy = Rc::new(RefCell::new(b));
        let mut brain = BrainProcess::new();
        brain.bundle_path = NSBundle::mainBundle().bundlePath().to_string();
        let (brain_tx, brain_rx) = channel();
        App {
            mtm,
            launch,
            store,
            history_path,
            keychain,
            settings,
            history,
            overlay: Overlay::new(buddy.clone()),
            buddy,
            status_item: None,
            delegate: None,
            icons: Vec::new(),
            composer: None,
            windows: HashMap::new(),
            rendered: HashMap::new(),
            status: Status::Off,
            brain_note: None,
            session: None,
            pending: Vec::new(),
            flow: Flow::new(),
            memory: None,
            shot_clock: None,
            arrow_out: false,
            slot_away: false,
            composer_hover: false,
            summon_at: None,
            asked_perms: false,
            brain: Arc::new(Mutex::new(brain)),
            brain_tx,
            brain_rx,
            attempt: 0,
            listening: false,
            held: false,
            mic: None,
            mic_rx: None,
            level: Arc::new(AtomicU64::new(0)),
            speech: None,
            started: HashMap::new(),
            demo: Demo::Idle,
            demo_task: None,
            demo_said: String::new(),
            forced_dry_run: false,
            key_failed: false,
            hotkey: None,
            ticks: 0,
            dirty: true,
            quit: false,
        }
    }

    fn launched(&mut self, delegate: &Delegate) {
        let mtm = self.mtm;
        install_menu(mtm);
        self.icons = vec![status_icon(false), status_icon(true)];
        let item = NSStatusBar::systemStatusBar().statusItemWithLength(-2.0);
        if let Some(b) = item.button(mtm) {
            b.setImage(Some(&self.icons[0]));
            // SAFETY: the delegate lives for the whole run.
            unsafe {
                b.setTarget(Some(delegate));
                b.setAction(Some(sel!(statusClicked:)));
            }
            b.sendActionOn(NSEventMask::LeftMouseUp | NSEventMask::RightMouseUp);
            b.setToolTip(Some(&NSString::from_str(&format!("rustfall: click to ask, hold {TALK_SHORTCUT} to talk"))));
        }
        self.status_item = Some(item);
        self.delegate = Some(delegate.retain());
        self.composer = Some(Composer::new(mtm, on_action));
        self.overlay.show(mtm);
        self.overlay.set_visible_to_capture(self.settings.let_model_see_rustfall);
        self.speech = speech::make(&self.speech_settings());
        self.hotkey = Hotkey::install(hotkey::SPACE, hotkey::CONTROL, |down| {
            with(|a| {
                if down {
                    a.start_listening();
                    a.held = a.listening;
                } else {
                    a.stop_listening();
                }
            });
        });
        // 60 Hz: the overlay, session events, the brain and the web views.
        let block = RcBlock::new(|_t: NonNull<NSTimer>| {
            let quit = with(|a| {
                a.tick();
                a.quit
            });
            if quit == Some(true) {
                NSApplication::sharedApplication(MainThreadMarker::new().unwrap()).terminate(None);
            }
        });
        // SAFETY: a repeating timer on the main run loop; the block owns no borrows.
        let _ = unsafe { NSTimer::scheduledTimerWithTimeInterval_repeats_block(1.0 / 60.0, true, &block) };
        let p = permissions::status();
        eprintln!(
            "rustfall: launch permissions: accessibility={} post_events={} screen={} input_monitoring={} exe={}",
            p.accessibility,
            p.post_events,
            p.screen_recording,
            p.listen_events,
            std::env::current_exe().map(|e| e.display().to_string()).unwrap_or_default()
        );
        if !self.settings.onboarded {
            self.show("onboarding");
        } else if !self.launch.demo {
            self.connect();
            // Opening the app is asking for it: the arrow leaves the Dock
            // icon and opens the composer, as a click on the icon does.
            self.summon_at = Some(self.ticks + SUMMON_DELAY_TICKS);
        }
    }

    fn shutdown(&mut self) {
        if let Some(s) = self.session.take() {
            s.close();
        }
        if let Some(m) = &mut self.mic {
            m.stop();
        }
        if let Ok(mut b) = self.brain.lock() {
            b.stop(); // only stops a brain this app started
        }
    }

    fn speech_settings(&self) -> SpeechSettings {
        SpeechSettings { enabled: self.settings.voice_on, rate: self.settings.voice_rate, ..Default::default() }
    }

    fn save(&mut self) {
        self.store.save(&self.settings);
        self.dirty = true;
    }

    fn save_history(&self) {
        if let Some(p) = &self.history_path {
            settings::write_json(p, &self.history.tasks);
        }
    }

    // ------------------------------------------------------------ windows

    fn toggle_composer(&mut self) {
        if !self.settings.onboarded {
            self.show("onboarding");
        } else if self.composer.as_ref().is_some_and(Composer::is_shown) {
            self.hide_composer();
        } else {
            self.summon();
        }
    }

    /// Show the composer (one retained panel, so never a second one). With
    /// the cursor on, the Ember arrow leaves the Dock icon and flies up to
    /// open it.
    fn summon(&mut self) {
        let mtm = self.mtm;
        let Some(c) = &mut self.composer else { return };
        if self.buddy.borrow().visible && !self.launch.demo {
            if self.buddy.borrow().launch.is_none() && !c.is_shown() {
                let (from, size) = dock::home(mtm);
                let to = c.landing(mtm);
                self.buddy.borrow_mut().launch(from, to, (size, 22.0), true);
            }
        } else {
            c.show(mtm);
        }
        self.dirty = true;
    }

    /// The Dock tile shows its arrow again the moment the arrow is back, from
    /// state every tick, so no way of closing the composer or ending a flight
    /// can leave the tile stuck empty.
    fn sync_dock_icon(&mut self) {
        if self.launch.demo || self.shot_clock.is_some() {
            return;
        }
        let shown = self.composer.as_ref().is_some_and(Composer::is_shown);
        let out = {
            let b = self.buddy.borrow();
            dock_arrow_out(b.visible, b.launch.as_ref(), shown)
        };
        if out != self.arrow_out {
            self.arrow_out = out;
            dock::set_arrow_out(self.mtm, out);
        }
    }

    /// Hide, keeping the draft. A held or clicked mic ends first. The
    /// composer folds into the arrow, which flies back into the Dock icon.
    fn hide_composer(&mut self) {
        self.stop_listening();
        let mtm = self.mtm;
        let Some(c) = &mut self.composer else { return };
        if !c.is_shown() {
            return;
        }
        if self.buddy.borrow().visible && !self.launch.demo {
            let from = c.landing(mtm);
            c.close_animated();
            let (to, size) = dock::home(mtm);
            self.buddy.borrow_mut().launch(from, to, (22.0, size), false);
        } else {
            c.hide();
        }
    }

    fn show(&mut self, name: &str) {
        let app = NSApplication::sharedApplication(self.mtm);
        if let Some((w, _)) = self.windows.get(name) {
            w.makeKeyAndOrderFront(None);
            app.activate();
            return;
        }
        let (size, title) = match name {
            "onboarding" => ((540.0, 470.0), "rustfall"),
            "settings" => ((700.0, 520.0), "Settings"),
            "history" => ((780.0, 520.0), "History"),
            _ => ((480.0, 260.0), "What rustfall sends"),
        };
        let w = make_window(self.mtm, size, title);
        let web = web::make(self.mtm, name, size, on_action);
        w.setContentView(Some(&web));
        w.center();
        w.makeKeyAndOrderFront(None);
        app.activate();
        self.rendered.remove(name);
        self.dirty = true;
        self.windows.insert(name.into(), (w, web));
    }

    fn close(&mut self, name: &str) {
        if let Some((w, _)) = self.windows.remove(name) {
            w.close();
        }
        self.rendered.remove(name);
    }

    // ------------------------------------------------------------ session

    fn recipients(&self) -> Vec<String> {
        let s = &self.settings;
        disclosure::recipients(&s.provider, &s.decider, None, self.keychain.has("OPENAI_API_KEY"))
    }

    fn accepted(&self) -> bool {
        disclosure::covers(self.settings.accepted_recipients.as_deref(), &self.recipients())
    }

    fn mode(&self) -> Mode {
        if self.forced_dry_run {
            return Mode::DryRun;
        }
        brain_launch::effective_mode(mode_parse(&self.settings.mode), &self.settings.provider, self.settings.drive_consent)
    }

    fn close_session(&mut self) {
        if let Some(s) = self.session.take() {
            s.close();
        }
        self.status = Status::Off;
        self.dirty = true;
    }

    /// Start the local brain if needed (and allowed), then open the session.
    pub fn connect(&mut self) {
        self.attempt += 1;
        self.close_session();
        // Nothing is captured or sent before the user accepted the disclosure.
        if !self.accepted() {
            if !self.windows.contains_key("onboarding") {
                self.show("disclosure");
            }
            return;
        }
        let Some(url) = brain_launch::session_url(&self.settings.brain_url) else {
            let why = "Enter a valid ws:// or wss:// address in Settings > Brain.".to_string();
            self.fail(why);
            return;
        };
        self.status = Status::Connecting;
        if !self.settings.auto_start_brain || brain_launch::local_endpoint(&url).is_none() {
            self.open_session(&url);
            return;
        }
        self.brain_note = Some("Starting the brain".into());
        let spec = brain_launch::spec(&self.settings.provider, &self.settings.model);
        let decider = brain_launch::decider_spec(&self.settings.decider, &self.settings.provider, &self.settings.model);
        let accounts = brain_launch::brain_key_accounts(&self.settings.provider, &self.settings.live_provider);
        let brain = self.brain.clone();
        let tx = self.brain_tx.clone();
        let attempt = self.attempt;
        let service = self.launch.demo;
        std::thread::spawn(move || {
            let keys =
                if service { KeychainStore::new("io.github.lewis-spruce.rustfall.demo") } else { KeychainStore::default() };
            let outcome = match brain.lock() {
                Ok(mut b) => b.ensure(&url, &spec, decider.as_deref(), || keys.keys(&accounts)),
                Err(_) => Outcome::Failed("The brain process is unavailable.".into()),
            };
            let _ = tx.send(BrainMsg::Ensured(attempt, outcome));
        });
    }

    fn fail(&mut self, why: String) {
        if self.buddy.borrow().state == State::Thinking {
            self.buddy.borrow_mut().set(State::Idle, Some(String::new())); // no answer is coming
        }
        self.brain_note = Some(why.clone());
        self.status = Status::Unreachable(why.clone());
        self.pending.clear();
        if self.demo == Demo::Running {
            self.demo = Demo::Failed(why);
            self.forced_dry_run = false;
        }
        self.dirty = true;
    }

    fn open_session(&mut self, url: &str) {
        let mode = self.mode();
        let s = &self.settings;
        let opts = SessionOptions {
            brain_url: url.into(),
            mode,
            scope: rustfall_macos::full_screen(),
            drive_consent: s.drive_consent,
            confirmations: s.confirm_risky,
            ui_confirms: true,
            tolerance: PointerTolerance::parse(&s.pointer_tolerance).unwrap_or_default(),
            listen: true,
            speak_live: true,
            // With the cursor shown, act as a person would so it can be followed.
            pace: Some({
                let style = rustfall_client_core::human::Style::parse(&s.input_style).unwrap_or_default();
                let pace =
                    if s.fast_mode { rustfall_client_core::Pace::FAST } else { rustfall_client_core::Pace::with_style(style) };
                // No buddy to watch: no wait for it, the same typing and pointer.
                if s.show_buddy { pace } else { rustfall_client_core::Pace { travel: std::time::Duration::ZERO, ..pace } }
            }),
            show_work: s.show_work,
            fast: s.fast_mode,
            foreman: s.foreman,
            ..Default::default()
        };
        self.overlay.set_visible_to_capture(s.let_model_see_rustfall);
        self.status = Status::Connecting;
        self.session = Some(session::start(
            rustfall_macos::CLIENT_NAME,
            opts,
            |u| WsTransport::connect(u, Duration::from_secs(5)),
            move || rustfall_macos::real_backends(mode, None),
        ));
    }

    /// A key, the model or the decision model changed: restart the brain we started.
    fn brain_settings_changed(&mut self) {
        let had = self.session.is_some();
        self.close_session();
        let brain = self.brain.clone();
        let tx = self.brain_tx.clone();
        std::thread::spawn(move || {
            if let Ok(mut b) = brain.lock() {
                b.stop();
            }
            if had {
                let _ = tx.send(BrainMsg::Restarted);
            }
        });
    }

    pub fn ask(&mut self, text: &str) {
        let t = text.trim();
        if t.is_empty() {
            return;
        }
        // Text typed during a run goes into it (the brain steers it in or
        // queues it): the run is not starting over, so nothing resets.
        let running = self.flow.running()
            || matches!(self.buddy.borrow().state, State::Thinking | State::Working | State::Waiting | State::Paused);
        self.flow.asked(t);
        // Acting without click permission fails silently: ask macOS once a
        // launch, which shows its prompt or opens the Accessibility pane.
        let acts = matches!(self.settings.mode.as_str(), "background" | "drive");
        let p = permissions::status();
        if acts && !(p.accessibility && p.post_events) && !self.asked_perms {
            self.asked_perms = true;
            eprintln!("rustfall: no click permission (accessibility={} post_events={}): asking", p.accessibility, p.post_events);
            permissions::request(Permission::Accessibility);
        }
        if !running {
            // Spin at once: the brain's own label comes a round trip later.
            self.buddy.borrow_mut().set(State::Thinking, None);
        }
        self.dirty = true;
        match &self.session {
            Some(s) if self.status == Status::Connected => s.send_text(t),
            _ => {
                // Sent once the session is up (the brain may take a few seconds).
                self.pending.push(t.into());
                if self.status != Status::Connecting {
                    self.connect();
                }
            }
        }
    }

    pub fn stop(&mut self) {
        self.pending.clear();
        if self.session.is_none() || self.status != Status::Connected {
            // Nothing reached the brain, so no Stopped comes back to end the spinner.
            self.buddy.borrow_mut().set(State::Idle, Some(String::new()));
        }
        if let Some(s) = &self.session {
            s.stop();
        }
    }

    fn run_demo(&mut self, instant: bool) {
        let p = brain_launch::provider(&self.settings.provider);
        if !instant
            && let Some(account) = p.key_account
            && !self.keychain.has(account)
        {
            self.demo = Demo::Failed(format!(
                "{} needs a key. Paste it in Settings > Models, or go back and pick the Demo model.",
                p.name
            ));
            return;
        }
        self.demo = Demo::Running;
        self.demo_task = None;
        self.demo_said.clear();
        self.forced_dry_run = true;
        self.pending = vec![if instant {
            "scroll down".into()
        } else {
            "Find the most obvious button on screen and say what it does. Dry run: do not change anything.".into()
        }];
        self.connect();
    }

    // ------------------------------------------------------------ voice

    fn start_listening(&mut self) {
        if let Some(s) = &self.speech {
            s.stop(); // the talk shortcut silences rustfall at once
        }
        if self.listening {
            return;
        }
        if !self.accepted() {
            self.show("disclosure");
            return;
        }
        if self.session.is_none() {
            self.connect();
        }
        let (tx, rx) = channel();
        let level = self.level.clone();
        let mut mic = MicStreamer::new(
            move |c| {
                let _ = tx.send(c);
            },
            move |l| level.store(l.to_bits(), Ordering::Relaxed),
        );
        match mic.start() {
            Ok(()) => {
                self.mic = Some(mic);
                self.mic_rx = Some(rx);
                self.listening = true;
                self.buddy.borrow_mut().set(State::Listening, None);
            }
            Err(_) => self.buddy.borrow_mut().error("Microphone unavailable"),
        }
        self.dirty = true;
    }

    fn stop_listening(&mut self) {
        if !self.listening {
            return;
        }
        if let Some(mut m) = self.mic.take() {
            m.stop();
        }
        self.forward_mic();
        self.mic_rx = None;
        self.listening = false;
        self.held = false;
        if let Some(s) = &self.session {
            s.end_audio();
        }
        self.buddy.borrow_mut().set(State::Thinking, None);
        self.dirty = true;
    }

    fn forward_mic(&mut self) {
        if let (Some(rx), Some(s)) = (&self.mic_rx, &self.session) {
            for c in rx.try_iter() {
                s.send_audio(c);
            }
        }
    }

    // ------------------------------------------------------------ the tick

    fn tick(&mut self) {
        self.ticks += 1;
        let t = Instant::now();
        let now = self.ticks as f64 / 60.0;
        let _ = t;
        self.flow.tick(now);
        if self.summon_at.is_some_and(|at| self.ticks >= at) {
            self.summon_at = None;
            if !self.composer.as_ref().is_some_and(Composer::is_shown) {
                self.summon();
            }
        }
        // Brain.
        while let Ok(m) = self.brain_rx.try_recv() {
            match m {
                BrainMsg::Ensured(a, _) if a != self.attempt => {}
                BrainMsg::Ensured(_, Outcome::Failed(why)) => self.fail(why),
                BrainMsg::Ensured(_, ok) => {
                    self.brain_note = (ok == Outcome::AlreadyRunning)
                        .then(|| "Using a brain that is already running at this address.".to_string());
                    if let Some(url) = brain_launch::session_url(&self.settings.brain_url) {
                        self.open_session(&url);
                    }
                }
                BrainMsg::Restarted => self.connect(),
            }
        }
        // A release the hotkey handler missed (re-entrant, or eaten by the
        // system) must not leave the mic open: Control up ends the hold.
        if self.held && !NSEvent::modifierFlags_class().contains(NSEventModifierFlags::Control) {
            self.stop_listening();
        }
        self.forward_mic();
        // Session events.
        let events: Vec<SessionEvent> = self.session.as_ref().map(|s| s.events.try_iter().collect()).unwrap_or_default();
        for e in events {
            self.on_event(e);
        }
        // Overlay.
        let pointer = overlay::pointer(self.mtm);
        let home = self.composer.as_ref().and_then(|c| c.home(self.mtm));
        let outs = {
            let mut b = self.buddy.borrow_mut();
            b.set_home(home);
            b.mic_level = f64::from_bits(self.level.load(Ordering::Relaxed));
            b.advance(pointer, now)
        };
        let away = self.buddy.borrow().perch == crate::model::buddy::Perch::Out;
        let hover = self.composer.as_ref().is_some_and(Composer::hovered);
        if away != self.slot_away || hover != self.composer_hover {
            self.slot_away = away;
            self.composer_hover = hover;
            self.render_composer(None);
        }
        for o in outs {
            match o {
                Out::Confirm { id, approved } => {
                    if let Some(s) = &self.session {
                        s.confirm(&id, approved);
                    }
                }
                Out::Stop => self.stop(),
                Out::Landed { opening: true } => {
                    if let Some(c) = &mut self.composer {
                        c.open_animated(self.mtm);
                    }
                }
                Out::Landed { opening: false } => {}
            }
        }
        self.sync_dock_icon();
        self.overlay.refresh(pointer);
        if let Some(c) = &mut self.composer {
            c.step(now);
            if self.ticks % 15 == 0 {
                let me = std::process::id() as i32;
                if let Some(front) = NSWorkspace::sharedWorkspace().frontmostApplication().filter(|a| a.processIdentifier() != me)
                {
                    c.last_other = Some(front);
                }
            }
        }
        // The composer's level meter, apart from its text (15 Hz).
        if self.listening
            && self.ticks % 4 == 0
            && let Some(c) = self.composer.as_ref().filter(|c| c.is_shown())
        {
            c.eval(&format!("window.ff && ff.level({:.3})", f64::from_bits(self.level.load(Ordering::Relaxed))));
        }
        // Status icon and web views (4 Hz, or at once after a change).
        if self.dirty || self.ticks % 15 == 0 {
            self.dirty = false;
            let running = self.buddy.borrow().state != State::Idle;
            if let Some(b) = self.status_item.as_ref().and_then(|i| i.button(self.mtm)) {
                b.setImage(Some(&self.icons[running as usize]));
            }
            self.render_all();
        }
    }

    fn on_event(&mut self, e: SessionEvent) {
        self.dirty = true;
        match e {
            SessionEvent::Started { .. } => {
                self.status = Status::Connected;
                self.brain_note = None;
                if let Some(s) = &self.session {
                    for t in self.pending.drain(..) {
                        s.send_text(&t);
                    }
                    s.memory_get(); // Settings > Memory shows what the brain holds
                }
            }
            SessionEvent::Say(s) => {
                self.buddy.borrow_mut().say(&s);
                if let Some(sp) = &self.speech {
                    sp.speak(&s);
                }
                self.demo_said = s;
            }
            SessionEvent::Show(UiEvent::Label(l)) => {
                self.buddy.borrow_mut().set_label(&l.label, l.detail.as_deref());
            }
            SessionEvent::Show(UiEvent::Task(t)) => {
                let id = t.task_id.as_str().map(String::from).unwrap_or_else(|| t.task_id.to_string());
                let mode = self.mode().as_str();
                self.history.task(&id, &t.state, &t.title, mode, history::now());
                self.save_history();
                self.demo_progress(&id, &t.state);
                if let Some(state) = TaskState::parse(&t.state) {
                    self.flow.task(&id, state, t.outcome.as_deref());
                }
            }
            SessionEvent::Show(UiEvent::TaskInput(i)) => self.flow.input(&i.action, i.position),
            SessionEvent::Show(UiEvent::Error(e)) => self.flow.error(&e.message),
            SessionEvent::Show(UiEvent::Memory(m)) => self.memory = Some(m),
            SessionEvent::Show(UiEvent::Command { cmd_id, line, at }) => {
                self.history.command(&cmd_id, &line);
                self.started.insert(cmd_id, Instant::now());
                // Every action shows: where it lands, what it does.
                let doing = history::doing(&line);
                let mut b = self.buddy.borrow_mut();
                if let Some(text) = doing.filter(|_| b.confirm.is_none()) {
                    b.set(State::Working, Some(text));
                    // Only a real point on screen takes it out of its slot: a key
                    // or typing goes to the focused field's middle when that is
                    // known, and otherwise the cursor stays exactly where it is.
                    match at {
                        Some(p) => b.fly(p),
                        None => b.touch(),
                    }
                }
            }
            SessionEvent::Show(UiEvent::Typing) => self.buddy.borrow_mut().typed(),
            SessionEvent::Show(UiEvent::Guide(m)) => {
                let mut b = self.buddy.borrow_mut();
                if m.kind == GuideKind::Clear {
                    b.clear_marks();
                } else {
                    let rect = m.rect.unwrap_or([0.0; 4]);
                    let at = m.point.unwrap_or((rect[0] + rect[2] / 2.0, rect[1] + rect[3] / 2.0));
                    let kind = match m.kind {
                        GuideKind::Circle => "circle",
                        GuideKind::Arrow => "arrow",
                        GuideKind::Highlight => "highlight",
                        _ => "point",
                    };
                    let until = b.time + crate::model::buddy::GUIDE_SECONDS;
                    b.point(at, Some(Mark { kind, rect, label: m.label, until }));
                }
            }
            SessionEvent::Show(UiEvent::Transcript(t)) => {
                let mut b = self.buddy.borrow_mut();
                if t.role == "user" {
                    b.transcript(&t.text);
                } else {
                    b.say(&t.text);
                }
            }
            SessionEvent::Show(UiEvent::Escape) => {
                self.buddy.borrow_mut().clear_marks();
                if let Some(s) = &self.speech {
                    s.stop();
                }
            }
            SessionEvent::Result(r) => {
                let ms = self.started.remove(&r.cmd_id).map(|t| t.elapsed().as_secs_f64() * 1000.0);
                self.history.result(&r.cmd_id, r.ok, ms);
            }
            SessionEvent::Paused => self.buddy.borrow_mut().set(State::Paused, None),
            SessionEvent::Stopped { .. } => {
                self.flow.stopped();
                self.buddy.borrow_mut().set(State::Idle, Some(String::new()));
                self.history.stop_active(history::now());
                self.save_history();
            }
            SessionEvent::Confirm(r) => {
                let secs = if r.countdown_s > 0.0 { r.countdown_s } else { self.settings.countdown as f64 };
                self.buddy.borrow_mut().request_confirm(&r.confirm_id, &r.summary, secs);
            }
            SessionEvent::Note(n) => eprintln!("rustfall: {n}"),
            SessionEvent::Error(e) => self.fail(e),
            SessionEvent::Ended => {
                self.session = None;
                self.flow.stopped();
                if matches!(self.buddy.borrow().state, State::Thinking | State::Working) {
                    self.buddy.borrow_mut().set(State::Idle, Some(String::new()));
                }
                if self.status == Status::Connected || self.status == Status::Connecting {
                    self.status = Status::Off;
                }
            }
            _ => {}
        }
    }

    fn demo_progress(&mut self, id: &str, state: &str) {
        if self.demo != Demo::Running {
            return;
        }
        let task = self.demo_task.get_or_insert_with(|| id.to_string()).clone();
        if task != id || !matches!(state, "done" | "stopped") {
            return;
        }
        let planned = self.history.tasks.iter().find(|t| t.id == id).map_or(0, |t| t.steps.len());
        self.demo = if state == "done" {
            Demo::Done { planned, said: self.demo_said.clone() }
        } else {
            Demo::Failed("The dry run stopped before it finished.".into())
        };
        self.forced_dry_run = false;
        self.close_session(); // the next request uses the mode the user picked
    }

    // ------------------------------------------------------------ web UI

    pub fn state_json(&self) -> Value {
        let s = &self.settings;
        let now = history::now();
        let (status, color) = match &self.status {
            Status::Off => ("Not connected".to_string(), "ink3"),
            Status::Connecting => ("Connecting".to_string(), "hold"),
            Status::Unreachable(_) => ("Not reachable".to_string(), "cutaway"),
            Status::Connected => {
                let b = self.buddy.borrow();
                if b.state == State::Idle { ("Ready".to_string(), "landed") } else { (b.state.word().to_string(), "canopy") }
            }
        };
        let p = brain_launch::provider(&s.provider);
        let perms = permissions::status();
        let task = |t: &history::TaskRecord| {
            json!({
                "id": t.id, "title": t.title, "state": t.state, "mode": t.mode,
                "started": t.started, "duration": t.duration(now),
                "durationText": history::format_duration(t.duration(now)),
                "steps": t.steps,
            })
        };
        let recipients = self.recipients();
        let demo = match &self.demo {
            Demo::Idle => json!({"state": "idle"}),
            Demo::Running => json!({"state": "running"}),
            Demo::Done { planned, said } => {
                json!({"state": "done", "planned": planned, "said": said})
            }
            Demo::Failed(w) => json!({"state": "failed", "why": w}),
        };
        json!({
            "settings": s,
            "status": status, "statusColor": color,
            "connected": self.status == Status::Connected,
            "unreachable": matches!(self.status, Status::Unreachable(_)),
            "brainNote": self.brain_note,
            "sending": disclosure::indicator(&recipients, self.buddy.borrow().state != State::Idle || self.listening),
            "disclosure": disclosure::first_run(&recipients),
            "listening": self.listening,
            "scripted": p.scripted(),
            "current": self.history.current().map(task),
            "tasks": self.history.tasks.iter().map(task).collect::<Vec<_>>(),
            "providers": brain_launch::PROVIDERS.iter().map(|p| json!({
                "name": p.name, "account": p.key_account, "model": p.default_model(), "models": p.models, "hint": p.key_hint,
            })).collect::<Vec<_>>(),
            "deciders": brain_launch::DECIDERS.iter().map(|(id, title, note)| json!({
                "id": id, "title": title, "note": note,
                "off": brain_launch::decider_unavailable(id, &s.provider, self.keychain.has("OPENAI_API_KEY")),
            })).collect::<Vec<_>>(),
            "keys": brain_launch::key_accounts().iter().map(|a| json!({"account": a, "saved": self.keychain.has(a)})).collect::<Vec<_>>(),
            "keyFailed": self.key_failed,
            "perms": {
                "screen": perms.screen_recording,
                "accessibility": perms.accessibility,
                "input": perms.listen_events,
                "microphone": match perms.microphone {
                    MicStatus::Authorized => "authorized",
                    MicStatus::Denied => "denied",
                    MicStatus::Restricted => "restricted",
                    MicStatus::NotDetermined => "notDetermined",
                },
            },
            "demo": demo,
            "memory": self.memory,
            "spec": brain_launch::spec(&s.provider, &s.model),
            "tolerances": PointerTolerance::ALL.iter().map(|t| json!({"id": t.as_str(), "title": t.title(), "note": t.note()})).collect::<Vec<_>>(),
            "talk": TALK_SHORTCUT,
            "version": VERSION,
        })
    }

    fn render_all(&mut self) {
        let json = self.state_json().to_string();
        let views: Vec<(String, Retained<WKWebView>)> = self.windows.iter().map(|(k, (_, w))| (k.clone(), w.clone())).collect();
        self.render_composer(None);
        for (name, w) in views {
            if self.rendered.get(&name) != Some(&json) {
                web::render(&w, &json);
                self.rendered.insert(name, json.clone());
            }
        }
    }

    /// An action from a web view (a JSON object with an `action`).
    pub fn action(&mut self, view: &str, msg: &Value) {
        self.dirty = true;
        if view == "composer" {
            // The composer may only do what its allowlist names.
            if let Some(cmd) = composer::parse(msg) {
                self.composer_action(cmd);
            }
            return;
        }
        let str_ = |k: &str| msg.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        match msg.get("action").and_then(Value::as_str).unwrap_or("") {
            "ready" => {
                self.rendered.remove(view);
            }
            "ask" => self.ask(&str_("text")),
            "stop" => self.stop(),
            "talk" => {
                if self.listening {
                    self.stop_listening()
                } else {
                    self.start_listening()
                }
            }
            "open" => self.show(&str_("view")),
            "close" => self.close(view),
            "quit" => self.quit = true,
            "retry" => self.connect(),
            "set" => self.set(&str_("key"), msg.get("value").cloned().unwrap_or(Value::Null)),
            "provider" => {
                let p = brain_launch::provider(&str_("name"));
                self.settings.provider = p.name.into();
                self.settings.model = p.default_model().into();
                self.save();
                self.brain_settings_changed();
            }
            "saveKey" => {
                let ok = self.keychain.save(str_("value").trim(), &str_("account"));
                self.key_failed = !ok;
                if ok {
                    self.brain_settings_changed();
                }
            }
            "permission" => request_permission(&str_("which")),
            "accept" => {
                let mut acc = self.settings.accepted_recipients.clone().unwrap_or_default();
                for r in self.recipients() {
                    if !acc.contains(&r) {
                        acc.push(r);
                    }
                }
                self.settings.accepted_recipients = Some(acc);
                self.save();
                if view == "disclosure" {
                    self.close("disclosure");
                }
                if !self.pending.is_empty() || self.demo == Demo::Running {
                    self.connect();
                }
            }
            "memoryGet" => {
                if let Some(s) = &self.session {
                    s.memory_get();
                }
            }
            "memorySet" => {
                let preferences = msg.get("preferences").and_then(|v| serde_json::from_value(v.clone()).ok());
                let app_notes = msg.get("app_notes").and_then(|v| serde_json::from_value(v.clone()).ok());
                if let Some(s) = &self.session
                    && (preferences.is_some() || app_notes.is_some())
                {
                    s.memory_set(MemorySet { preferences, app_notes });
                }
            }
            "memoryClear" => {
                if let Some(s) = &self.session {
                    s.memory_clear(MemoryClear { scope: Some("all".into()), app: None });
                }
            }
            "demo" => self.run_demo(msg.get("instant").and_then(Value::as_bool) == Some(true)),
            "finish" => {
                // Only the first finish reveals the composer (a second click
                // arrives after the window is gone).
                let first = self.windows.contains_key("onboarding");
                self.settings.onboarded = true;
                self.save();
                self.close("onboarding");
                // End idle: the say-hi step may have left the mic open or a
                // reply pending on a session about to be replaced.
                self.stop_listening();
                self.pending.clear();
                self.buddy.borrow_mut().set(State::Idle, Some(String::new()));
                if !self.launch.demo {
                    self.connect();
                }
                if first {
                    self.summon(); // empty: nothing is sent for the user
                }
            }
            "replay" => {
                self.set("mode", json!("dry-run"));
                self.ask(&str_("title"));
            }
            "copy" => {
                let pb = NSPasteboard::generalPasteboard();
                pb.clearContents();
                // SAFETY: a framework constant.
                pb.setString_forType(&NSString::from_str(&str_("text")), unsafe { NSPasteboardTypeString });
            }
            _ => {}
        }
    }

    fn composer_action(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::Ready => {
                if let Some(c) = &mut self.composer {
                    c.rendered.clear();
                }
            }
            Cmd::Ask(text) => {
                self.ask(&text);
                // The agent acts in the user's app: hand its keyboard back.
                if let Some(c) = &self.composer {
                    c.yield_focus();
                }
            }
            Cmd::Talk => {
                if self.listening {
                    self.stop_listening()
                } else {
                    self.start_listening()
                }
            }
            Cmd::Stop => self.stop(),
            Cmd::Continue => {
                // A run that ran out of time picks up where it was.
                if let Some(id) = self.flow.clear_ending().and_then(|e| e.task)
                    && let Some(s) = &self.session
                {
                    s.activate_task(&id);
                    self.buddy.borrow_mut().set(State::Thinking, None);
                }
            }
            Cmd::Retry => {
                self.flow.clear_ending();
                if let Some(text) = self.flow.last_request().map(String::from) {
                    self.ask(&text);
                }
            }
            Cmd::Hide => self.hide_composer(),
            Cmd::Pill(w) => {
                if let Some(c) = &mut self.composer {
                    c.set_pill_width(w);
                }
            }
        }
    }

    /// What the composer shows besides the draft.
    fn activity(&self) -> Activity {
        let b = self.buddy.borrow();
        let error = match (&self.status, b.state) {
            (_, State::Error) => Some(b.label.clone()),
            (Status::Unreachable(why), _) => Some(why.clone()),
            _ => None,
        };
        Activity {
            listening: self.listening,
            queued: !self.pending.is_empty(),
            connecting: self.status == Status::Connecting,
            working: (b.state == State::Working).then(|| b.label.clone()),
            phase: matches!(b.state, State::Thinking | State::Paused).then(|| b.state.word().to_string()),
            dry_run: self.mode() == Mode::DryRun,
            approval: b.confirm.as_ref().map(|c| c.summary.clone()),
            error,
            feedback: self.flow.feedback(),
            ending: self.flow.ending().cloned(),
            waiting: self.flow.queued(),
        }
    }

    /// Minimal state for the composer: no settings, keys or history.
    fn composer_state(&self) -> Value {
        let a = self.activity();
        let pill = a.pill().map(|p| {
            let act = match p.control {
                PillControl::Act(x) => Some(json!({"id": x.id(), "label": x.label()})),
                _ => None,
            };
            json!({"text": p.text, "notice": p.notice, "calm": p.calm, "end": p.control == PillControl::End, "act": act})
        });
        json!({
            "listening": a.listening,
            "busy": a.busy(),
            "queued": a.waiting,
            "reply": a.ending.as_ref().is_some_and(|e| e.wants_reply()),
            "pill": pill,
            "micOff": matches!(permissions::microphone(), MicStatus::Denied | MicStatus::Restricted),
            "glass": self.composer.as_ref().is_some_and(Composer::glass),
            // The overlay draws the cursor in the slot unless the buddy is off.
            "cursor": self.buddy.borrow().visible,
            // Out working: the slot folds away; it opens again as the cursor flies home.
            "away": self.slot_away,
            "hover": self.composer_hover,
            "talk": TALK_SHORTCUT,
        })
    }

    /// Patch the composer when its state changed; size it for the pill.
    fn render_composer(&mut self, extra: Option<(&str, Value)>) {
        let mut v = self.composer_state();
        let pill = !v["pill"].is_null();
        if let Some((k, x)) = extra {
            v[k] = x;
        }
        let json = v.to_string();
        if let Some(c) = &mut self.composer {
            c.set_pill(self.mtm, pill);
            if c.rendered != json {
                web::render(&c.web, &json);
                c.rendered = json;
            }
        }
    }

    /// Change one setting by its JSON name, with its side effects.
    fn set(&mut self, key: &str, value: Value) {
        let mut v = serde_json::to_value(&self.settings).unwrap_or(Value::Null);
        let old = v.get(key).cloned();
        if old.is_none() || old.as_ref() == Some(&value) {
            return;
        }
        v[key] = value;
        let Ok(new) = serde_json::from_value::<Settings>(v) else {
            return;
        };
        self.settings = new;
        if self.settings.mode == "drive" && !self.settings.drive_consent {
            self.settings.mode = "background".into();
        }
        self.save();
        match key {
            // A mode switch is a new session.
            "mode" | "drive_consent" | "confirm_risky" | "pointer_tolerance" | "brain_url" | "show_work" | "input_style"
            | "fast_mode" | "foreman" | "show_buddy" => {
                if self.session.is_some() {
                    self.close_session();
                }
                self.buddy.borrow_mut().visible = self.settings.show_buddy;
                self.buddy.borrow_mut().fast = self.settings.fast_mode;
            }
            "model" | "decider" => self.brain_settings_changed(),
            "let_model_see_rustfall" => self.overlay.set_visible_to_capture(self.settings.let_model_see_rustfall),
            "voice_on" | "voice_rate" => self.speech = speech::make(&self.speech_settings()),
            _ => {}
        }
    }
}

/// From any web view.
fn on_action(view: &str, json: &str) {
    if let Ok(v) = serde_json::from_str::<Value>(json) {
        with(|a| a.action(view, &v));
    }
}

/// History, Settings, Stop (while working) and Quit, at `at` in `view`.
/// Opened outside `with`: its items reach the app themselves.
fn pop_menu(target: &Delegate, at: NSPoint, view: &objc2_app_kit::NSView) {
    let mtm = target.mtm();
    let busy = with(|a| a.activity().busy()).unwrap_or(false);
    let menu = NSMenu::new(mtm);
    menu.setAutoenablesItems(false);
    for (title, action, on) in [
        ("History", sel!(menuHistory:), true),
        ("Settings…", sel!(menuSettings:), true),
        ("Stop", sel!(menuStop:), busy),
        ("Quit rustfall", sel!(menuQuit:), true),
    ] {
        if title == "Quit rustfall" || title == "Stop" {
            menu.addItem(&NSMenuItem::separatorItem(mtm));
        }
        // SAFETY: the delegate implements each selector and outlives the menu.
        let item = unsafe {
            let i = NSMenuItem::initWithTitle_action_keyEquivalent(
                NSMenuItem::alloc(mtm),
                &NSString::from_str(title),
                Some(action),
                ns_string!(""),
            );
            i.setTarget(Some(target));
            i
        };
        item.setEnabled(on);
        menu.addItem(&item);
    }
    menu.popUpMenuPositioningItem_atLocation_inView(None, at, Some(view));
}

/// Ask macOS first (an app appears under a privacy setting only after it
/// asked), then open the right System Settings pane.
fn request_permission(which: &str) {
    let p = match which {
        "microphone" => Permission::Microphone,
        "screen" => Permission::ScreenRecording,
        "accessibility" => Permission::Accessibility,
        _ => Permission::ListenEvents,
    };
    if p == Permission::Microphone && permissions::microphone() == MicStatus::NotDetermined {
        let done = RcBlock::new(|_ok: Bool| {});
        // SAFETY: a framework constant and a no-op completion block.
        unsafe {
            if let Some(t) = objc2_av_foundation::AVMediaTypeAudio {
                objc2_av_foundation::AVCaptureDevice::requestAccessForMediaType_completionHandler(t, &done);
            }
        }
        return;
    }
    let granted = permissions::status().granted(p);
    if !granted && p != Permission::Microphone {
        permissions::request(p);
    }
    if let Some(url) = NSURL::URLWithString(&NSString::from_str(p.settings_url())) {
        NSWorkspace::sharedWorkspace().openURL(&url);
    }
}

pub fn make_window(mtm: MainThreadMarker, size: (f64, f64), title: &str) -> Retained<NSWindow> {
    let frame = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(size.0, size.1));
    // SAFETY: a window we keep alive; not released on close.
    let w = unsafe {
        let w = NSWindow::initWithContentRect_styleMask_backing_defer(
            NSWindow::alloc(mtm),
            frame,
            NSWindowStyleMask::Titled
                | NSWindowStyleMask::Closable
                | NSWindowStyleMask::Miniaturizable
                | NSWindowStyleMask::FullSizeContentView,
            NSBackingStoreType::Buffered,
            false,
        );
        w.setReleasedWhenClosed(false);
        w
    };
    w.setTitle(&NSString::from_str(title));
    w.setTitlebarAppearsTransparent(true);
    w.setTitleVisibility(NSWindowTitleVisibility::Hidden);
    w
}

/// An accessory app shows no menu bar, but AppKit still finds Cmd+V, Cmd+C,
/// Cmd+A and Cmd+Z through the main menu; without one a key cannot be pasted.
fn install_menu(mtm: MainThreadMarker) {
    let item = |title: &str, action: objc2::runtime::Sel, key: &str| {
        // SAFETY: standard responder-chain selectors.
        unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                NSMenuItem::alloc(mtm),
                &NSString::from_str(title),
                Some(action),
                &NSString::from_str(key),
            )
        }
    };
    let main = NSMenu::new(mtm);
    let app_item = NSMenuItem::new(mtm);
    let app_menu = NSMenu::new(mtm);
    app_menu.addItem(&item("Quit rustfall", sel!(terminate:), "q"));
    app_item.setSubmenu(Some(&app_menu));
    main.addItem(&app_item);
    let edit_item = NSMenuItem::new(mtm);
    let edit = NSMenu::initWithTitle(NSMenu::alloc(mtm), ns_string!("Edit"));
    edit.addItem(&item("Undo", sel!(undo:), "z"));
    edit.addItem(&item("Redo", sel!(redo:), "Z"));
    edit.addItem(&item("Cut", sel!(cut:), "x"));
    edit.addItem(&item("Copy", sel!(copy:), "c"));
    edit.addItem(&item("Paste", sel!(paste:), "v"));
    edit.addItem(&item("Select All", sel!(selectAll:), "a"));
    edit_item.setSubmenu(Some(&edit));
    main.addItem(&edit_item);
    NSApplication::sharedApplication(mtm).setMainMenu(Some(&main));
}

/// Menu-bar icon: the Ember arrow outline as a template image, plus a canopy
/// dot while a task runs.
fn status_icon(running: bool) -> Retained<NSImage> {
    let block = RcBlock::new(move |_r: NSRect| -> Bool {
        let k = 14.0 / 30.0;
        let pt = |x: f64, y: f64| NSPoint::new(3.0 + x * k, 2.0 + y * k);
        let p = NSBezierPath::bezierPath();
        p.moveToPoint(pt(3.0, 3.0));
        for (x, y) in [(20.8, 15.9), (14.0, 16.6), (18.5, 25.1), (14.6, 27.0), (10.1, 18.4), (5.0, 23.4)] {
            p.lineToPoint(pt(x, y));
        }
        p.closePath();
        p.setLineWidth(1.4);
        NSColor::blackColor().setStroke();
        p.stroke();
        if running {
            overlay::hex(overlay::CANOPY, 1.0).setFill();
            NSBezierPath::bezierPathWithOvalInRect(NSRect::new(NSPoint::new(13.0, 13.0), NSSize::new(4.0, 4.0))).fill();
        }
        Bool::YES
    });
    let img = NSImage::imageWithSize_flipped_drawingHandler(NSSize::new(18.0, 18.0), true, &block);
    img.setTemplate(!running);
    img
}

impl App {
    /// `--shot`: sample tasks shaped like the design mock, never saved.
    pub fn sample(&mut self) {
        use crate::model::history::{Step, StepStatus, TaskRecord};
        let now = history::now();
        let step = |id: &str, line: &str, st: StepStatus, ms: Option<f64>| Step {
            id: id.into(),
            line: line.into(),
            text: history::words(line),
            status: st,
            ms,
        };
        let task = |id: &str, title: &str, state: &str, ago: f64, dur: f64, steps: Vec<Step>| TaskRecord {
            id: id.into(),
            title: title.into(),
            state: state.into(),
            started: now - ago,
            ended: (state != "active").then_some(now - ago + dur),
            mode: "background".into(),
            steps,
        };
        self.history.tasks = vec![
            task(
                "9",
                "Search for Jev",
                "active",
                6.0,
                0.0,
                vec![
                    step("c1", "click 712 116", StepStatus::Done, Some(1100.0)),
                    step("c2", "type \"Jev\"", StepStatus::Done, Some(800.0)),
                    step("c3", "click 852 116", StepStatus::Active, None),
                ],
            ),
            task(
                "8",
                "Search for Jev",
                "done",
                600.0,
                8.4,
                vec![
                    step("a1", "click 712 116", StepStatus::Done, Some(1200.0)),
                    step("a2", "type \"Jev\"", StepStatus::Done, Some(840.0)),
                    step("a3", "click 852 116", StepStatus::Done, Some(4100.0)),
                ],
            ),
            task("7", "Rename the Q4 deck in Finder", "done", 7200.0, 14.0, vec![]),
            task("6", "Find the Kitehouse invoice in Mail", "done", 14400.0, 22.0, vec![]),
            task("5", "Book Thursday 3 pm with Sam", "stopped", 90000.0, 9.0, vec![]),
        ];
        self.memory = Some(MemoryState {
            preferences: vec![
                "Use British English".into(),
                "Keep replies short".into(),
                "Never send an email without asking".into(),
            ],
            app_notes: [
                ("Mail".to_string(), vec!["Sign emails with Best, Sam".to_string()]),
                ("Finder".to_string(), vec!["Projects live in ~/Work".to_string(), "Shared files go in Shared".to_string()]),
            ]
            .into(),
            limits: Some(json!({"preferences_chars": 2000, "apps": 10, "app_lines": 5, "app_line_chars": 200})),
        });
        self.status = Status::Connected;
        self.settings.mode = "background".into();
        self.settings.provider = "OpenAI".into();
        self.settings.model = "gpt-6-luna".into();
        self.buddy.borrow_mut().set(State::Working, Some("Pressing Search".into()));
    }

    /// Show one window for a screenshot; returns its window number.
    pub fn shot_window(&mut self, name: &str) -> isize {
        if let Some(variant) = name.strip_prefix("composer") {
            return self.shot_composer(variant);
        }
        let view = name.split('-').next().unwrap_or(name).to_string();
        self.show(&view);
        let (w, _) = &self.windows[&view];
        w.setLevel(objc2_app_kit::NSFloatingWindowLevel);
        w.orderFrontRegardless();
        w.windowNumber()
    }

    /// The composer, with the cursor and the overlay: idle ("", the cursor in
    /// its slot), "-draft", "-thinking", "-pop-NN" and "-return-NN" (percent
    /// through the flight out of the slot or back), "-working" (out at its
    /// target), "-listening", and the coworker lines "-adding", "-queued",
    /// "-stuck", "-timeout", "-declined" and "-error".
    fn shot_composer(&mut self, variant: &str) -> isize {
        let mtm = self.mtm;
        self.listening = variant == "-listening"; // the look only: no microphone
        let c = Composer::new(mtm, on_action);
        c.set_visible_to_capture(true); // shot only: let screencapture see it
        self.composer = Some(c);
        let c = self.composer.as_mut().expect("just made");
        c.show_for_shot(mtm);
        let home = c.home(mtm);
        let f = c.frame();
        self.overlay.show(mtm);
        self.overlay.set_visible_to_capture(true);
        // The cursor: docked, then the variant's moment.
        let pointer = (0.0, 0.0);
        let step = |v: &str| v.rsplit('-').next().and_then(|p| p.parse::<f64>().ok());
        let tall = matches!(variant, "-working" | "-adding" | "-queued")
            || variant.starts_with("-pop-")
            || variant.starts_with("-return-");
        {
            let mut b = self.buddy.borrow_mut();
            b.visible = true;
            b.set(State::Idle, Some(String::new())); // sample() leaves it working
            b.set_home(home);
            b.advance(pointer, 2.0);
            let h = home.expect("the composer is up");
            let target = (h.mid_x + 70.0, h.bottom + 190.0);
            let fly_out = |b: &mut Buddy| {
                b.set_label("Working", Some("Pressing Search"));
                b.fly(target);
            };
            match variant {
                "-thinking" => {
                    b.set(State::Thinking, None);
                    self.shot_clock = Some(2.0 + 0.3);
                }
                "-working" | "-adding" | "-queued" => {
                    fly_out(&mut b);
                    b.advance(pointer, 2.7); // landed: the click's ripple has faded by 3.4
                    self.shot_clock = Some(3.4);
                }
                v if v.starts_with("-pop-") => {
                    b.set(State::Thinking, None);
                    b.advance(pointer, 2.0);
                    fly_out(&mut b);
                    let d = b.hop.map_or(0.4, |h| h.flight.duration);
                    self.shot_clock = Some(2.0 + d * step(v).unwrap_or(50.0) / 100.0);
                }
                v if v.starts_with("-return-") => {
                    fly_out(&mut b);
                    b.advance(pointer, 2.7);
                    b.set(State::Done, None);
                    b.advance(pointer, 3.8); // the end gap passed: the flight home begins
                    let d = b.hop.map_or(0.45, |h| h.flight.duration);
                    self.shot_clock = Some(3.8 + d * step(v).unwrap_or(50.0) / 100.0);
                }
                _ => self.shot_clock = Some(2.6),
            }
        }
        // The coworker lines.
        let ended = |flow: &mut Flow, outcome: &str| {
            flow.task("1", TaskState::Active, None);
            flow.task("1", TaskState::Stopped, Some(outcome));
        };
        match variant {
            "-adding" => {
                self.flow.task("1", TaskState::Active, None);
                self.flow.input("steered", None);
            }
            "-queued" => {
                self.flow.task("1", TaskState::Active, None);
                self.flow.task("2", TaskState::Queued, None);
                self.flow.task("3", TaskState::Queued, None);
                self.flow.input("queued", Some(2));
            }
            "-stuck" => ended(&mut self.flow, "stuck"),
            "-timeout" => ended(&mut self.flow, "timeout"),
            "-declined" => ended(&mut self.flow, "declined"),
            "-error" => {
                self.flow.task("1", TaskState::Active, None);
                self.flow.error("The model did not answer in time");
                self.flow.task("1", TaskState::Stopped, Some("error"));
            }
            _ => {}
        }
        self.render_composer(None);
        // Busy content behind the glass: dark on the left, light on the right.
        let size = (f.size.width + 80.0, if tall { 330.0 } else { 150.0 });
        let stage = make_window(mtm, size, "Stage");
        stage.setStyleMask(NSWindowStyleMask::Borderless);
        stage.setLevel(objc2_app_kit::NSFloatingWindowLevel);
        let web = web::html(mtm, size, SHOT_BACKDROP);
        stage.setContentView(Some(&web));
        stage.setFrameOrigin(NSPoint::new(f.origin.x - 40.0, f.origin.y + f.size.height + 16.0 - size.1));
        stage.orderFrontRegardless();
        let n = stage.windowNumber();
        self.windows.insert("stage".into(), (stage, web));
        n
    }

    pub fn shot_tick(&mut self, page: Option<usize>, name: &str) {
        let mut v = self.state_json();
        v["shotPage"] = json!(page);
        match name {
            "settings-models" => v["shotPane"] = json!("Models"),
            "settings-memory" => v["shotPane"] = json!("Memory"),
            _ => {}
        }
        if let Some(t) = self.shot_clock {
            self.buddy.borrow_mut().advance((0.0, 0.0), t);
            self.overlay.refresh((0.0, 0.0));
        }
        let json = v.to_string();
        for (_, w) in self.windows.values() {
            web::render(w, &json);
        }
        if self.composer.is_some() {
            let draft = (name == "composer-draft").then(|| ("shotDraft", json!("Rename the Q4 deck and move it to Shared")));
            self.render_composer(draft);
            if self.listening
                && let Some(c) = &self.composer
            {
                self.ticks += 1;
                let level = 0.3 + 0.15 * (self.ticks as f64 * 0.35).sin();
                c.eval(&format!("window.ff && ff.level({level:.3})"));
            }
        }
    }
}

/// What the composer shots sit on: text, photos and colour, dark and light.
const SHOT_BACKDROP: &str = r#"<!DOCTYPE html><html><body style="margin:0;height:100vh;display:flex;font:13px -apple-system,system-ui;overflow:hidden">
<div style="flex:1;background:linear-gradient(135deg,#0d1b2a,#1b263b 40%,#3a0ca3);color:#e8ecf4;padding:10px 14px;line-height:18px">
Quarterly review<br>Revenue up 12% on last year<br><b style="color:#ff9f1c">Action items</b><br>Ship the onboarding update<br>Draft the release notes<br>Book the offsite venue</div>
<div style="flex:1;background:repeating-linear-gradient(90deg,#fff 0 22px,#f1f3f7 22px 44px);color:#1c1f26;padding:10px 14px;line-height:18px">
<b>Inbox</b> · 24 unread<br>Invoice 1043 is ready<br><span style="background:#ffd166;padding:0 3px">Design sync</span> moved to 3 pm<br>Re: logo sizes for print<br><span style="color:#2a9d8f">Delivered</span> · Parcel 88-221</div>
</body></html>"#;

impl App {
    /// The overlay over a plain backdrop, in the Waiting state with a
    /// confirmation (the Ember cursor, its badge and the confirm pill).
    /// `launch`: percent through a Dock launch to draw instead (0-100).
    pub fn shot_overlay(&mut self, thinking: bool, launch: Option<(f64, bool)>) -> isize {
        let mtm = self.mtm;
        let w = make_window(mtm, (600.0, 360.0), "Overlay");
        w.setStyleMask(NSWindowStyleMask::Borderless);
        w.setBackgroundColor(Some(&overlay::hex(0xC9D3EA, 1.0)));
        w.center();
        w.orderFrontRegardless();
        self.overlay.show(mtm);
        self.overlay.set_visible_to_capture(true); // shot only: let screencapture see it
        let f = w.frame();
        let top = overlay::main_height(mtm) - (f.origin.y + f.size.height);
        let target = (f.origin.x + 316.0, top + 152.0);
        {
            let mut b = self.buddy.borrow_mut();
            b.tip = target;
            if let Some((pc, opening)) = launch {
                use crate::model::buddy::{FOLD_SECONDS, Launch};
                b.visible = false; // only the launch
                let (dock, composer) = ((f.origin.x + 300.0, top + 280.0), (f.origin.x + 470.0, top + 60.0));
                // The Dock end is where the real icon's tip would be (the stage's own square).
                let side = 96.0;
                let (tip, height) =
                    crate::model::dock_geom::tip_and_height([dock.0 - side / 2.0, dock.1 - side / 2.0, side, side]);
                if opening {
                    b.launch(tip, composer, (height, 22.0), true);
                    b.time = Launch::SECONDS * pc / 100.0;
                } else {
                    b.launch(composer, tip, (22.0, height), false);
                    b.time = FOLD_SECONDS + Launch::SECONDS * pc / 100.0;
                }
            } else if thinking {
                b.time = 0.3; // part way round the spinner
                b.set(State::Thinking, None);
                b.touch(); // stay on the stage, not by the real pointer
            } else {
                b.request_confirm("demo", "Press Search", 30.0);
            }
        }
        self.overlay.refresh((0.0, 0.0));
        let n = w.windowNumber();
        self.windows.insert("stage".into(), (w, web::make(mtm, "disclosure", (1.0, 1.0), on_action)));
        n
    }
}

impl App {
    /// Quartz `x,y,w,h` of the overlay shot's stage.
    pub fn stage_rect(&self) -> String {
        let Some((w, _)) = self.windows.get("stage") else {
            return String::new();
        };
        let f = w.frame();
        let top = overlay::main_height(self.mtm) - (f.origin.y + f.size.height);
        format!("{:.0},{:.0},{:.0},{:.0}", f.origin.x, top, f.size.width, f.size.height)
    }
}
