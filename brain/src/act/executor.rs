//! Executor: runs validated commands as OS input (live) or records them (dry-run).

use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::future::BoxFuture;

use crate::act::events::{HeldState, OsEvent, plan_events, release_all};
use crate::act::mapping::Mapping;
use crate::clock::SessionClock;
use crate::commands::{Command, ELEMENT_VERBS};
use crate::error::Result;
use crate::safety::killswitch::KillSwitch;
use crate::types::Frame;

pub const INPUT_VERBS: &[&str] = &["move", "click", "double", "drag", "scroll", "type", "press", "hold", "release", "wait"];

/// Posts OS events (live) or records them (dry-run).
pub trait InputBackend: Send {
    fn name(&self) -> &str;
    fn post(&mut self, ev: &OsEvent) -> Result<()>;
}

/// Records events instead of posting them. Injects nothing.
#[derive(Default, Clone)]
pub struct DryRunBackend {
    pub posted: Arc<Mutex<Vec<OsEvent>>>,
}

impl DryRunBackend {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn posted(&self) -> Vec<OsEvent> {
        self.posted.lock().unwrap().clone()
    }
}

impl InputBackend for DryRunBackend {
    fn name(&self) -> &str {
        "dry-run"
    }
    fn post(&mut self, ev: &OsEvent) -> Result<()> {
        self.posted.lock().unwrap().push(ev.clone());
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct ExecResult {
    pub command: Command,
    pub events: Vec<OsEvent>,
    /// session time the last OS event was posted
    pub posted_t: Option<f64>,
    pub injected: bool,
    pub error: Option<String>,
}

impl ExecResult {
    fn new(cmd: &Command) -> Self {
        ExecResult { command: cmd.clone(), events: vec![], posted_t: None, injected: false, error: None }
    }
}

/// Where the planner loop sends commands.
pub trait CommandSink: Send + Sync {
    fn held_describe(&self) -> String;
    fn killswitch(&self) -> Arc<KillSwitch>;
    /// Ok with `error` set for a refused or stopped command; Err when the OS
    /// backend failed (held input has been released by then).
    fn execute<'a>(&'a self, cmd: &'a Command, frame: Option<&'a Frame>) -> BoxFuture<'a, Result<ExecResult>>;
    fn release_all(&self) -> Vec<OsEvent>;
}

pub struct Executor {
    pub backend: Mutex<Box<dyn InputBackend>>,
    pub clock: SessionClock,
    pub killswitch: Arc<KillSwitch>,
    pub live: bool,
    pub held: Mutex<HeldState>,
}

impl Executor {
    pub fn new(backend: Box<dyn InputBackend>, clock: SessionClock, killswitch: Option<Arc<KillSwitch>>, live: bool) -> Self {
        Executor {
            backend: Mutex::new(backend),
            clock,
            killswitch: killswitch.unwrap_or_default(),
            live,
            held: Mutex::new(HeldState::default()),
        }
    }

    pub fn held(&self) -> HeldState {
        self.held.lock().unwrap().clone()
    }

    async fn post_events(&self, res: &mut ExecResult) -> Result<()> {
        let mut prev: Option<&'static str> = None;
        for ev in res.events.clone() {
            if self.killswitch.stopped() {
                res.error = Some("stopped by kill switch".into());
                break;
            }
            if ev.kind == "sleep" {
                // Wakes on Esc twice, so held input is released at once.
                if !self.killswitch.sleep(Duration::from_millis(ev.ms.max(0) as u64)).await {
                    res.error = Some("stopped by kill switch".into());
                    break;
                }
                continue;
            }
            if self.live && prev == Some("mouse_move") && ev.kind == "mouse_down" {
                self.killswitch.sleep(Duration::from_millis(15)).await; // let the target see hover
            }
            if self.killswitch.stopped() {
                res.error = Some("stopped by kill switch".into());
                break;
            }
            self.backend.lock().unwrap().post(&ev)?;
            let mut held = self.held.lock().unwrap();
            let key = ev.key.clone().unwrap_or_default();
            match ev.kind {
                "key_down" if !held.keys.contains(&key) => held.keys.push(key),
                "key_up" => held.keys.retain(|k| *k != key),
                "mouse_down" => held.button = Some(ev.button.clone()),
                "mouse_up" => held.button = None,
                _ => {}
            }
            prev = Some(ev.kind);
        }
        Ok(())
    }

