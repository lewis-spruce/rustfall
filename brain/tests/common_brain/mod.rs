//! Shared helpers for the planner-loop tests: a Brain on a fake provider,
//! a scripted decider, one frame in the ring and a recording dry-run backend.
#![allow(dead_code)]

use std::sync::{Arc, Mutex};

use rustfall_brain::act::events::OsEvent;
use rustfall_brain::act::executor::{CommandSink, DryRunBackend, Executor};
use rustfall_brain::brain::{Brain, BrainConfig};
use rustfall_brain::capture::ring::{FrameRing, FrameSource};
use rustfall_brain::clock::SessionClock;
use rustfall_brain::decide::base::Decider;
use rustfall_brain::decide::fake::FakeDecider;
use rustfall_brain::point::Pointer;
use rustfall_brain::providers::base::TimingCell;
use rustfall_brain::providers::fake::{FakeCall, FakeProvider};
use rustfall_brain::safety::gate::SafetyGate;
use rustfall_brain::safety::killswitch::KillSwitch;
use rustfall_brain::types::{DisplayGeometry, Frame};
use serde_json::json;

pub fn display() -> DisplayGeometry {
    DisplayGeometry::new(1, 0.0, 0.0, 1512.0, 982.0, 2.0)
}

pub struct Harness {
    pub brain: Brain,
    pub calls: Arc<Mutex<Vec<FakeCall>>>,
    pub timing: TimingCell,
    pub backend: DryRunBackend,
    pub executor: Arc<Executor>,
    pub killswitch: Arc<KillSwitch>,
    pub fake: Option<Arc<FakeDecider>>,
    pub clock: SessionClock,
    pub ring: Arc<FrameRing>,
}

impl Harness {
    pub fn posted(&self) -> Vec<OsEvent> {
        self.backend.posted()
    }
    pub fn kinds(&self) -> Vec<&'static str> {
        self.posted().iter().map(|e| e.kind).collect()
    }
    pub fn clicks(&self) -> usize {
        self.kinds().iter().filter(|k| **k == "mouse_down").count()
    }
    /// The user message (context) of the n-th provider call.
    pub fn context(&self, n: usize) -> String {
        self.calls.lock().unwrap()[n].messages[1].content.clone()
    }
    pub fn system(&self, n: usize) -> String {
        self.calls.lock().unwrap()[n].messages[0].content.clone()
    }
    pub fn n_calls(&self) -> usize {
        self.calls.lock().unwrap().len()
    }
}

pub fn default_decider() -> FakeDecider {
    FakeDecider::with(&[("risk", json!(0)), ("step_done", json!(0.9))])
}

pub struct Opts {
    pub decider: Option<Arc<dyn Decider>>,
    pub fake: Option<Arc<FakeDecider>>,
    pub delay: f64,
    pub chunk: usize,
    pub cfg: BrainConfig,
    pub frame: Frame,
    pub pointer: Option<Arc<dyn Pointer>>,
    pub gate: Box<dyn FnOnce(&mut SafetyGate)>,
}

impl Default for Opts {
    fn default() -> Self {
        Opts {
            decider: None,
            fake: None,
            delay: 0.0,
            chunk: 5,
            cfg: BrainConfig { max_turns: 3, ..BrainConfig::default() },
            frame: Frame::new(b"\xff\xd8jpeg".to_vec(), 1280, 831, 0.0).with_display(display()),
            pointer: None,
            gate: Box::new(|_| {}),
        }
    }
}

impl Opts {
    pub fn fake(mut self, d: FakeDecider) -> Self {
        let d = Arc::new(d);
        self.fake = Some(d.clone());
        self.decider = Some(d);
        self
    }
}

/// `make(script, decider, delay, **cfg)` of the Python tests.
pub fn make(scripts: &[&str], mut o: Opts) -> Harness {
    let clock = SessionClock::new();
    let ring = Arc::new(FrameRing::default());
    let mut frame = o.frame.clone();
    frame.t = clock.now();
    ring.push(frame);
    let backend = DryRunBackend::new();
    let ks = Arc::new(KillSwitch::default());
    let mut provider = FakeProvider::new("scripted", Some(scripts.iter().map(|s| s.to_string()).collect()));
    provider.chunk = o.chunk;
    provider.delay_s = o.delay;
    let (calls, timing) = (provider.calls.clone(), provider.timing.clone());
    if o.decider.is_none() {
        o = o.fake(default_decider());
    }
    let decider = o.decider.clone().unwrap();
    let executor = Arc::new(Executor::new(Box::new(backend.clone()), clock, Some(ks.clone()), false));
    let mut gate = SafetyGate::new(Some(decider.clone()));
    (o.gate)(&mut gate);
    let frames: Arc<dyn FrameSource> = ring.clone();
    let sink: Arc<dyn CommandSink> = executor.clone();
    let mut brain = Brain::new(Arc::new(provider), Some(decider), frames, sink, Arc::new(gate), clock, o.cfg).expect("brain");
    brain.killswitch = ks.clone();
    brain.print = Arc::new(|_m: &str| {});
    brain.pointer = o.pointer;
    Harness { brain, calls, timing, backend, executor, killswitch: ks, fake: o.fake, clock, ring }
}
