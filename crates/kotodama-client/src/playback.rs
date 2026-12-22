//! Plays the model's voice.
//!
//! Speech arrives in chunks, often faster than it is spoken. [`Player`] queues
//! it at the sound card's rate, the card takes it out through an [`Outlet`],
//! and a flush silences it at once.

use std::collections::VecDeque;
use std::f32::consts::PI;
use std::sync::{Arc, Mutex, MutexGuard};

use kotodama_proto::AudioChunk;

use crate::audio::Meter;

/// Seconds of sound to collect before it starts, so that a late chunk does not
/// tear a word apart.
const AHEAD: f32 = 0.06;
/// A gap this long belongs to the speech; after it, the voice has ended.
const PAUSE: f32 = 0.35;
/// Seconds in which sound fades in after a gap, and out when it breaks off.
const RAMP: f32 = 0.004;

struct Queue {
    /// Samples per second the card takes; `None` while there is no card.
    rate: Option<u32>,
    samples: VecDeque<f32>,
}

fn lock(q: &Mutex<Queue>) -> MutexGuard<'_, Queue> {
    q.lock().unwrap_or_else(|e| e.into_inner())
}

/// The end the speech goes in.
pub struct Player {
    queue: Arc<Mutex<Queue>>,
    stretch: Option<Stretch>,
}

/// The end the sound card takes it out.
pub struct Outlet {
    queue: Arc<Mutex<Queue>>,
    playing: bool,
    /// Seconds the first sample has waited.
    waited: f32,
    /// Seconds since the last one.
    gap: f32,
    gain: f32,
    last: f32,
    meter: Meter,
}

/// A connected pair. Until [`Outlet::open`] everything pushed is dropped.
pub fn pair() -> (Player, Outlet) {
    let queue = Arc::new(Mutex::new(Queue {
        rate: None,
        samples: VecDeque::new(),
    }));
    let player = Player {
        queue: queue.clone(),
        stretch: None,
    };
    let outlet = Outlet {
        queue,
        playing: false,
        waited: 0.0,
        gap: f32::MAX,
        gain: 0.0,
        last: 0.0,
        meter: Meter::voice(),
    };
    (player, outlet)
}

impl Player {
    /// Queues speech. Returns whether anybody will hear it.
    pub fn push(&mut self, a: &AudioChunk) -> bool {
        let Some(to) = lock(&self.queue).rate else {
            return false;
        };
        if a.sample_rate == 0 || a.channels == 0 {
            return false;
        }
        let rates = (a.sample_rate, to);
        let stretch = match &mut self.stretch {
            Some(s) if s.rates == rates => s,
            s => s.insert(Stretch::new(rates)),
        };
        let mut out = Vec::new();
        let n = a.channels as f32 * i16::MAX as f32;
        let mono = a.samples.chunks(a.channels as usize);
        stretch.push(
            mono.map(|f| f.iter().map(|s| *s as f32).sum::<f32>() / n),
            &mut out,
        );
        let mut q = lock(&self.queue);
        // Another card may have taken over in between.
        if q.rate == Some(to) {
            q.samples.extend(out);
        }
        true
    }

    /// Forgets everything that was not played yet.
    pub fn flush(&mut self) {
        self.stretch = None;
        lock(&self.queue).samples.clear();
    }
}

impl Outlet {
    /// There is a card now, which takes `rate` samples a second.
    pub fn open(&mut self, rate: u32) {
        let mut q = lock(&self.queue);
        q.rate = Some(rate.max(1));
        q.samples.clear();
        self.playing = false;
    }

    /// The card is gone.
    pub fn close(&mut self) {
        let mut q = lock(&self.queue);
        q.rate = None;
        q.samples.clear();
    }

