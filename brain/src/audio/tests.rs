//! Ports of test_audio_cli.py, test_voice_startup.py, test_wav_truncation.py
//! and test_stale_voice.py. No microphone and no paid API: WAV files in a
//! temp folder, fake STT and deciders, and a mock HTTP transport.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::future::BoxFuture;
use serde_json::json;

use super::sources::{ChunkStream, MIC_UNAVAILABLE, resample};
use super::stt::make_stt_with;
use super::vad::VadKind;
use super::voice::{VoiceKind, VoiceSink, start_voice, start_voice_with, sync_callback};
use super::*;
use crate::brain::PrintFn;
use crate::config::Config;
use crate::decide::base::{Answer, DecideInput, Decider, Question};
use crate::decide::fake::FakeDecider;
use crate::env::MapEnv;
use crate::error::{Error, Result};
use crate::providers::http::MockTransport;

const RATE: u32 = 16_000;

fn tmpdir() -> PathBuf {
    let d = std::env::temp_dir().join(format!("ff-audio-{}", crate::telemetry::random_hex(8)));
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn tone(seconds: f64) -> Vec<u8> {
    let n = (RATE as f64 * seconds) as usize;
    (0..n)
        .flat_map(|i| {
            let v = (8000.0 * (2.0 * std::f64::consts::PI * 220.0 * i as f64 / RATE as f64).sin())
                as i16;
            v.to_le_bytes()
        })
        .collect()
}

fn silence(seconds: f64) -> Vec<u8> {
    vec![0; 2 * (RATE as f64 * seconds) as usize]
}

fn cat(parts: &[Vec<u8>]) -> Vec<u8> {
    parts.concat()
}

fn rt() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

fn fake(pairs: &[(&str, f64)]) -> Arc<dyn Decider> {
    Arc::new(FakeDecider::with(
        &pairs
            .iter()
            .map(|(k, v)| (*k, json!(v)))
            .collect::<Vec<_>>(),
    ))
}

fn collector() -> (Arc<Mutex<Vec<String>>>, voice::TextCallback) {
    let v = Arc::new(Mutex::new(Vec::new()));
    let v2 = v.clone();
    (
        v,
        sync_callback(move |t| v2.lock().unwrap().push(t.to_string())),
    )
}

fn kinds(events: &[VoiceEvent]) -> Vec<&'static str> {
    events.iter().map(|e| e.kind.as_str()).collect()
}

// ---- test_audio_cli.py

#[test]
fn vad_finds_one_utterance() {
    let mut vad = EnergyVad::new(RATE);
    let pcm = cat(&[silence(0.5), tone(1.0), silence(1.0)]);
    let step = (RATE * 30 / 1000 * 2) as usize;
    let events: Vec<_> = pcm.chunks(step).flat_map(|c| vad.feed(c)).collect();
    let k: Vec<_> = events
        .iter()
        .filter(|e| e.kind != VadKind::Speech)
        .map(|e| e.kind.as_str())
        .collect();
    assert_eq!(k, ["start", "end"]);
    let end = events.iter().find(|e| e.kind == VadKind::End).unwrap();
    let secs = end.pcm.len() as f64 / 2.0 / RATE as f64;
    assert!(0.9 < secs && secs < 2.0, "{secs}");
}

#[test]
fn vad_wav_hangover_uses_actual_samples() {
    let rate = 22050u32;
    let chunk = (rate * 30 / 1000) as usize; // 661 samples, slightly less than 30 ms
    let path = tmpdir().join("speech.wav");
    let mut pcm = [0x00u8, 0x20].repeat(4 * chunk);
    pcm.extend(vec![0u8; 2 * 17 * chunk]);
    write_wav(&path, &pcm, rate).unwrap();
    let mut vad = EnergyVad::new(rate);
    let events = rt().block_on(async {
        use futures_util::StreamExt;
        let mut out = Vec::new();
        let mut s = wav_chunks(&path, false, 30);
        while let Some(c) = s.next().await {
            let (pcm, _) = c.unwrap();
            out.extend(
                vad.feed(&pcm)
                    .into_iter()
                    .filter(|e| e.kind != VadKind::Speech)
                    .map(|e| (e.kind.as_str(), e.t)),
            );
        }
        out
    });
    // Three chunks fall short of 90 ms, but 17 silent chunks exceed 500 ms.
    assert_eq!(
        events,
        [
            ("start", (4 * chunk) as f64 / rate as f64),
            ("end", (21 * chunk) as f64 / rate as f64)
        ]
    );
}

