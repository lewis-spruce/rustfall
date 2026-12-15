//! Microphone audio for live sessions: PCM16 mono 24 kHz in 20-40 ms
//! little-endian chunks, plus a level for the UI. Ported from `Audio.swift`.
//!
//! `MicStreamer` opens the microphone only when started; nothing here runs
//! at session start or in tests. The core session does not send audio frames
//! yet (no live lines), so the GUI forwards chunks itself once it does.

/// Samples per second sent to the brain.
pub const SAMPLE_RATE: u32 = 24_000;

/// Little-endian PCM16 chunks of a fixed length.
#[derive(Debug, Clone)]
pub struct PcmChunker {
    pub samples_per_chunk: usize,
    pending: Vec<i16>,
}

impl Default for PcmChunker {
    fn default() -> Self {
        Self::new(40, SAMPLE_RATE)
    }
}

impl PcmChunker {
    /// Panics outside 20-40 ms, like the Swift precondition.
    pub fn new(chunk_ms: u32, sample_rate: u32) -> Self {
        assert!((20..=40).contains(&chunk_ms), "chunks are 20-40 ms");
        PcmChunker { samples_per_chunk: (sample_rate * chunk_ms / 1000) as usize, pending: Vec::new() }
    }

    pub fn push(&mut self, samples: &[i16]) -> Vec<Vec<u8>> {
        self.pending.extend_from_slice(samples);
        let mut out = Vec::new();
        while self.pending.len() >= self.samples_per_chunk {
            let rest = self.pending.split_off(self.samples_per_chunk);
            out.push(little_endian(&std::mem::replace(&mut self.pending, rest)));
        }
        out
    }

    pub fn flush(&mut self) -> Option<Vec<u8>> {
        if self.pending.is_empty() {
            return None;
        }
        Some(little_endian(&std::mem::take(&mut self.pending)))
    }
}

pub fn little_endian(s: &[i16]) -> Vec<u8> {
    s.iter().flat_map(|v| v.to_le_bytes()).collect()
}

/// RMS of the samples in 0...1.
pub fn rms(s: &[i16]) -> f64 {
    if s.is_empty() {
        return 0.0;
    }
    let sum: f64 = s.iter().map(|&v| (v as f64 / 32768.0).powi(2)).sum();
    (sum / s.len() as f64).sqrt()
}

/// Level in 0...1 (dBFS -50...0 mapped linearly): drives the listening rings.
pub fn level(s: &[i16]) -> f64 {
    let r = rms(s);
    if r <= 0.0 {
        return 0.0;
    }
    ((20.0 * r.log10() + 50.0) / 50.0).clamp(0.0, 1.0)
}

/// Float samples (first channel) at `from_rate` to PCM16 at 24 kHz, by
/// linear interpolation. Stands in for AVAudioConverter.
#[derive(Debug, Clone)]
pub struct Resampler {
    from_rate: f64,
    /// Fractional read position into the next input block.
    pos: f64,
    last: f32,
}

impl Resampler {
    pub fn new(from_rate: f64) -> Self {
        Resampler { from_rate, pos: 0.0, last: 0.0 }
    }

    pub fn convert(&mut self, input: &[f32]) -> Vec<i16> {
        let step = self.from_rate / SAMPLE_RATE as f64;
        let mut out = Vec::with_capacity((input.len() as f64 / step) as usize + 2);
        // Position -1 is the previous block's last sample.
        while self.pos < input.len() as f64 {
            let i = self.pos.floor() as isize;
            let t = (self.pos - i as f64) as f32;
            let a = if i < 0 { self.last } else { input[i as usize] };
            let b = input.get((i + 1) as usize).copied();
            let Some(b) = b else { break };
            let v = (a + (b - a) * t).clamp(-1.0, 1.0);
            out.push((v * 32767.0).round() as i16);
            self.pos += step;
        }
        if let Some(&l) = input.last() {
            self.last = l;
        }
        self.pos -= input.len() as f64;
        out
    }
}

#[cfg(target_os = "macos")]
mod mac {
    use std::sync::{Arc, Mutex};

    use block2::RcBlock;
    use objc2::rc::Retained;
    use objc2_avf_audio::{AVAudioEngine, AVAudioPCMBuffer, AVAudioTime};

    use super::*;

    type ChunkFn = dyn Fn(Vec<u8>) + Send + Sync;
    type LevelFn = dyn Fn(f64) + Send + Sync;

    struct State {
        resampler: Option<Resampler>,
        chunker: PcmChunker,
    }

    /// The microphone, streaming chunks to `on_chunk` while running. Needs
    /// Microphone permission; check [`crate::permissions::microphone`] first.
    pub struct MicStreamer {
        engine: Retained<AVAudioEngine>,
        state: Arc<Mutex<State>>,
        on_chunk: Arc<ChunkFn>,
        on_level: Arc<LevelFn>,
        running: bool,
    }