    /// Fills `out` with the next samples. Returns how loud they are, 0 to 1,
    /// and whether the voice is still talking.
    pub fn pull(&mut self, out: &mut [f32]) -> (f32, bool) {
        let mut q = lock(&self.queue);
        let rate = q.rate.unwrap_or(48_000) as f32;
        let dt = out.len() as f32 / rate;
        if !self.playing && !q.samples.is_empty() {
            self.waited += dt;
            self.playing = q.samples.len() as f32 >= AHEAD * rate || self.waited >= AHEAD;
        }
        let fade = 1.0 / (RAMP * rate);
        for v in out.iter_mut() {
            let next = self.playing.then(|| q.samples.pop_front()).flatten();
            match next {
                Some(s) => {
                    self.gain = (self.gain + fade).min(1.0);
                    self.last = s * self.gain;
                }
                None => {
                    self.playing = false;
                    self.gain = 0.0;
                    self.last *= 1.0 - fade;
                }
            }
            *v = self.last;
        }
        if self.playing || !q.samples.is_empty() {
            self.gap = 0.0;
        } else {
            self.gap += dt;
            self.waited = 0.0;
        }
        drop(q);
        (self.meter.hear(out, dt), self.gap < PAUSE)
    }
}

/// Samples of the past and of the future that decide about one between them.
const REACH: usize = 8;

/// Changes the sample rate, chunk by chunk, with a windowed sinc.
struct Stretch {
    rates: (u32, u32),
    /// Samples in per sample out.
    step: f64,
    /// Share of the frequencies that the new rate can hold.
    band: f32,
    buf: Vec<f32>,
    /// Where in `buf` the next sample out lies.
    pos: f64,
}

impl Stretch {
    fn new(rates: (u32, u32)) -> Self {
        let step = rates.0 as f64 / rates.1 as f64;
        Self {
            rates,
            step,
            band: (1.0 / step).min(1.0) as f32,
            buf: vec![0.0; REACH],
            pos: REACH as f64,
        }
    }

    fn push(&mut self, samples: impl Iterator<Item = f32>, out: &mut Vec<f32>) {
        self.buf.extend(samples);
        while self.pos as usize + REACH < self.buf.len() {
            let i = self.pos as usize;
            let past = (self.pos - i as f64) as f32 + REACH as f32 - 1.0;
            let (mut sum, mut all) = (0.0, 0.0);
            for (k, s) in self.buf[i + 1 - REACH..=i + REACH].iter().enumerate() {
                let d = k as f32 - past;
                let x = PI * d * self.band;
                let sinc = if x.abs() < 1e-4 { 1.0 } else { x.sin() / x };
                let window = (PI * d / (2 * REACH) as f32).cos();
                let w = sinc * window * window;
                sum += s * w;
                all += w;
            }
            out.push(sum / all);
            self.pos += self.step;
        }
        let done = (self.pos as usize + 1 - REACH).min(self.buf.len());
        self.buf.drain(..done);
        self.pos -= done as f64;
    }
}

#[cfg(feature = "speaker")]
pub use speaker::Speaker;

#[cfg(feature = "speaker")]
mod speaker {
    use super::*;
    use crate::watch::Watch;
    use anyhow::Context;
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
    use cpal::{ErrorKind, FromSample, SampleFormat, SizedSample, StreamConfig};
    use std::sync::mpsc;
    use std::time::Duration;

    enum Note {
        /// The card went away, or the system wants another one.
        Lost(cpal::Error),
        End,
    }

    /// The default loudspeaker via cpal, and whichever takes its place. Keep
    /// the value alive to keep it playing.
    pub struct Speaker {
        notes: mpsc::Sender<Note>,
    }

    impl Drop for Speaker {
        fn drop(&mut self) {
            let _ = self.notes.send(Note::End);
        }
    }

    impl Speaker {
        /// `watch` hears how loud the voice is.
        pub fn start(watch: Arc<dyn Watch>) -> anyhow::Result<(Self, Player)> {
            let (player, outlet) = pair();
            let (tx, rx) = mpsc::channel();
            let (ready_tx, ready_rx) = mpsc::channel();
            let notes = tx.clone();
            // A stream has to stay on the thread that made it.
            std::thread::Builder::new()
                .name("speaker".into())
                .spawn(move || keep_playing(outlet, watch, notes, rx, ready_tx))?;
            ready_rx
                .recv()
                .map_err(|_| anyhow::anyhow!("speaker thread died"))??;
            Ok((Self { notes: tx }, player))
        }
    }

