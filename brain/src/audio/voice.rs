//! Voice pipeline: audio chunks -> VAD -> partial + final STT ->
//! `addressed_to_agent` decision -> utterance callbacks.
//!
//! Acting before the utterance ends: while speech is ongoing the audio so far
//! is transcribed every `partial_every_s`. As soon as a partial is judged
//! addressed to the agent with p >= `act_threshold`, `on_intent(partial)`
//! fires and the brain can start. The final transcript is delivered later
//! through `on_final` so the brain can correct course.

use std::future::Future;
use std::pin::{Pin, pin};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use futures_util::future::BoxFuture;

use super::sources::{CHUNK_MS, ChunkStream, mic_chunks, wav_chunks};
use super::stt::{Stt, make_stt};
use super::vad::{EnergyVad, VadKind};
use crate::brain::PrintFn;
use crate::config::Config;
use crate::decide::base::{DecideInput, Decider, Kind, Question, addressed_to_agent};
use crate::error::{Error, Result};
use crate::pyfmt::py_repr;

pub fn intent_complete() -> Question {
    Question {
        name: "intent_complete".into(),
        kind: Kind::Predicate,
        instructions: "This is a partial live transcript; the speaker may still be talking. Does it already contain a \
                       complete, actionable request (what to do and on what), so an assistant could start acting now \
                       without waiting for the rest?"
            .into(),
        options: None,
        levels: None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VoiceKind {
    Partial,
    Intent,
    Final,
    Ignored,
}

impl VoiceKind {
    pub fn as_str(self) -> &'static str {
        match self {
            VoiceKind::Partial => "partial",
            VoiceKind::Intent => "intent",
            VoiceKind::Final => "final",
            VoiceKind::Ignored => "ignored",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct VoiceEvent {
    pub kind: VoiceKind,
    pub text: String,
    /// seconds since pipeline start
    pub t: f64,
    pub probability: Option<f64>,
    pub stt_ms: f64,
    pub decide_ms: f64,
}

impl VoiceEvent {
    fn new(kind: VoiceKind, text: String, t: f64) -> Self {
        VoiceEvent {
            kind,
            text,
            t,
            probability: None,
            stt_ms: 0.0,
            decide_ms: 0.0,
        }
    }
}

/// An utterance callback. `sync_callback` wraps a plain closure.
pub type TextCallback = Arc<dyn Fn(String) -> BoxFuture<'static, ()> + Send + Sync>;

pub fn sync_callback(f: impl Fn(&str) + Send + Sync + 'static) -> TextCallback {
    Arc::new(move |text: String| {
        f(&text);
        Box::pin(async {})
    })
}

type Pending<'a> = Pin<Box<dyn Future<Output = ()> + Send + 'a>>;

fn ms_since(t0: Instant) -> f64 {
    t0.elapsed().as_secs_f64() * 1000.0
}

pub struct VoicePipeline {
    pub stt: Arc<dyn Stt>,
    pub decider: Option<Arc<dyn Decider>>,
    pub partial_every_s: f64,
    pub act_threshold: f64,
    pub min_words_for_intent: usize,
    pub on_intent: Option<TextCallback>,
    pub on_final: Option<TextCallback>,
    events: Mutex<Vec<VoiceEvent>>,
    fired: AtomicBool,
}

impl VoicePipeline {
    pub fn new(stt: Arc<dyn Stt>, decider: Option<Arc<dyn Decider>>) -> Self {
        VoicePipeline {
            stt,
            decider,
            partial_every_s: 1.0,
            act_threshold: 0.7,
            min_words_for_intent: 4,
            on_intent: None,
            on_final: None,
            events: Mutex::new(Vec::new()),
            fired: AtomicBool::new(false),
        }
    }

    pub fn events(&self) -> Vec<VoiceEvent> {
        self.events.lock().unwrap().clone()
    }

    fn push(&self, ev: VoiceEvent) {
        self.events.lock().unwrap().push(ev);
    }

    /// P(addressed to agent). For partials, `intent_complete` is asked in the
    /// same call and the smaller probability wins, so the agent only acts
    /// early once the request itself is already clear.
    async fn addressed(&self, text: &str, partial: bool) -> (Option<f64>, f64) {
        let Some(decider) = &self.decider else {
            return (Some(1.0), 0.0);
        };
        let mut questions = vec![addressed_to_agent()];
        if partial {
            questions.push(intent_complete());
        }
        let t0 = Instant::now();
        let answers = tokio::time::timeout(
            Duration::from_secs(5),
            decider.decide(&questions, DecideInput::text(text)),
        )
        .await;
        let p = match answers {
            Ok(Ok(answers)) => answers
                .iter()
                .filter_map(|a| a.probability)
                .reduce(f64::min),
            _ => None,
        };
        (p, ms_since(t0))
    }

    async fn emit(cb: &Option<TextCallback>, text: &str) {
        if let Some(cb) = cb {
            cb(text.to_string()).await;
        }
    }

    async fn partial(&self, pcm: Vec<u8>, rate: u32, start: Instant, pending_fired: &AtomicBool) {
        let t0 = Instant::now();
        let Ok(text) = self.stt.transcribe(&pcm, rate).await else {
            return;
        };
        let stt_ms = ms_since(t0);
        self.push(VoiceEvent {
            stt_ms,
            ..VoiceEvent::new(
                VoiceKind::Partial,
                text.clone(),
                start.elapsed().as_secs_f64(),
            )
        });
        if self.fired.load(Ordering::SeqCst)
            || text.split_whitespace().count() < self.min_words_for_intent
        {
            return;
        }
        let (p, dms) = self.addressed(&text, true).await;
        if let Some(p) = p {
            if p >= self.act_threshold && !self.fired.load(Ordering::SeqCst) {
                self.fired.store(true, Ordering::SeqCst);
                pending_fired.store(true, Ordering::SeqCst);
                self.push(VoiceEvent {
                    kind: VoiceKind::Intent,
                    text: text.clone(),
                    t: start.elapsed().as_secs_f64(),
                    probability: Some(p),
                    stt_ms,
                    decide_ms: dms,
                });
                Self::emit(&self.on_intent, &text).await;
            }
        }
    }

    async fn finish(
        &self,
        pcm: Vec<u8>,
        rate: u32,
        start: Instant,
        pending: &mut Option<Pending<'_>>,
        pending_fired: &AtomicBool,
    ) {
        // Stop unpublished partials. An intent callback that already started
        // may need the final transcript before it can return, so it keeps
        // running alongside the final transcription.
        if !pending_fired.load(Ordering::SeqCst) {
            *pending = None;
        }
        let mut fin = pin!(self.final_(pcm, rate, start));
        let pending_first = match pending.as_mut() {
            Some(p) => tokio::select! {
                _ = &mut fin => false,
                _ = p => true,
            },
            None => {
                (&mut fin).await;
                false
            }
        };
        if pending_first {
            *pending = None;
            fin.await;
        }
        self.fired.store(false, Ordering::SeqCst);
    }

    async fn final_(&self, pcm: Vec<u8>, rate: u32, start: Instant) {
        let t0 = Instant::now();
        let text = match self.stt.transcribe(&pcm, rate).await {
            Ok(t) => t,
            Err(e) => {
                self.push(VoiceEvent::new(
                    VoiceKind::Ignored,
                    format!("stt failed: {e}"),
                    start.elapsed().as_secs_f64(),
                ));
                return;
            }
        };
        let stt_ms = ms_since(t0);
        if text.is_empty() {
            return;
        }
        let fired = self.fired.load(Ordering::SeqCst);
        let (p, dms) = if fired {
            (Some(1.0), 0.0)
        } else {
            self.addressed(&text, false).await
        };
        // p is None only when a configured decider failed or gave no answer:
        // fail closed, so speech nobody judged as addressed never starts a task.
        let kind = if p.is_some_and(|p| p >= 0.5) {
            VoiceKind::Final
        } else {
            VoiceKind::Ignored
        };
        self.push(VoiceEvent {
            kind,
            text: text.clone(),
            t: start.elapsed().as_secs_f64(),
            probability: p,
            stt_ms,
            decide_ms: dms,
        });
        if kind == VoiceKind::Final {
            if !self.fired.load(Ordering::SeqCst) {
                self.fired.store(true, Ordering::SeqCst);
                Self::emit(&self.on_intent, &text).await;
            }
            Self::emit(&self.on_final, &text).await;
        }
    }

    /// Run until the source ends. A source error cancels any pending partial
    /// and is returned.
    pub async fn run(&self, mut chunks: ChunkStream) -> Result<Vec<VoiceEvent>> {
        let start = Instant::now();
        let mut vad: Option<EnergyVad> = None;
        let mut last_partial = Instant::now();
        self.fired.store(false, Ordering::SeqCst);
        let pending_fired = AtomicBool::new(false);
        let mut pending: Option<Pending<'_>> = None;
        let mut rate = 16_000;
        loop {
            let next = match pending.as_mut() {
                Some(p) => tokio::select! {
                    _ = p => None,
                    c = chunks.next() => Some(c),
                },
                None => Some(chunks.next().await),
            };
            let chunk = match next {
                None => {
                    pending = None; // the partial finished
                    continue;
                }
                Some(None) => break,
                Some(Some(c)) => c?,
            };
            let (pcm, r) = chunk;
            rate = r;
            let v = vad.get_or_insert_with(|| EnergyVad::new(r));
            for ev in v.feed(&pcm) {
                match ev.kind {
                    VadKind::Start => {
                        last_partial = Instant::now();
                        self.fired.store(false, Ordering::SeqCst);
                    }
                    VadKind::Speech => {
                        if last_partial.elapsed().as_secs_f64() >= self.partial_every_s
                            && pending.is_none()
                        {
                            last_partial = Instant::now();
                            pending_fired.store(false, Ordering::SeqCst);
                            pending =
                                Some(Box::pin(self.partial(ev.pcm, r, start, &pending_fired)));
                        }
                    }
                    VadKind::End => {
                        self.finish(ev.pcm, r, start, &mut pending, &pending_fired)
                            .await
                    }
                }
            }
        }
        if let Some(v) = vad.as_mut() {
            for ev in v.flush() {
                self.finish(ev.pcm, rate, start, &mut pending, &pending_fired)
                    .await;
            }
        }
        if let Some(p) = pending.take() {
            p.await;
        }
        Ok(self.events())
    }
}

/// Where the CLI voice path delivers utterances (the brain).
pub trait VoiceSink: Send + Sync {
    /// The task came from a partial transcript (the final one may refine it).
    fn task_from_partial(&self);
    fn add_utterance(&self, text: &str);
}

impl VoiceSink for crate::brain::Brain {
    fn task_from_partial(&self) {
        self.set_task_from_partial(true);
    }
    fn add_utterance(&self, text: &str) {
        crate::brain::Brain::add_utterance(self, text);
    }
}

/// The running voice pipeline; dropping it stops the audio worker.
#[derive(Debug)]
pub struct VoiceWorker(tokio::task::JoinHandle<()>);

impl VoiceWorker {
    pub fn stop(&self) {
        self.0.abort();
    }
    pub fn is_finished(&self) -> bool {
        self.0.is_finished()
    }
}

impl Drop for VoiceWorker {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Start the voice pipeline on a WAV file (`voice_file`) or the microphone;
/// return the first utterance addressed to the agent (possibly a partial,
/// before the user finished speaking), or None when the audio ended without
/// one. A source that fails before that returns its error.
pub async fn start_voice(
    voice_file: Option<&str>,
    cfg: &Config,
    decider: Option<Arc<dyn Decider>>,
    sink: Arc<dyn VoiceSink>,
    out: PrintFn,
) -> Result<(Option<String>, VoiceWorker)> {
    let stt = make_stt(&cfg.stt, cfg)?;
    let (source, label) = match voice_file {
        Some(f) => (wav_chunks(f, true, CHUNK_MS), format!("file {f}")),
        None => (mic_chunks(16_000, CHUNK_MS), "microphone".to_string()),
    };
    start_voice_with(source, &label, stt, decider, cfg.partial_every_s, sink, out).await
}

/// `start_voice` with an explicit audio source.
pub async fn start_voice_with(
    source: ChunkStream,
    label: &str,
    stt: Arc<dyn Stt>,
    decider: Option<Arc<dyn Decider>>,
    partial_every_s: f64,
    sink: Arc<dyn VoiceSink>,
    out: PrintFn,
) -> Result<(Option<String>, VoiceWorker)> {
    type FirstTx = Arc<Mutex<Option<tokio::sync::oneshot::Sender<Result<Option<String>>>>>>;
    let (tx, rx) = tokio::sync::oneshot::channel();
    let first: FirstTx = Arc::new(Mutex::new(Some(tx)));
    let mut pipe = VoicePipeline::new(stt.clone(), decider);
    pipe.partial_every_s = partial_every_s;
    {
        let (out, sink, first) = (out.clone(), sink.clone(), first.clone());
        pipe.on_intent = Some(sync_callback(move |text| {
            out(&format!("voice intent: {}", py_repr(text)));
            sink.task_from_partial();
            if let Some(tx) = first.lock().unwrap().take() {
                let _ = tx.send(Ok(Some(text.to_string())));
            }
        }));
    }
    {
        let (out, sink) = (out.clone(), sink.clone());
        pipe.on_final = Some(sync_callback(move |text| {
            out(&format!("voice final: {}", py_repr(text)));
            sink.add_utterance(text);
        }));
    }
    out(&format!("voice: {label} -> VAD -> {}", stt.name()));
    let worker = VoiceWorker(tokio::spawn(async move {
        let res = pipe.run(source).await;
        let tx = first.lock().unwrap().take();
        match (res, tx) {
            (Err(e), Some(tx)) => {
                let _ = tx.send(Err(e));
            }
            (Err(e), None) => out(&format!("voice input stopped: {e}")),
            (Ok(_), Some(tx)) => {
                let _ = tx.send(Ok(None));
            }
            (Ok(_), None) => {}
        }
    }));
    match rx.await {
        Ok(Ok(text)) => Ok((text, worker)),
        Ok(Err(e)) => Err(e),
        Err(_) => Err(Error::runtime("the voice pipeline stopped")),
    }
}