#[test]
fn vad_counts_partial_milliseconds_at_thresholds() {
    let mut vad = EnergyVad::new(44100);
    let voiced = [0x00u8, 0x20];
    assert!(vad.feed(&voiced.repeat(3968)).is_empty()); // one sample short of 90 ms
    let start = vad.feed(&voiced);
    assert_eq!(start.len(), 1);
    assert_eq!((start[0].kind, start[0].t), (VadKind::Start, 0.09));
    let speech = vad.feed(&vec![0; 2 * 22049]); // one sample short of 500 ms
    assert_eq!(speech.len(), 1);
    assert_eq!(speech[0].kind, VadKind::Speech);
    let last: Vec<_> = vad
        .feed(&[0, 0])
        .into_iter()
        .map(|e| (e.kind, e.t))
        .collect();
    assert_eq!(last, [(VadKind::Speech, 0.59), (VadKind::End, 0.59)]);
}

#[test]
fn vad_flush_timestamp_includes_idle_samples() {
    let mut vad = EnergyVad::new(RATE);
    for _ in 0..1000 {
        vad.feed(&[0u8; 2 * 17]);
    }
    vad.feed(&tone(0.09));
    let end = vad.flush();
    assert_eq!(end.len(), 1);
    assert_eq!(end[0].t, (17000.0 + 1440.0) / RATE as f64);
}

#[test]
fn wav_roundtrip_and_resample() {
    let path = tmpdir().join("a.wav");
    write_wav(&path, &tone(0.2), RATE).unwrap();
    let (pcm, rate) = read_wav(&path).unwrap();
    assert!(rate == RATE && pcm.len() == tone(0.2).len());
    assert!((resample(&pcm, RATE, 24000).len() as f64 / 2.0 - 0.2 * 24000.0).abs() <= 2.0);
}

#[test]
fn voice_pipeline_acts_before_utterance_ends() {
    let path = tmpdir().join("speech.wav");
    write_wav(&path, &cat(&[silence(0.3), tone(2.5), silence(0.8)]), RATE).unwrap();
    let (intents, on_intent) = collector();
    let (finals, on_final) = collector();
    let mut pipe = VoicePipeline::new(
        Arc::new(FakeStt::new("search for jev in the browser please")),
        Some(fake(&[
            ("addressed_to_agent", 0.95),
            ("intent_complete", 0.9),
        ])),
    );
    pipe.partial_every_s = 0.3;
    pipe.on_intent = Some(on_intent);
    pipe.on_final = Some(on_final);
    let events = rt()
        .block_on(pipe.run(wav_chunks(&path, true, 30)))
        .unwrap();
    let intent: Vec<_> = events
        .iter()
        .filter(|e| e.kind == VoiceKind::Intent)
        .collect();
    let fin: Vec<_> = events
        .iter()
        .filter(|e| e.kind == VoiceKind::Final)
        .collect();
    assert!(!intent.is_empty() && !fin.is_empty(), "{events:?}");
    assert!(intent[0].t < fin[0].t); // started acting before the final transcript
    let (intents, finals) = (
        intents.lock().unwrap().clone(),
        finals.lock().unwrap().clone(),
    );
    assert_ne!(intents[0], finals[0]); // the intent came from a partial
    assert_eq!(finals, ["search for jev in the browser please"]);
}

#[test]
fn voice_pipeline_ignores_background_talk() {
    let path = tmpdir().join("talk.wav");
    write_wav(&path, &cat(&[tone(0.8), silence(0.8)]), RATE).unwrap();
    let (intents, on_intent) = collector();
    let mut pipe = VoicePipeline::new(
        Arc::new(FakeStt::new("yeah see you tomorrow")),
        Some(fake(&[("addressed_to_agent", 0.1)])),
    );
    pipe.on_intent = Some(on_intent);
    let events = rt()
        .block_on(pipe.run(wav_chunks(&path, false, 30)))
        .unwrap();
    assert!(intents.lock().unwrap().is_empty());
    assert_eq!(kinds(&events).last(), Some(&"ignored"));
}

struct Broken;

