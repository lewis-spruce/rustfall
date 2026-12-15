//! Spoken replies: each `say` line is spoken as it arrives. Ported from
//! `Speech.swift`.
//!
//! The on-device voice (AVSpeechSynthesizer) is ported: no key, no network.
//! The optional cloud voice (OpenAI, streamed PCM) is not: choosing it falls
//! back to the on-device voice, as the Swift app does without a key.

/// What the user picked in Settings > Voice.
#[derive(Debug, Clone, PartialEq)]
pub struct SpeechSettings {
    pub enabled: bool,
    pub engine: SpeechEngineKind,
    /// On-device: an AVSpeechSynthesisVoice identifier (None = the system
    /// voice for the user's language). Cloud: an OpenAI voice name.
    pub voice: Option<String>,
    /// 0...1, 0.5 is normal speed.
    pub rate: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpeechEngineKind {
    System,
    OpenAi,
}

impl Default for SpeechSettings {
    fn default() -> Self {
        SpeechSettings {
            enabled: true,
            engine: SpeechEngineKind::System,
            voice: None,
            rate: 0.5,
        }
    }
}

pub const CLOUD_VOICES: [&str; 9] = [
    "alloy", "ash", "coral", "echo", "fable", "nova", "onyx", "sage", "shimmer",
];

/// 0...1 onto AVSpeechUtterance's own range (lo...hi).
pub fn utterance_rate(rate: f64, lo: f32, hi: f32) -> f32 {
    (lo as f64 + (hi - lo) as f64 * rate.clamp(0.0, 1.0)) as f32
}

/// 0.5 -> 1x, 0 -> 0.5x, 1 -> 2x (the cloud voice's speed).
pub fn cloud_speed(rate: f64) -> f64 {
    2f64.powf((rate.clamp(0.0, 1.0) - 0.5) * 2.0)
}

/// Text worth speaking, or None.
pub fn speakable(text: &str) -> Option<&str> {
    Some(text.trim()).filter(|t| !t.is_empty())
}

/// Something that speaks lines in order.
pub trait SpeechEngine {
    fn name(&self) -> &'static str;
    /// Queue one line; lines play in order.
    fn speak(&self, text: &str);
    /// Stop now and drop everything queued.
    fn stop(&self);
}

#[cfg(target_os = "macos")]
mod mac {
    use objc2::rc::Retained;
    use objc2_avf_audio::{
        AVSpeechBoundary, AVSpeechSynthesisVoice, AVSpeechSynthesizer, AVSpeechUtterance,
        AVSpeechUtteranceMaximumSpeechRate, AVSpeechUtteranceMinimumSpeechRate,
    };
    use objc2_foundation::NSString;

    use super::*;

    pub struct SystemSpeech {
        synth: Retained<AVSpeechSynthesizer>,
        voice: Option<Retained<AVSpeechSynthesisVoice>>,
        rate: f32,
    }

    impl SystemSpeech {
        pub fn new(voice: Option<&str>, rate: f64) -> Self {
            // SAFETY: plain constructors and framework constants.
            unsafe {
                SystemSpeech {
                    synth: AVSpeechSynthesizer::new(),
                    voice: voice.and_then(|id| {
                        AVSpeechSynthesisVoice::voiceWithIdentifier(&NSString::from_str(id))
                    }),
                    rate: utterance_rate(
                        rate,
                        AVSpeechUtteranceMinimumSpeechRate,
                        AVSpeechUtteranceMaximumSpeechRate,
                    ),
                }
            }
        }

        /// Installed voices for a picker: (identifier, "Name (language)"), sorted.
        pub fn voices() -> Vec<(String, String)> {
            // SAFETY: read-only class method.
            let all = unsafe { AVSpeechSynthesisVoice::speechVoices() };
            let mut v: Vec<(String, String, String)> = all
                .iter()
                // SAFETY: read-only properties.
                .map(|x| unsafe {
                    (
                        x.language().to_string(),
                        x.name().to_string(),
                        x.identifier().to_string(),
                    )
                })
                .collect();
            v.sort();
            v.into_iter()
                .map(|(lang, name, id)| (id, format!("{name} ({lang})")))
                .collect()
        }
    }

    impl SpeechEngine for SystemSpeech {
        fn name(&self) -> &'static str {
            "system"
        }

        /// Speaks out loud. Never called by tests.
        fn speak(&self, text: &str) {
            let Some(t) = speakable(text) else { return };
            // SAFETY: a fresh utterance handed to the synthesizer.
            unsafe {
                let u = AVSpeechUtterance::speechUtteranceWithString(&NSString::from_str(t));
                u.setVoice(self.voice.as_deref());
                u.setRate(self.rate);
                self.synth.speakUtterance(&u);
            }
        }

        fn stop(&self) {
            // SAFETY: plain call on a live synthesizer.
            unsafe {
                self.synth
                    .stopSpeakingAtBoundary(AVSpeechBoundary::Immediate)
            };
        }
    }

    /// The engine for these settings, or None when voice is off. The cloud
    /// voice is not ported: the on-device voice speaks instead.
    pub fn make(s: &SpeechSettings) -> Option<Box<dyn SpeechEngine>> {
        if !s.enabled {
            return None;
        }
        let voice = if s.engine == SpeechEngineKind::System {
            s.voice.as_deref()
        } else {
            None
        };
        Some(Box::new(SystemSpeech::new(voice, s.rate)))
    }
}

#[cfg(target_os = "macos")]
pub use mac::{SystemSpeech, make};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rates_map_onto_each_engine() {
        assert_eq!(utterance_rate(0.5, 0.0, 1.0), 0.5);
        assert_eq!(utterance_rate(2.0, 0.0, 1.0), 1.0);
        assert_eq!(utterance_rate(-1.0, 0.1, 0.9), 0.1);
        assert!((cloud_speed(0.5) - 1.0).abs() < 1e-9);
        assert!((cloud_speed(0.0) - 0.5).abs() < 1e-9);
        assert!((cloud_speed(1.0) - 2.0).abs() < 1e-9);
        assert_eq!(speakable("  hi \n"), Some("hi"));
        assert_eq!(speakable(" \n"), None);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn voice_off_makes_no_engine_and_cloud_falls_back() {
        assert!(
            make(&SpeechSettings {
                enabled: false,
                ..Default::default()
            })
            .is_none()
        );
        let e = make(&SpeechSettings {
            engine: SpeechEngineKind::OpenAi,
            voice: Some("nova".into()),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(e.name(), "system");
        assert!(
            SystemSpeech::voices()
                .iter()
                .all(|(id, name)| !id.is_empty() && name.ends_with(')'))
        );
    }
}
