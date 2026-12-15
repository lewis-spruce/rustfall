//! Audio sources yielding mono PCM16 chunks: WAV files (real-time paced or
//! fast) and the live microphone.
//!
//! WAV files are parsed by hand, with the same checks and messages as
//! Python's `wave` module, so a header that promises more frames than the
//! file holds is refused instead of played short.

use std::path::Path;
use std::pin::Pin;
use std::time::Duration;

use futures_util::Stream;

use crate::error::{Error, Result};
use crate::pyfmt::py_repr;

pub const CHUNK_MS: u32 = 30;

/// (PCM16LE mono bytes, sample rate) chunks.
pub type ChunkStream = Pin<Box<dyn Stream<Item = Result<(Vec<u8>, u32)>> + Send>>;

fn wave_error(msg: &str) -> Error {
    Error::new("Error", msg)
}

fn io_error(path: &Path, e: &std::io::Error) -> Error {
    let kind = match e.kind() {
        std::io::ErrorKind::NotFound => "FileNotFoundError",
        std::io::ErrorKind::PermissionDenied => "PermissionError",
        _ => "OSError",
    };
    let errno = e
        .raw_os_error()
        .map(|n| format!("[Errno {n}] "))
        .unwrap_or_default();
    Error::new(
        kind,
        format!(
            "{errno}{}: {}",
            crate::env::strerror(e),
            py_repr(&path.to_string_lossy())
        ),
    )
}

fn u16_at(b: &[u8], i: usize) -> u16 {
    u16::from_le_bytes([b[i], b[i + 1]])
}

fn u32_at(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]])
}

struct Wav<'a> {
    channels: u16,
    sampwidth: u16,
    rate: u32,
    nframes: usize,
    data: &'a [u8],
}

/// Parse a RIFF/WAVE file the way `wave.open(..., "rb")` does.
fn parse_wav(bytes: &[u8]) -> Result<Wav<'_>> {
    if bytes.len() < 12 {
        return Err(Error::new("EOFError", ""));
    }
    if &bytes[0..4] != b"RIFF" {
        return Err(wave_error("file does not start with RIFF id"));
    }
    if &bytes[8..12] != b"WAVE" {
        return Err(wave_error("not a WAVE file"));
    }
    let mut pos = 12;
    let mut fmt: Option<(u16, u16, u32)> = None;
    while pos + 8 <= bytes.len() {
        let id = &bytes[pos..pos + 4];
        let size = u32_at(bytes, pos + 4) as usize;
        let body = pos + 8;
        match id {
            b"fmt " => {
                if body + 16 > bytes.len() {
                    return Err(Error::new("EOFError", ""));
                }
                let tag = u16_at(bytes, body);
                let channels = u16_at(bytes, body + 2);
                let rate = u32_at(bytes, body + 4);
                let bits = u16_at(bytes, body + 14);
                // WAVE_FORMAT_PCM, or WAVE_FORMAT_EXTENSIBLE with the PCM sub-format.
                let pcm = tag == 1
                    || (tag == 0xFFFE && body + 26 <= bytes.len() && u16_at(bytes, body + 24) == 1);
                if !pcm {
                    return Err(wave_error(&format!("unknown format: {tag}")));
                }
                if channels == 0 {
                    return Err(wave_error("bad # of channels"));
                }
                if bits == 0 {
                    return Err(wave_error("bad sample width"));
                }
                fmt = Some((channels, bits.div_ceil(8), rate));
            }
            b"data" => {
                let Some((channels, sampwidth, rate)) = fmt else {
                    return Err(wave_error("data chunk before fmt chunk"));
                };
                let frame = channels as usize * sampwidth as usize;
                let end = (body + size).min(bytes.len());
                return Ok(Wav {
                    channels,
                    sampwidth,
                    rate,
                    nframes: size / frame,
                    data: &bytes[body..end],
                });
            }
            _ => {}
        }
        // Chunks are word aligned.
        pos = body + size + (size & 1);
    }
    Err(wave_error("fmt chunk and/or data chunk missing"))
}