impl Decider for Broken {
    fn name(&self) -> String {
        "broken".into()
    }
    fn decide<'a>(
        &'a self,
        _q: &'a [Question],
        _i: DecideInput,
    ) -> BoxFuture<'a, Result<Vec<Answer>>> {
        Box::pin(async { Err(Error::runtime("offline")) })
    }
}

#[test]
fn voice_pipeline_ignores_speech_when_the_decider_fails() {
    let path = tmpdir().join("talk.wav");
    write_wav(&path, &cat(&[tone(0.8), silence(0.8)]), RATE).unwrap();
    let (intents, on_intent) = collector();
    let (finals, on_final) = collector();
    let mut pipe = VoicePipeline::new(
        Arc::new(FakeStt::new("delete the folder")),
        Some(Arc::new(Broken)),
    );
    pipe.on_intent = Some(on_intent);
    pipe.on_final = Some(on_final);
    let events = rt()
        .block_on(pipe.run(wav_chunks(&path, false, 30)))
        .unwrap();
    assert!(intents.lock().unwrap().is_empty() && finals.lock().unwrap().is_empty());
    assert_eq!(kinds(&events).last(), Some(&"ignored"));
    // No decider configured still means every utterance is for the agent.
    let (finals, on_final) = collector();
    let mut pipe = VoicePipeline::new(Arc::new(FakeStt::new("open mail")), None);
    pipe.on_final = Some(on_final);
    rt().block_on(pipe.run(wav_chunks(&path, false, 30)))
        .unwrap();
    assert_eq!(*finals.lock().unwrap(), ["open mail"]);
}

#[test]
fn cli_parser_accepts_voice_flags() {
    use clap::Parser;
    let cli =
        crate::cli::Cli::try_parse_from(["rustfall", "run", "--text", "x", "--provider", "fake:s"])
            .unwrap();
    let Some(crate::cli::Cmd::Run(a)) = cli.cmd else {
        panic!()
    };
    assert!(!a.live && a.text.as_deref() == Some("x"));
    let cli = crate::cli::Cli::try_parse_from([
        "rustfall",
        "run",
        "--voice-file",
        "a.wav",
        "--stt",
        "fake:hi",
    ])
    .unwrap();
    let Some(crate::cli::Cmd::Run(a)) = cli.cmd else {
        panic!()
    };
    assert_eq!(
        (a.voice_file.as_deref(), a.stt.as_deref(), a.voice),
        (Some("a.wav"), Some("fake:hi"), false)
    );
}

#[derive(Default)]
struct Sink {
    partial: AtomicBool,
    utterances: Mutex<Vec<String>>,
}

impl VoiceSink for Sink {
    fn task_from_partial(&self) {
        self.partial.store(true, Ordering::SeqCst);
    }
    fn add_utterance(&self, text: &str) {
        self.utterances.lock().unwrap().push(text.into());
    }
}

fn quiet() -> PrintFn {
    Arc::new(|_: &str| {})
}

fn fake_cfg(stt: &str) -> Config {
    let mut cfg = Config::with_env(MapEnv::new(&[]).arc());
    cfg.stt = stt.into();
    cfg.partial_every_s = 0.3;
    cfg
}

#[test]
fn voice_source_failure_is_reported_not_hung() {
    // The microphone source fails (no audio backend in this build): the wait
    // ends with its error instead of hanging. No real microphone is opened.
    let cfg = fake_cfg("fake:hi");
    let decider: Arc<dyn Decider> = Arc::new(FakeDecider::default());
    let res = rt().block_on(async {
        tokio::time::timeout(
            Duration::from_secs(2),
            start_voice(
                None,
                &cfg,
                Some(decider),
                Arc::new(Sink::default()),
                quiet(),
            ),
        )
        .await
        .expect("hung")
    });
    let err = res.expect_err("an error");
    assert!(err.message.contains(MIC_UNAVAILABLE), "{err:?}");
}

