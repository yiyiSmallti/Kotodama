//! Energy-based voice activity detection with an adaptive noise floor.
//!
//! Good enough to drive barge-in and turn boundaries at ~20 ms granularity
//! with no model weights. A neural VAD can replace it behind the same API.
//!
//! While the model's own speech is playing, the microphone hears it too. Set a
//! [`Vad::set_boost_db`] for that window so the echo is not taken for the user
//! talking (a crude stand-in for real acoustic echo cancellation).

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
    boost_db: f32,
}

/// The level of no sound at all, in dBFS.
pub const SILENCE: f32 = -100.0;

/// RMS level of i16 samples in dBFS ([`SILENCE`] for silence).
pub fn dbfs(samples: &[i16]) -> f32 {
    if samples.is_empty() {
        return SILENCE;
    }
    let sum: f64 = samples.iter().map(|&s| (s as f64) * (s as f64)).sum();
    let rms = (sum / samples.len() as f64).sqrt() / i16::MAX as f64;
    if rms <= 1e-5 {
        SILENCE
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
            boost_db: 0.0,
        }
    }

    /// Raises both the margin over the noise floor and the absolute minimum by
    /// `db` (0 = normal). Used while the model's speech may leak into the mic.
    pub fn set_boost_db(&mut self, db: f32) {
        self.boost_db = db.max(0.0);
    }

    pub fn is_speaking(&self) -> bool {
        self.speaking
    }

    /// Ends an open segment without waiting for silence. Returns whether there was one.
    pub fn close(&mut self) -> bool {
        self.voiced_ms = 0;
        self.silent_ms = 0;
        std::mem::take(&mut self.speaking)
    }

    /// Feeds one chunk (mono or interleaved; level is what matters).
    pub fn push(&mut self, ts_us: u64, duration_us: u64, samples: &[i16]) -> Option<VadEvent> {
        let level = dbfs(samples);
        let dur_ms = (duration_us / 1000) as u32;
        let voiced = level > self.cfg.min_dbfs + self.boost_db
            && level > self.noise_db + self.cfg.margin_db + self.boost_db;

        // A muted microphone is silent, not quiet: nothing to learn from it.
        // Else the room's own noise would be speech once it is back.
        if !voiced && level > SILENCE {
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
    fn boost_ignores_moderate_echo_but_not_loud_speech() {
        let mut v = Vad::new(VadConfig::default());
        let mut ts = 0;
        let mut feed = |v: &mut Vad, amp, n| {
            let mut ev = None;
            for _ in 0..n {
                ev = ev.or(v.push(ts, 20_000, &tone(amp, 320)));
                ts += 20_000;
            }
            ev
        };
        assert!(feed(&mut v, 30, 20).is_none());
        v.set_boost_db(12.0);
        assert!(
            feed(&mut v, 400, 10).is_none(),
            "echo-level audio is ignored"
        );
        assert!(matches!(
            feed(&mut v, 9000, 10),
            Some(VadEvent::SpeechStart { .. })
        ));
        let mut v = Vad::new(VadConfig::default());
        assert!(feed(&mut v, 30, 20).is_none());
        assert!(
            feed(&mut v, 400, 10).is_some(),
            "same level counts as speech without the boost"
        );
    }

    #[test]
    fn a_muted_microphone_teaches_nothing() {
        let mut v = Vad::new(VadConfig::default());
        let mut ts = 0;
        // A noisy room, the microphone muted for a while, and the room again.
        for (amp, n) in [(130, 200), (0, 100), (250, 50)] {
            for _ in 0..n {
                assert_eq!(v.push(ts, 20_000, &tone(amp, 320)), None, "{amp} at {ts}");
                ts += 20_000;
            }
        }
        // Muted in the middle of a sentence, which ends it.
        let mut events = vec![];
        for (amp, n) in [(8000, 10), (0, 30)] {
            for _ in 0..n {
                events.extend(v.push(ts, 20_000, &tone(amp, 320)));
                ts += 20_000;
            }
        }
        assert!(matches!(
            events[..],
            [VadEvent::SpeechStart { .. }, VadEvent::SpeechEnd { .. }]
        ));
    }

    #[test]
    fn dbfs_levels() {
        assert_eq!(dbfs(&[0; 10]), SILENCE);
        assert!((dbfs(&[i16::MAX; 10])).abs() < 0.01);
    }

    #[test]
    fn a_closed_segment_does_not_end_twice() {
        let mut v = Vad::new(VadConfig::default());
        let loud = [8000i16; 320];
        let mut starts = 0;
        for i in 0..10u64 {
            starts += v.push(i * 20_000, 20_000, &loud).is_some() as u32;
        }
        assert_eq!(starts, 1);
        assert!(v.close());
        assert!(!v.close());
        for i in 10..60u64 {
            assert_eq!(v.push(i * 20_000, 20_000, &[0; 320]), None);
        }
        // The next words open a new one.
        let on = (60..70u64).any(|i| v.push(i * 20_000, 20_000, &loud).is_some());
        assert!(on && v.is_speaking());
    }
}
