//! Audio: sources (WAV, mic), energy VAD, pluggable STT, voice pipeline.

pub mod sources;
pub mod stt;
pub mod vad;
pub mod voice;

pub use sources::{mic_chunks, read_wav, wav_chunks, write_wav};
pub use stt::{FakeStt, Stt, make_stt};
pub use vad::{EnergyVad, rms_dbfs};
pub use voice::{VoiceEvent, VoicePipeline};

#[cfg(test)]
mod tests;