#[test]
fn voice_file_delivers_the_first_utterance_and_the_final() {
    let path = tmpdir().join("speech.wav");
    write_wav(&path, &cat(&[tone(0.5), silence(0.6)]), RATE).unwrap();
    let cfg = fake_cfg("fake:open mail");
    let sink = Arc::new(Sink::default());
    let lines = Arc::new(Mutex::new(Vec::new()));
    let l2 = lines.clone();
    let out: PrintFn = Arc::new(move |s: &str| l2.lock().unwrap().push(s.to_string()));
    let text = rt().block_on(async {
        let (text, worker) =
            start_voice(Some(path.to_str().unwrap()), &cfg, None, sink.clone(), out)
                .await
                .unwrap();
        while !worker.is_finished() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        text
    });
    // Short words: no early intent, so the final transcript is the task.
    assert_eq!(text.as_deref(), Some("open mail"));
    assert!(sink.partial.load(Ordering::SeqCst));
    assert_eq!(*sink.utterances.lock().unwrap(), ["open mail"]);
    let lines = lines.lock().unwrap();
    assert!(
        lines[0].starts_with("voice: file ") && lines[0].ends_with(" -> VAD -> fake"),
        "{lines:?}"
    );
    assert_eq!(
        lines[1..],
        ["voice intent: 'open mail'", "voice final: 'open mail'"]
    );
}

#[test]
fn gemini_stt_mocked() {
    let cfg = Config::with_env(MapEnv::new(&[("GEMINI_API_KEY", "test-key")]).arc());
    let mock = MockTransport::new(|_| {
        (
            200,
            br#"{"candidates": [{"content": {"parts": [{"text": "open settings"}]}}]}"#.to_vec(),
        )
    });
    let rec = make_stt_with("gemini:gemini-3.5-flash-lite", &cfg, Some(mock.clone())).unwrap();
    let text = rt().block_on(rec.transcribe(&tone(0.1), RATE)).unwrap();
    assert_eq!(text, "open settings");
    let seen = mock.seen();
    assert!(
        seen[0]
            .url
            .ends_with("/models/gemini-3.5-flash-lite:generateContent"),
        "{}",
        seen[0].url
    );
    assert_eq!(seen[0].header("x-goog-api-key"), Some("test-key"));
    assert_eq!(
        seen[0].json()["contents"][0]["parts"][0]["inline_data"]["mime_type"],
        "audio/wav"
    );
}