    pub async fn run(&self, cmd: &Command, frame: Option<&Frame>) -> Result<ExecResult> {
        let mut res = ExecResult::new(cmd);
        if ELEMENT_VERBS.contains(&cmd.verb.as_str()) {
            // Only a client that sent the element table can act on its ids.
            res.error = Some("element commands need a client with an element table".into());
            return Ok(res);
        }
        if cmd.verb == "open" && self.live {
            // Opening apps, folders and web addresses is done by the rustfall app client.
            res.error = Some("open needs the rustfall app client".into());
            return Ok(res);
        }
        if !INPUT_VERBS.contains(&cmd.verb.as_str()) {
            res.posted_t = Some(self.clock.now());
            return Ok(res);
        }
        let mapping = frame.map(Mapping::for_frame);
        let mut held = self.held();
        match plan_events(cmd, mapping.as_ref(), &mut held) {
            Ok(evs) => res.events = evs,
            Err(e) => {
                res.error = Some(e.message);
                return Ok(res);
            }
        }
        if let Err(e) = self.post_events(&mut res).await {
            self.release_all_events();
            return Err(e);
        }
        if res.error.is_some() {
            self.release_all_events();
        }
        res.posted_t = Some(self.clock.now());
        res.injected = self.live && res.error.is_none();
        Ok(res)
    }

    fn release_all_events(&self) -> Vec<OsEvent> {
        let evs = release_all(&mut self.held.lock().unwrap());
        let mut b = self.backend.lock().unwrap();
        for ev in &evs {
            let _ = b.post(ev);
        }
        evs
    }
}

impl CommandSink for Executor {
    fn held_describe(&self) -> String {
        self.held.lock().unwrap().describe()
    }
    fn killswitch(&self) -> Arc<KillSwitch> {
        self.killswitch.clone()
    }
    fn execute<'a>(&'a self, cmd: &'a Command, frame: Option<&'a Frame>) -> BoxFuture<'a, Result<ExecResult>> {
        Box::pin(self.run(cmd, frame))
    }
    fn release_all(&self) -> Vec<OsEvent> {
        self.release_all_events()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::{LineOpts, parse_line};

    fn cmd(line: &str) -> Command {
        parse_line(line, LineOpts::default()).unwrap().command().unwrap().clone()
    }

    /// Esc twice during `wait` ends the wait at once and lets go of held keys.
    #[test]
    fn wait_wakes_on_the_kill_switch_and_releases_held_input() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let rec = DryRunBackend::new();
            let ks = Arc::new(KillSwitch::default());
            let ex = Executor::new(Box::new(rec.clone()), SessionClock::new(), Some(ks.clone()), false);
            assert!(ex.run(&cmd("hold shift"), None).await.unwrap().error.is_none());
            assert_eq!(ex.held().keys, ["shift"]);
            let start = std::time::Instant::now();
            let k2 = ks.clone();
            let wait = cmd("wait 5000");
            let (res, ()) = tokio::join!(ex.run(&wait, None), async move {
                tokio::time::sleep(Duration::from_millis(50)).await;
                k2.trigger("Esc pressed twice");
            });
            assert!(start.elapsed() < Duration::from_millis(500), "the wait ran on: {:?}", start.elapsed());
            assert_eq!(res.unwrap().error.as_deref(), Some("stopped by kill switch"));
            assert!(ex.held().keys.is_empty());
            let last = rec.posted().last().cloned().unwrap();
            assert_eq!((last.kind, last.key.as_deref()), ("key_up", Some("shift")));
        });
    }
}