/// Return (mono PCM16LE bytes, sample_rate). Multi-channel audio is averaged.
pub fn read_wav(path: impl AsRef<Path>) -> Result<(Vec<u8>, u32)> {
    let path = path.as_ref();
    let bytes = std::fs::read(path).map_err(|e| io_error(path, &e))?;
    let w = parse_wav(&bytes)?;
    if w.sampwidth != 2 {
        return Err(Error::value("only 16-bit PCM WAV is supported"));
    }
    let ch = w.channels as usize;
    let want = w.nframes * ch * 2;
    if w.data.len() < want {
        return Err(Error::value(
            "truncated PCM WAV: audio ends before the declared frame count",
        ));
    }
    let data = &w.data[..want];
    if ch == 1 {
        return Ok((data.to_vec(), w.rate));
    }
    let mut mono = Vec::with_capacity(w.nframes * 2);
    for frame in data.chunks_exact(ch * 2) {
        let sum: i64 = frame
            .chunks_exact(2)
            .map(|s| i16::from_le_bytes([s[0], s[1]]) as i64)
            .sum();
        // Python floor division
        mono.extend_from_slice(&(sum.div_euclid(ch as i64) as i16).to_le_bytes());
    }
    Ok((mono, w.rate))
}

/// A mono 16-bit WAV file image.
pub fn pcm_to_wav(pcm: &[u8], rate: u32) -> Vec<u8> {
    let n = pcm.len() as u32;
    let mut out = Vec::with_capacity(44 + pcm.len() + 1);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + n + (n & 1)).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&1u16.to_le_bytes()); // mono
    out.extend_from_slice(&rate.to_le_bytes());
    out.extend_from_slice(&(rate * 2).to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&n.to_le_bytes());
    out.extend_from_slice(pcm);
    if n & 1 == 1 {
        out.push(0);
    }
    out
}

pub fn write_wav(path: impl AsRef<Path>, pcm: &[u8], rate: u32) -> Result<()> {
    let path = path.as_ref();
    std::fs::write(path, pcm_to_wav(pcm, rate)).map_err(|e| io_error(path, &e))
}

/// Linear resampling of mono PCM16, good enough for speech.
pub fn resample(pcm: &[u8], src: u32, dst: u32) -> Vec<u8> {
    if src == dst {
        return pcm.to_vec();
    }
    let s: Vec<i16> = pcm
        .chunks_exact(2)
        .map(|b| i16::from_le_bytes([b[0], b[1]]))
        .collect();
    let n = (s.len() as f64 * dst as f64 / src as f64) as usize;
    let mut out = Vec::with_capacity(n * 2);
    for i in 0..n {
        let pos = i as f64 * src as f64 / dst as f64;
        let j = pos as usize;
        let frac = pos - j as f64;
        let a = s.get(j).copied().unwrap_or(0) as f64;
        let b = s.get(j + 1).map(|&v| v as f64).unwrap_or(a);
        out.extend_from_slice(&((a + (b - a) * frac) as i16).to_le_bytes());
    }
    out
}

/// Chunks of a WAV file, paced in real time when `realtime` (as a microphone
/// would deliver them). The file is read on the first poll.
pub fn wav_chunks(path: impl AsRef<Path>, realtime: bool, chunk_ms: u32) -> ChunkStream {
    let path = path.as_ref().to_path_buf();
    Box::pin(async_stream::try_stream! {
        let (pcm, rate) = read_wav(&path)?;
        let step = ((rate * chunk_ms / 1000) * 2).max(2) as usize;
        for chunk in pcm.chunks(step) {
            if realtime {
                tokio::time::sleep(Duration::from_millis(chunk_ms as u64)).await;
            }
            yield (chunk.to_vec(), rate);
        }
    })
}

pub const MIC_UNAVAILABLE: &str = "the live microphone is not available in this build yet; use --voice-file with a 16-bit WAV file";

/// The live microphone. This build has no audio input backend, so the
/// stream fails on its first poll with a clear message.
pub fn mic_chunks(_rate: u32, _chunk_ms: u32) -> ChunkStream {
    Box::pin(futures_util::stream::once(async {
        Err(Error::runtime(MIC_UNAVAILABLE))
    }))
}
