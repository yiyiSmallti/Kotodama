//! Audio sources. Every source yields mono s16 chunks of `CHUNK_MS` at
//! `SAMPLE_RATE`, the format announced to the gateway.

use std::path::Path;
use std::time::Duration;

use tokio::sync::mpsc;

pub const SAMPLE_RATE: u32 = 16_000;
pub const CHUNK_MS: u32 = 20;
pub const CHUNK_SAMPLES: usize = (SAMPLE_RATE * CHUNK_MS / 1000) as usize;

/// How loud a sound is to the eye, 0 to 1: quick to rise and slower to fall.
pub struct Meter {
    /// Level of the quiet between words, in dBFS.
    floor: f32,
    /// A room has noise of its own, which has to be learned.
    learns: bool,
    level: f32,
}

impl Meter {
    /// For a microphone.
    pub fn mic() -> Self {
        Self {
            floor: -60.0,
            learns: true,
            level: 0.0,
        }
    }

    /// For the model's voice, which has no noise.
    pub fn voice() -> Self {
        Self {
            floor: -52.0,
            learns: false,
            level: 0.0,
        }
    }

    /// Hears samples in [-1, 1] that last `secs` seconds.
    pub fn hear(&mut self, samples: &[f32], secs: f32) -> f32 {
        let power = samples.iter().map(|v| v * v).sum::<f32>() / samples.len().max(1) as f32;
        // Nothing at all: muted, or a gap.
        let to = if power < 1e-10 {
            0.0
        } else {
            let db = 10.0 * power.log10();
            if self.learns {
                let rate = match db - self.floor {
                    d if d < 0.0 => 15.0,
                    d if d < 10.0 => 1.0,
                    _ => 0.1,
                };
                self.floor += (db - self.floor) * (1.0 - (-rate * secs).exp());
            }
            ((db - self.floor - 6.0) / 30.0).clamp(0.0, 1.0)
        };
        let slow = if to > self.level { 0.015 } else { 0.12 };
        self.level = to + (self.level - to) * (-secs / slow).exp();
        if self.level < 1e-3 {
            self.level = 0.0;
        }
        self.level
    }
}

/// Linear-interpolation resampler + mono downmix, streaming.
pub struct Resampler {
    in_rate: u32,
    channels: usize,
    pos: f64,
    last: f32,
    out: Vec<i16>,
}

impl Resampler {
    pub fn new(in_rate: u32, channels: u16) -> Self {
        // Position 1.0 = first real sample; index 0 holds the previous call's last sample.
        Self {
            in_rate,
            channels: channels.max(1) as usize,
            pos: 1.0,
            last: 0.0,
            out: Vec::new(),
        }
    }

    /// Pushes interleaved f32 samples in [-1, 1]; returns complete 20 ms chunks.
    pub fn push(&mut self, interleaved: &[f32]) -> Vec<Vec<i16>> {
        let step = self.in_rate as f64 / SAMPLE_RATE as f64;
        let mut buf = Vec::with_capacity(interleaved.len() / self.channels + 1);
        buf.push(self.last);
        buf.extend(
            interleaved
                .chunks(self.channels)
                .map(|f| f.iter().sum::<f32>() / f.len() as f32),
        );
        let last_idx = (buf.len() - 1) as f64;
        while self.pos <= last_idx {
            let i = self.pos.floor() as usize;
            let frac = (self.pos - i as f64) as f32;
            let a = buf[i];
            let b = if i + 1 < buf.len() { buf[i + 1] } else { a };
            let v = a + (b - a) * frac;
            self.out
                .push((v.clamp(-1.0, 1.0) * i16::MAX as f32).round() as i16);
            self.pos += step;
        }
        self.pos -= last_idx;
        self.last = *buf.last().unwrap();
        let mut chunks = Vec::new();
        while self.out.len() >= CHUNK_SAMPLES {
            chunks.push(self.out.drain(..CHUNK_SAMPLES).collect());
        }
        chunks
    }
}

