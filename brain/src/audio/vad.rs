//! Energy VAD with an adaptive noise floor and hangover.

/// RMS level of PCM16LE audio in dBFS (-120 for silence or no samples).
pub fn rms_dbfs(pcm: &[u8]) -> f64 {
    let n = pcm.len() / 2;
    if n == 0 {
        return -120.0;
    }
    let sum: u64 = pcm
        .chunks_exact(2)
        .map(|b| (i16::from_le_bytes([b[0], b[1]]) as i64).pow(2) as u64)
        .sum();
    let acc = sum as f64 / n as f64;
    if acc <= 0.0 {
        return -120.0;
    }
    20.0 * (acc.sqrt() / 32768.0).log10()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VadKind {
    Start,
    Speech,
    End,
}

impl VadKind {
    pub fn as_str(self) -> &'static str {
        match self {
            VadKind::Start => "start",
            VadKind::Speech => "speech",
            VadKind::End => "end",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct VadEvent {
    pub kind: VadKind,
    /// whole utterance so far (speech) or final (end)
    pub pcm: Vec<u8>,
    /// seconds since stream start
    pub t: f64,
}

#[derive(Debug, Clone)]
pub struct EnergyVad {
    pub rate: u32,
    /// above the noise floor
    pub margin_db: f64,
    /// absolute floor for speech
    pub min_db: f64,
    /// speech needed to open
    pub start_ms: u64,
    /// silence needed to close
    pub hangover_ms: u64,
    pub max_utterance_s: f64,
    pub noise_db: f64,
    voiced_samples: u64,
    silent_samples: u64,
    active: bool,
    buf: Vec<u8>,
    pre: Vec<Vec<u8>>,
    total_samples: u64,
}

impl EnergyVad {
    pub fn new(rate: u32) -> Self {
        EnergyVad {
            rate,
            margin_db: 12.0,
            min_db: -45.0,
            start_ms: 90,
            hangover_ms: 500,
            max_utterance_s: 20.0,
            noise_db: -60.0,
            voiced_samples: 0,
            silent_samples: 0,
            active: false,
            buf: Vec::new(),
            pre: Vec::new(),
            total_samples: 0,
        }
    }

    fn t(&self) -> f64 {
        self.total_samples as f64 / self.rate as f64
    }

    fn event(&self, kind: VadKind, pcm: Vec<u8>) -> VadEvent {
        VadEvent {
            kind,
            pcm,
            t: self.t(),
        }
    }

    pub fn feed(&mut self, pcm: &[u8]) -> Vec<VadEvent> {
        // Count samples so fractional milliseconds survive across chunks.
        let samples = (pcm.len() / 2) as u64;
        self.total_samples += samples;
        let rate = self.rate as u64;
        let db = rms_dbfs(pcm);
        let voiced = db > self.min_db.max(self.noise_db + self.margin_db);
        if !voiced && !self.active {
            self.noise_db = 0.95 * self.noise_db + 0.05 * db;
        }
        let mut out = Vec::new();
        if !self.active {
            self.pre.push(pcm.to_vec());
            if self.pre.len() > 10 {
                self.pre.remove(0);
            }
            self.voiced_samples = if voiced {
                self.voiced_samples + samples
            } else {
                0
            };
            if self.voiced_samples * 1000 >= self.start_ms * rate {
                self.active = true;
                self.silent_samples = 0;
                self.buf = self.pre.concat();
                out.push(self.event(VadKind::Start, Vec::new()));
            }
            return out;
        }
        self.buf.extend_from_slice(pcm);
        self.silent_samples = if voiced {
            0
        } else {
            self.silent_samples + samples
        };
        out.push(self.event(VadKind::Speech, self.buf.clone()));
        if self.silent_samples * 1000 >= self.hangover_ms * rate
            || self.buf.len() as f64 / 2.0 / self.rate as f64 >= self.max_utterance_s
        {
            let pcm = std::mem::take(&mut self.buf);
            out.push(self.event(VadKind::End, pcm));
            self.active = false;
            self.voiced_samples = 0;
            self.pre.clear();
        }
        out
    }

    pub fn flush(&mut self) -> Vec<VadEvent> {
        if self.active && !self.buf.is_empty() {
            self.active = false;
            let pcm = std::mem::take(&mut self.buf);
            return vec![self.event(VadKind::End, pcm)];
        }
        Vec::new()
    }
}