    fn keep_playing(
        outlet: Outlet,
        watch: Arc<dyn Watch>,
        notes: mpsc::Sender<Note>,
        rx: mpsc::Receiver<Note>,
        ready: mpsc::Sender<anyhow::Result<()>>,
    ) {
        let outlet = Arc::new(Mutex::new(outlet));
        let mut stream = match open(&outlet, &watch, &notes) {
            Ok(s) => {
                let _ = ready.send(Ok(()));
                Some(s)
            }
            Err(e) => {
                let _ = ready.send(Err(e));
                return;
            }
        };
        loop {
            let note = if stream.is_some() {
                rx.recv().ok()
            } else {
                match rx.recv_timeout(Duration::from_secs(1)) {
                    Ok(n) => Some(n),
                    Err(mpsc::RecvTimeoutError::Disconnected) => None,
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        if let Ok(s) = open(&outlet, &watch, &notes) {
                            tracing::info!("the model's voice is back");
                            stream = Some(s);
                        }
                        continue;
                    }
                }
            };
            match note {
                None | Some(Note::End) => return,
                Some(Note::Lost(e)) => {
                    if stream.take().is_some() {
                        tracing::warn!("loudspeaker lost: {e}");
                    }
                    lock_outlet(&outlet).close();
                    watch.voice(0.0, false);
                }
            }
        }
    }

    fn lock_outlet(o: &Mutex<Outlet>) -> MutexGuard<'_, Outlet> {
        o.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn open(
        outlet: &Arc<Mutex<Outlet>>,
        watch: &Arc<dyn Watch>,
        notes: &mpsc::Sender<Note>,
    ) -> anyhow::Result<cpal::Stream> {
        let device = cpal::default_host()
            .default_output_device()
            .context("no loudspeaker")?;
        let supported = device
            .default_output_config()
            .context("asking the loudspeaker for its format")?;
        let format = supported.sample_format();
        let config: StreamConfig = supported.into();
        let start = match format {
            SampleFormat::F32 => stream::<f32>,
            SampleFormat::F64 => stream::<f64>,
            SampleFormat::I16 => stream::<i16>,
            SampleFormat::I24 => stream::<cpal::I24>,
            SampleFormat::I32 => stream::<i32>,
            SampleFormat::U8 => stream::<u8>,
            SampleFormat::U16 => stream::<u16>,
            other => anyhow::bail!("unsupported loudspeaker sample format {other}"),
        };
        lock_outlet(outlet).open(config.sample_rate);
        let s = start(
            &device,
            config,
            outlet.clone(),
            watch.clone(),
            notes.clone(),
        )?;
        s.play()?;
        Ok(s)
    }

    fn stream<T: SizedSample + FromSample<f32>>(
        device: &cpal::Device,
        config: StreamConfig,
        outlet: Arc<Mutex<Outlet>>,
        watch: Arc<dyn Watch>,
        notes: mpsc::Sender<Note>,
    ) -> Result<cpal::Stream, cpal::Error> {
        let channels = config.channels.max(1) as usize;
        let mut mono = Vec::new();
        device.build_output_stream(
            config,
            move |out: &mut [T], _: &_| {
                mono.resize(out.len() / channels, 0.0);
                let (level, sounding) = lock_outlet(&outlet).pull(&mut mono);
                watch.voice(level, sounding);
                for (frame, v) in out.chunks_mut(channels).zip(&mono) {
                    frame.fill(T::from_sample(*v));
                }
            },
            move |e| match e.kind() {
                ErrorKind::DeviceNotAvailable | ErrorKind::StreamInvalidated => {
                    let _ = notes.send(Note::Lost(e));
                }
                _ => tracing::debug!("loudspeaker: {e}"),
            },
            None,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunk(rate: u32, samples: Vec<i16>) -> AudioChunk {
        AudioChunk {
            seq: 0,
            ts_us: 0,
            sample_rate: rate,
            channels: 1,
            samples,
        }
    }

    fn tone(rate: u32, hz: f32, n: usize) -> Vec<i16> {
        (0..n)
            .map(|i| ((2.0 * PI * hz * i as f32 / rate as f32).sin() * 16_000.0) as i16)
            .collect()
    }

    fn rms(s: &[f32]) -> f32 {
        (s.iter().map(|v| v * v).sum::<f32>() / s.len() as f32).sqrt()
    }

    #[test]
    fn keeps_the_tone_at_another_rate() {
        // A tone in uneven pieces, as if it came over the network.
        let input = tone(24_000, 1000.0, 24_000);
        let mut s = Stretch::new((24_000, 48_000));
        let mut out = Vec::new();
        for piece in input.chunks(701) {
            s.push(piece.iter().map(|v| *v as f32), &mut out);
        }
        assert!((out.len() as i32 - 48_000).abs() < 40, "{}", out.len());
        for (i, v) in out.iter().enumerate().skip(100) {
            let want = (2.0 * PI * 1000.0 * i as f32 / 48_000.0).sin() * 16_000.0;
            assert!((v - want).abs() < 120.0, "{i}: {v} instead of {want}");
        }
        // Equal rates change nothing.
        let mut s = Stretch::new((24_000, 24_000));
        let mut out = Vec::new();
        s.push(input.iter().map(|v| *v as f32), &mut out);
        assert!(out
            .iter()
            .zip(&input)
            .all(|(a, b)| (a - *b as f32).abs() < 1.0));
    }

    #[test]
    fn drops_what_a_slow_card_cannot_play() {
        let loud = |hz| {
            let mut s = Stretch::new((24_000, 8_000));
            let mut out = Vec::new();
            s.push(
                tone(24_000, hz, 24_000).into_iter().map(|v| v as f32),
                &mut out,
            );
            rms(&out[50..]) / (16_000.0 / 2f32.sqrt())
        };
        assert!((loud(1000.0) - 1.0).abs() < 0.03, "{}", loud(1000.0));
        // Else it would come back as a whistle at 2 kHz.
        assert!(loud(10_000.0) < 0.02, "{}", loud(10_000.0));
    }

    #[test]
    fn waits_a_moment_then_plays_and_falls_silent_when_flushed() {
        let (mut player, mut card) = pair();
        assert!(!player.push(&chunk(24_000, vec![1; 10])), "no card yet");
        card.open(48_000);
        let mut out = vec![0.0; 480]; // 10 ms
        assert_eq!(card.pull(&mut out), (0.0, false));

        // 50 ms are too few to start with...
        assert!(player.push(&chunk(24_000, tone(24_000, 440.0, 1200))));
        let (level, sounding) = card.pull(&mut out);
        assert!(out.iter().all(|v| *v == 0.0) && level == 0.0 && sounding);
        // ...unless there is more.
        assert!(player.push(&chunk(24_000, tone(24_000, 440.0, 12_000))));
        let mut loudest = 0f32;
        for _ in 0..10 {
            loudest = loudest.max(card.pull(&mut out).0);
        }
        assert!(rms(&out) > 0.3 && loudest > 0.8, "{} {loudest}", rms(&out));

        player.flush();
        let (mut quiet, mut talking) = (0.0, 0);
        for _ in 0..60 {
            let (level, sounding) = card.pull(&mut out);
            quiet = level;
            talking += sounding as i32;
        }
        // No click: it dies away within a few milliseconds.
        assert!(rms(&out) < 1e-3 && quiet < 0.01);
        assert!(
            (33..37).contains(&talking),
            "a gap of 350 ms ends the voice, not of {talking}0"
        );
    }

    #[test]
    fn a_short_word_is_played_even_if_nothing_follows() {
        let (mut player, mut card) = pair();
        card.open(24_000);
        assert!(player.push(&chunk(24_000, vec![8000; 480]))); // 20 ms
        let mut out = vec![0.0; 240];
        let heard = (0..12).any(|_| {
            card.pull(&mut out);
            rms(&out) > 0.2
        });
        assert!(heard);
        card.close();
        assert!(!player.push(&chunk(24_000, vec![8000; 480])));
    }
}