/// Reads a PCM16 WAV file (any rate/channels), converted to 16 kHz mono.
pub fn read_wav(path: &Path) -> anyhow::Result<Vec<i16>> {
    let data = std::fs::read(path)?;
    anyhow::ensure!(
        data.len() > 12 && &data[0..4] == b"RIFF" && &data[8..12] == b"WAVE",
        "not a RIFF/WAVE file"
    );
    let mut i = 12;
    let (mut rate, mut channels, mut bits, mut pcm) = (0u32, 0u16, 0u16, None);
    while i + 8 <= data.len() {
        let id = &data[i..i + 4];
        let len = u32::from_le_bytes(data[i + 4..i + 8].try_into()?) as usize;
        let body = &data[i + 8..(i + 8 + len).min(data.len())];
        match id {
            b"fmt " => {
                anyhow::ensure!(body.len() >= 16, "short fmt chunk");
                let format = u16::from_le_bytes([body[0], body[1]]);
                anyhow::ensure!(format == 1 || format == 0xFFFE, "only PCM WAV is supported");
                channels = u16::from_le_bytes([body[2], body[3]]);
                rate = u32::from_le_bytes(body[4..8].try_into()?);
                bits = u16::from_le_bytes([body[14], body[15]]);
            }
            b"data" => pcm = Some(body),
            _ => {}
        }
        i += 8 + len + (len & 1);
    }
    anyhow::ensure!(bits == 16, "only 16-bit WAV is supported (got {bits})");
    let pcm = pcm.ok_or_else(|| anyhow::anyhow!("no data chunk"))?;
    let floats: Vec<f32> = pcm
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| i16::from_le_bytes(*c) as f32 / i16::MAX as f32)
        .collect();
    let mut r = Resampler::new(rate, channels);
    Ok(r.push(&floats).into_iter().flatten().collect())
}

/// Streams samples in real time as 20 ms chunks (for testing VAD/barge-in with a file).
pub fn spawn_file_source(samples: Vec<i16>, tx: mpsc::Sender<Vec<i16>>) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_millis(CHUNK_MS as u64));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Burst);
        for chunk in samples.chunks(CHUNK_SAMPLES) {
            tick.tick().await;
            let mut c = chunk.to_vec();
            c.resize(CHUNK_SAMPLES, 0);
            if tx.send(c).await.is_err() {
                return;
            }
        }
    });
}

#[cfg(feature = "mic")]
pub use mic::MicSource;

#[cfg(feature = "mic")]
mod mic {
    use super::*;
    use anyhow::Context;
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
    use cpal::SampleFormat;

    /// Default microphone via cpal. Keep the value alive to keep capturing.
    pub struct MicSource {
        _stream: cpal::Stream,
    }

