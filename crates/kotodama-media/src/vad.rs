//! Energy-based voice activity detection with an adaptive noise floor.
//!
//! Good enough to drive barge-in and turn boundaries at ~20 ms granularity
//! with no model weights. A neural VAD can replace it behind the same API.

#[derive(Clone, Debug)]
pub struct VadConfig {
    /// Speech must exceed the noise floor by this many dB.
    pub margin_db: f32,
    /// Absolute minimum level (dBFS) to count as speech.
    pub min_dbfs: f32,
    /// Consecutive speech needed to open a segment.
    pub start_ms: u32,
    /// Consecutive silence needed to close a segment (end-of-turn latency!).
    pub end_ms: u32,
}

impl Default for VadConfig {
    fn default() -> Self {
        Self {
            margin_db: 10.0,
            min_dbfs: -45.0,
            start_ms: 60,
            end_ms: 400,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VadEvent {
    /// Speech started; `ts_us` is backdated to the first voiced chunk.
    SpeechStart { ts_us: u64 },
    /// Speech ended; `ts_us` is the end of the last voiced chunk.
    SpeechEnd { ts_us: u64 },
}

pub struct Vad {
    cfg: VadConfig,
    noise_db: f32,
    speaking: bool,
    voiced_ms: u32,
    silent_ms: u32,
    first_voiced_ts: u64,
    last_voiced_end: u64,
}

/// RMS level of i16 samples in dBFS (-100 for silence).
pub fn dbfs(samples: &[i16]) -> f32 {
    if samples.is_empty() {
        return -100.0;
    }
    let sum: f64 = samples.iter().map(|&s| (s as f64) * (s as f64)).sum();
    let rms = (sum / samples.len() as f64).sqrt() / i16::MAX as f64;
    if rms <= 1e-5 {
        -100.0
    } else {
        (20.0 * rms.log10()) as f32
    }
}

impl Vad {
    pub fn new(cfg: VadConfig) -> Self {
        Self {
            cfg,
            noise_db: -60.0,
            speaking: false,
            voiced_ms: 0,
            silent_ms: 0,
            first_voiced_ts: 0,
            last_voiced_end: 0,
        }
    }

    pub fn is_speaking(&self) -> bool {
        self.speaking
    }

    /// Feeds one chunk (mono or interleaved; level is what matters).
    pub fn push(&mut self, ts_us: u64, duration_us: u64, samples: &[i16]) -> Option<VadEvent> {
        let level = dbfs(samples);
        let dur_ms = (duration_us / 1000) as u32;
        let voiced = level > self.cfg.min_dbfs && level > self.noise_db + self.cfg.margin_db;

        if !voiced {
            // Track the floor quickly downward, slowly upward.
            let alpha = if level < self.noise_db { 0.3 } else { 0.02 };
            self.noise_db += alpha * (level - self.noise_db);
        }

        if voiced {
            if self.voiced_ms == 0 {
                self.first_voiced_ts = ts_us;
            }
            self.voiced_ms += dur_ms;
            self.silent_ms = 0;
            self.last_voiced_end = ts_us + duration_us;
            if !self.speaking && self.voiced_ms >= self.cfg.start_ms {
                self.speaking = true;
                return Some(VadEvent::SpeechStart {
                    ts_us: self.first_voiced_ts,
                });
            }
        } else {
            self.silent_ms += dur_ms;
            if !self.speaking {
                self.voiced_ms = 0;
            } else if self.silent_ms >= self.cfg.end_ms {
                self.speaking = false;
                self.voiced_ms = 0;
                return Some(VadEvent::SpeechEnd {
                    ts_us: self.last_voiced_end,
                });
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(amp: i16, n: usize) -> Vec<i16> {
        (0..n)
            .map(|i| if (i / 8) % 2 == 0 { amp } else { -amp })
            .collect()
    }

    #[test]
    fn opens_and_closes_segment() {
        let mut v = Vad::new(VadConfig::default());
        let chunk_us = 20_000;
        let mut ts = 0;
        let mut events = vec![];
        // 400 ms of quiet noise, 300 ms of speech, 600 ms of quiet
        for (amp, n) in [(30i16, 20), (8000, 15), (30, 30)] {
            for _ in 0..n {
                if let Some(e) = v.push(ts, chunk_us, &tone(amp, 320)) {
                    events.push(e);
                }
                ts += chunk_us;
            }
        }
        assert_eq!(events.len(), 2, "{events:?}");
        assert_eq!(events[0], VadEvent::SpeechStart { ts_us: 400_000 });
        assert_eq!(events[1], VadEvent::SpeechEnd { ts_us: 700_000 });
    }

    #[test]
    fn short_click_is_ignored() {
        let mut v = Vad::new(VadConfig::default());
        let mut ts = 0;
        for i in 0..40 {
            let amp = if i == 20 { 9000 } else { 30 };
            assert!(v.push(ts, 20_000, &tone(amp, 320)).is_none());
            ts += 20_000;
        }
    }

    #[test]
    fn dbfs_levels() {
        assert_eq!(dbfs(&[0; 10]), -100.0);
        assert!((dbfs(&[i16::MAX; 10])).abs() < 0.01);
    }
}