    impl MicStreamer {
        pub fn new(on_chunk: impl Fn(Vec<u8>) + Send + Sync + 'static, on_level: impl Fn(f64) + Send + Sync + 'static) -> Self {
            MicStreamer {
                // SAFETY: plain constructor.
                engine: unsafe { AVAudioEngine::new() },
                state: Arc::new(Mutex::new(State { resampler: None, chunker: PcmChunker::default() })),
                on_chunk: Arc::new(on_chunk),
                on_level: Arc::new(on_level),
                running: false,
            }
        }

        pub fn running(&self) -> bool {
            self.running
        }

        /// Open the microphone. Never called by tests.
        pub fn start(&mut self) -> Result<(), String> {
            if self.running {
                return Ok(());
            }
            let (state, on_chunk, on_level) = (self.state.clone(), self.on_chunk.clone(), self.on_level.clone());
            // SAFETY: AVAudioEngine calls on a live engine; the block is copied by the callee.
            unsafe {
                let input = self.engine.inputNode();
                let fmt = input.outputFormatForBus(0);
                let rate = fmt.sampleRate();
                let block = RcBlock::new(move |buf: std::ptr::NonNull<AVAudioPCMBuffer>, _t: std::ptr::NonNull<AVAudioTime>| {
                    let buf = buf.as_ref();
                    let n = buf.frameLength() as usize;
                    let data = buf.floatChannelData();
                    if data.is_null() || n == 0 {
                        return;
                    }
                    let first = std::slice::from_raw_parts((*data).as_ptr(), n);
                    let mut s = state.lock().unwrap_or_else(|e| e.into_inner());
                    let samples = s.resampler.get_or_insert_with(|| Resampler::new(rate)).convert(first);
                    if samples.is_empty() {
                        return;
                    }
                    on_level(level(&samples));
                    for c in s.chunker.push(&samples) {
                        on_chunk(c);
                    }
                });
                input.installTapOnBus_bufferSize_format_block(0, 1024, Some(&fmt), RcBlock::as_ptr(&block));
                self.engine.startAndReturnError().map_err(|e| e.localizedDescription().to_string())?;
            }
            self.running = true;
            Ok(())
        }

        pub fn stop(&mut self) {
            if !self.running {
                return;
            }
            // SAFETY: AVAudioEngine calls on a live engine.
            unsafe {
                self.engine.inputNode().removeTapOnBus(0);
                self.engine.stop();
            }
            self.running = false;
            let tail = self.state.lock().unwrap_or_else(|e| e.into_inner()).chunker.flush();
            if let Some(t) = tail {
                (self.on_chunk)(t);
            }
        }
    }

    impl Drop for MicStreamer {
        fn drop(&mut self) {
            self.stop();
        }
    }
}

#[cfg(target_os = "macos")]
pub use mac::MicStreamer;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunker_emits_fixed_little_endian_chunks() {
        let mut c = PcmChunker::default();
        assert_eq!(c.samples_per_chunk, 960);
        assert!(c.push(&vec![1; 500]).is_empty());
        let out = c.push(&vec![-2; 1500]);
        assert_eq!(out.len(), 2);
        assert!(out.iter().all(|d| d.len() == 1920));
        assert_eq!(&out[0][..2], &[1, 0]);
        assert_eq!(&out[0][1000..1002], &(-2i16).to_le_bytes());
        assert_eq!(c.flush().unwrap().len(), (2000 - 1920) * 2);
        assert!(c.flush().is_none());
        assert_eq!(PcmChunker::new(20, SAMPLE_RATE).samples_per_chunk, 480);
    }

    #[test]
    #[should_panic]
    fn chunks_outside_20_to_40_ms_are_refused() {
        PcmChunker::new(10, SAMPLE_RATE);
    }

    #[test]
    fn level_maps_dbfs_linearly() {
        assert_eq!(level(&[]), 0.0);
        assert_eq!(level(&[0; 10]), 0.0);
        assert!((level(&[32767; 10]) - 1.0).abs() < 0.001);
        let quiet = level(&[10; 100]);
        assert!(quiet < 0.05, "{quiet}");
        let mid = level(&[1036; 100]); // about -30 dBFS
        assert!((mid - 0.4).abs() < 0.02, "{mid}");
        assert!((rms(&[16384, -16384]) - 0.5).abs() < 1e-9);
    }

    #[test]
    fn resampler_halves_48k_and_keeps_shape() {
        let mut r = Resampler::new(48_000.0);
        let sine: Vec<f32> = (0..4800).map(|i| (i as f32 * 2.0 * std::f32::consts::PI * 440.0 / 48_000.0).sin() * 0.5).collect();
        let mut out = r.convert(&sine[..2400]);
        out.extend(r.convert(&sine[2400..]));
        assert!((2398..=2401).contains(&out.len()), "{}", out.len());
        // Sample k of the output is sample 2k of the input.
        for k in [0usize, 7, 1300, 2300] {
            let want = (sine[2 * k] * 32767.0).round() as i32;
            assert!((out[k] as i32 - want).abs() <= 2, "{k}: {} vs {want}", out[k]);
        }
        let mut same = Resampler::new(24_000.0);
        assert_eq!(same.convert(&[0.0, 1.0, -1.0, 2.0]), vec![0, 32767, -32767]);
    }
}