#[test]
fn openai_stt_sends_a_multipart_wav_and_scrubs_errors() {
    let cfg =
        Config::with_env(MapEnv::new(&[("OPENAI_API_KEY", "sk-test-0123456789abcdef0123")]).arc());
    let mock = MockTransport::new(|_| (200, br#"{"text": " hello there "}"#.to_vec()));
    let rec = make_stt_with("openai:gpt-4o-mini-transcribe", &cfg, Some(mock.clone())).unwrap();
    assert_eq!(rec.name(), "openai:gpt-4o-mini-transcribe");
    assert_eq!(
        rt().block_on(rec.transcribe(&tone(0.1), RATE)).unwrap(),
        "hello there"
    );
    let req = &mock.seen()[0];
    assert!(req.url.ends_with("/audio/transcriptions"));
    assert!(
        req.header("content-type")
            .unwrap()
            .starts_with("multipart/form-data; boundary=")
    );
    let body = String::from_utf8_lossy(&req.body);
    assert!(
        body.contains("name=\"model\"\r\n\r\ngpt-4o-mini-transcribe\r\n")
            && body.contains("filename=\"audio.wav\"")
    );
    assert!(body.contains("RIFF") && body.contains("WAVEfmt "));
    let no_key = make_stt_with(
        "groq:whisper",
        &Config::with_env(MapEnv::new(&[]).arc()),
        Some(mock),
    )
    .unwrap();
    let err = rt()
        .block_on(no_key.transcribe(&tone(0.1), RATE))
        .unwrap_err();
    assert_eq!(err.message, "no API key for STT groq:whisper");
    assert_eq!(
        make_stt("nope:x", &cfg).err().unwrap().message,
        "unknown STT 'nope:x'"
    );
}

// ---- test_voice_startup.py

#[test]
fn voice_startup_propagates_missing_audio_file() {
    let missing = tmpdir().join("missing.wav");
    let cfg = fake_cfg("fake:fixture");
    let res = rt().block_on(async {
        tokio::time::timeout(
            Duration::from_millis(500),
            start_voice(
                Some(missing.to_str().unwrap()),
                &cfg,
                None,
                Arc::new(Sink::default()),
                quiet(),
            ),
        )
        .await
        .expect("hung")
    });
    let err = res.expect_err("an error");
    assert_eq!(err.kind, "FileNotFoundError");
    assert!(err.message.contains("missing.wav"), "{}", err.message);
}

#[test]
fn cancelling_voice_startup_stops_the_audio_worker() {
    struct SetOnDrop(Arc<AtomicBool>);
    impl Drop for SetOnDrop {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }
    let started = Arc::new(AtomicBool::new(false));
    let stopped = Arc::new(AtomicBool::new(false));
    let (s2, guard) = (started.clone(), SetOnDrop(stopped.clone()));
    let blocked: ChunkStream = Box::pin(async_stream::stream! {
        let _guard = guard;
        s2.store(true, Ordering::SeqCst);
        std::future::pending::<()>().await;
        yield Ok((Vec::new(), RATE));
    });
    rt().block_on(async {
        let startup = tokio::spawn(start_voice_with(
            blocked,
            "file fixture.wav",
            Arc::new(FakeStt::new("fixture")),
            None,
            0.3,
            Arc::new(Sink::default()),
            quiet(),
        ));
        while !started.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        startup.abort();
        assert!(startup.await.unwrap_err().is_cancelled());
        for _ in 0..100 {
            if stopped.load(Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(stopped.load(Ordering::SeqCst));
    });
}

// ---- test_wav_truncation.py

#[test]
fn read_wav_rejects_missing_pcm_bytes() {
    for channels in [1u16, 2] {
        // A valid WAV header for 2 frames, then the last 2 bytes cut off.
        let frames = 2u32;
        let n = frames * channels as u32 * 2;
        let mut b = Vec::new();
        b.extend_from_slice(b"RIFF");
        b.extend_from_slice(&(36 + n).to_le_bytes());
        b.extend_from_slice(b"WAVEfmt ");
        b.extend_from_slice(&16u32.to_le_bytes());
        b.extend_from_slice(&1u16.to_le_bytes());
        b.extend_from_slice(&channels.to_le_bytes());
        b.extend_from_slice(&16_000u32.to_le_bytes());
        b.extend_from_slice(&(16_000 * 2 * channels as u32).to_le_bytes());
        b.extend_from_slice(&(2 * channels).to_le_bytes());
        b.extend_from_slice(&16u16.to_le_bytes());
        b.extend_from_slice(b"data");
        b.extend_from_slice(&n.to_le_bytes());
        for _ in 0..frames * channels as u32 {
            b.extend_from_slice(&300i16.to_le_bytes());
        }
        b.truncate(b.len() - 2);
        let path = tmpdir().join("truncated.wav");
        std::fs::write(&path, b).unwrap();
        let err = read_wav(&path).unwrap_err();
        assert!(
            err.message.contains("truncated PCM WAV"),
            "{channels}: {err:?}"
        );
    }
}

#[test]
fn read_wav_averages_stereo_with_floor_division() {
    let mut pcm = Vec::new();
    for s in [3i16, -4, 100, 101] {
        pcm.extend_from_slice(&s.to_le_bytes());
    }
    let mut wav = pcm_wav_stereo(&pcm);
    let path = tmpdir().join("st.wav");
    std::fs::write(&path, std::mem::take(&mut wav)).unwrap();
    let (mono, _) = read_wav(&path).unwrap();
    let got: Vec<i16> = mono
        .chunks_exact(2)
        .map(|b| i16::from_le_bytes([b[0], b[1]]))
        .collect();
    assert_eq!(got, [-1, 100]); // (3 - 4) // 2 == -1, as in Python
}

fn pcm_wav_stereo(pcm: &[u8]) -> Vec<u8> {
    let mut b = sources::pcm_to_wav(pcm, RATE);
    b[22] = 2; // channels
    b[32] = 4; // block align
    b
}

// ---- test_stale_voice.py

fn speech() -> Vec<u8> {
    [0x40u8, 0x1f].repeat((RATE * 90 / 1000) as usize)
}

fn half_silence() -> Vec<u8> {
    vec![0; 2 * (RATE / 2) as usize]
}

/// A level-triggered event, like asyncio.Event.
#[derive(Default)]
struct Event {
    set: AtomicBool,
    notify: tokio::sync::Notify,
}

impl Event {
    fn set(&self) {
        self.set.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
    }
    fn is_set(&self) -> bool {
        self.set.load(Ordering::SeqCst)
    }
    async fn wait(&self) {
        loop {
            let n = self.notify.notified();
            if self.is_set() {
                return;
            }
            n.await;
        }
    }
}

#[derive(Default)]
struct DelayedPartial {
    started: Event,
    resume: Event,
    cancelled: Event,
    calls: AtomicUsize,
}

struct CancelGuard<'a>(&'a Event, bool);

impl Drop for CancelGuard<'_> {
    fn drop(&mut self) {
        if self.1 {
            self.0.set();
        }
    }
}

impl Stt for DelayedPartial {
    fn name(&self) -> String {
        "fixture".into()
    }
    fn transcribe<'a>(&'a self, _pcm: &'a [u8], _rate: u32) -> BoxFuture<'a, Result<String>> {
        Box::pin(async move {
            let n = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
            if n != 1 {
                return Ok("the final verified transcript".into());
            }
            self.started.set();
            let mut guard = CancelGuard(&self.cancelled, true);
            self.resume.wait().await;
            guard.1 = false;
            Ok("an outdated partial transcript".into())
        })
    }
}

#[test]
fn late_partial_cannot_emit_an_intent_after_final() {
    let stt = Arc::new(DelayedPartial::default());
    let (intents, on_intent) = collector();
    let (finals, on_final) = collector();
    let s = stt.clone();
    let chunks: ChunkStream = Box::pin(async_stream::stream! {
        yield Ok((speech(), RATE));
        yield Ok((speech(), RATE));
        s.started.wait().await;
        yield Ok((half_silence(), RATE));
        s.resume.set();
    });
    let mut pipe = VoicePipeline::new(stt.clone(), None);
    pipe.partial_every_s = 0.0;
    pipe.on_intent = Some(on_intent);
    pipe.on_final = Some(on_final);
    let events = rt().block_on(async {
        tokio::time::timeout(Duration::from_secs(3), pipe.run(chunks))
            .await
            .unwrap()
            .unwrap()
    });
    assert_eq!(*finals.lock().unwrap(), ["the final verified transcript"]);
    assert_eq!(*intents.lock().unwrap(), ["the final verified transcript"]);
    assert_eq!(kinds(&events), ["final"]);
}

#[test]
fn input_failure_cancels_pending_partial() {
    let stt = Arc::new(DelayedPartial::default());
    let s = stt.clone();
    let chunks: ChunkStream = Box::pin(async_stream::stream! {
        yield Ok((speech(), RATE));
        yield Ok((speech(), RATE));
        s.started.wait().await;
        yield Err(Error::new("OSError", "synthetic input failure"));
    });
    let mut pipe = VoicePipeline::new(stt.clone(), None);
    pipe.partial_every_s = 0.0;
    let res = rt().block_on(async {
        tokio::time::timeout(Duration::from_secs(3), pipe.run(chunks))
            .await
            .unwrap()
    });
    assert!(res.unwrap_err().message.contains("synthetic input failure"));
    assert!(stt.cancelled.is_set());
}

#[test]
fn running_intent_callback_can_receive_final_before_finishing() {
    let stt = Arc::new(DelayedPartial::default());
    stt.resume.set();
    let intent_started = Arc::new(Event::default());
    let final_seen = Arc::new(Event::default());
    let intent_done = Arc::new(Event::default());
    let (is, fs, id) = (
        intent_started.clone(),
        final_seen.clone(),
        intent_done.clone(),
    );
    let on_intent: voice::TextCallback = Arc::new(move |_t: String| {
        let (is, fs, id) = (is.clone(), fs.clone(), id.clone());
        Box::pin(async move {
            is.set();
            fs.wait().await;
            id.set();
        })
    });
    let fs2 = final_seen.clone();
    let is2 = intent_started.clone();
    let chunks: ChunkStream = Box::pin(async_stream::stream! {
        yield Ok((speech(), RATE));
        yield Ok((speech(), RATE));
        is2.wait().await;
        yield Ok((half_silence(), RATE));
    });
    let mut pipe = VoicePipeline::new(stt, None);
    pipe.partial_every_s = 0.0;
    pipe.on_intent = Some(on_intent);
    pipe.on_final = Some(sync_callback(move |_| fs2.set()));
    rt().block_on(async {
        tokio::time::timeout(Duration::from_secs(3), pipe.run(chunks))
            .await
            .unwrap()
            .unwrap()
    });
    assert!(intent_done.is_set());
}