    // cpal::Stream is not Send on every platform; it is only ever held by the task that made it.
    impl MicSource {
        pub fn start(tx: mpsc::Sender<Vec<i16>>) -> anyhow::Result<Self> {
            let host = cpal::default_host();
            let device = host.default_input_device().context("no input device")?;
            let config = device
                .default_input_config()
                .context("no default input config")?;
            let rate = config.sample_rate() as u32;
            let channels = config.channels();
            let format = config.sample_format();
            let mut rs = Resampler::new(rate, channels);
            let err_fn = |e| tracing::warn!("microphone stream error: {e}");
            let mut emit = move |data: &[f32]| {
                for c in rs.push(data) {
                    // Never block the audio callback: drop on overflow.
                    let _ = tx.try_send(c);
                }
            };
            let stream = match format {
                SampleFormat::F32 => device.build_input_stream(
                    config.into(),
                    move |d: &[f32], _: &_| emit(d),
                    err_fn,
                    None,
                )?,
                SampleFormat::I16 => device.build_input_stream(
                    config.into(),
                    move |d: &[i16], _: &_| {
                        emit(
                            &d.iter()
                                .map(|&s| s as f32 / i16::MAX as f32)
                                .collect::<Vec<_>>(),
                        )
                    },
                    err_fn,
                    None,
                )?,
                SampleFormat::I32 => device.build_input_stream(
                    config.into(),
                    move |d: &[i32], _: &_| {
                        emit(
                            &d.iter()
                                .map(|&s| s as f32 / i32::MAX as f32)
                                .collect::<Vec<_>>(),
                        )
                    },
                    err_fn,
                    None,
                )?,
                other => anyhow::bail!("unsupported microphone sample format {other}"),
            };
            stream.play()?;
            Ok(Self { _stream: stream })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resample_48k_stereo() {
        let mut r = Resampler::new(48_000, 2);
        // 60 ms of 48 kHz stereo = 2880 frames -> 960 output samples = 3 chunks
        let input = vec![0.5f32; 2880 * 2];
        let chunks = r.push(&input);
        assert_eq!(chunks.len(), 3);
        assert!(chunks.iter().all(|c| c.len() == CHUNK_SAMPLES));
        assert!((chunks[2][100] as f32 / i16::MAX as f32 - 0.5).abs() < 0.01);
    }

    #[test]
    fn resample_is_streaming_consistent() {
        // Feeding in pieces yields the same count as one go.
        let mut a = Resampler::new(44_100, 1);
        let mut b = Resampler::new(44_100, 1);
        let input: Vec<f32> = (0..44_100).map(|i| ((i as f32) * 0.01).sin()).collect();
        let one: usize = a.push(&input).iter().map(Vec::len).sum();
        let many: usize = input
            .chunks(441)
            .map(|c| b.push(c).iter().map(Vec::len).sum::<usize>())
            .sum();
        assert_eq!(one, many);
        assert!((one as i64 - 16_000).abs() <= CHUNK_SAMPLES as i64);
    }

    #[test]
    fn meter_follows_a_voice_over_the_noise_of_the_room() {
        let tone = |db: f32| -> Vec<f32> {
            let a = 10f32.powf(db / 20.0);
            (0..320)
                .map(|i| if (i / 8) % 2 == 0 { a } else { -a })
                .collect()
        };
        let mut m = Meter::mic();
        let mut hear = |db: f32, secs: f32| {
            let mut last = 0.0;
            for _ in 0..(secs / 0.02) as usize {
                last = m.hear(&tone(db), 0.02);
            }
            last
        };
        assert!(hear(-48.0, 5.0) < 0.01, "the room is quiet");
        let loud = hear(-20.0, 0.1);
        assert!((0.6..0.95).contains(&loud), "{loud}");
        let end = hear(-48.0, 0.1);
        assert!((0.2..0.6).contains(&end), "falls slowly: {end}");
        assert_eq!(hear(-48.0, 1.5), 0.0);
        // Muted for a while: the room's noise is still known.
        assert_eq!(m.hear(&[0.0; 320], 20.0), 0.0);
        assert!(m.hear(&tone(-48.0), 0.02) < 0.01);

        let mut m = Meter::voice();
        assert!(m.hear(&tone(-18.0), 0.1) > 0.9);
        assert_eq!(m.hear(&[0.0; 320], 2.0), 0.0);
    }

    #[test]
    fn wav_roundtrip() {
        let dir = std::env::temp_dir().join(format!("kotodama-wav-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.wav");
        let samples: Vec<i16> = (0..1600).map(|i| (i * 10) as i16).collect();
        let mut wav = Vec::new();
        let data_len = (samples.len() * 2) as u32;
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data_len).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&16_000u32.to_le_bytes());
        wav.extend_from_slice(&32_000u32.to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_len.to_le_bytes());
        for s in &samples {
            wav.extend_from_slice(&s.to_le_bytes());
        }
        std::fs::write(&path, wav).unwrap();
        let back = read_wav(&path).unwrap();
        assert_eq!(back.len(), 1600);
        assert!((back[800] as i32 - 8000).abs() < 5);
        std::fs::remove_dir_all(dir).ok();
    }
}
