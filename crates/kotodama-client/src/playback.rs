//! Plays the model's voice.
//!
//! Speech arrives in chunks, often faster than it is spoken. [`Player`] queues
//! it at the sound card's rate, the card takes it out through an [`Outlet`],
//! and a flush silences it at once.

use std::collections::VecDeque;
use std::f32::consts::PI;
use std::sync::{Arc, Mutex, MutexGuard};

use kotodama_proto::AudioChunk;
use tokio::sync::watch;

use crate::{audio::Meter, echo};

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
    generation: u64,
    routes: watch::Sender<bool>,
    samples: VecDeque<f32>,
    /// Reset the outlet even if playback is re-enabled before its next callback.
    cut: bool,
    reference: echo::Reference,
}

fn lock(q: &Mutex<Queue>) -> MutexGuard<'_, Queue> {
    q.lock().unwrap_or_else(|e| e.into_inner())
}

impl Queue {
    fn enqueue(&mut self, generation: u64, samples: Vec<f32>) -> bool {
        // A route change can race conversion, including a same-rate switch.
        if self.rate.is_none() || self.generation != generation {
            return false;
        }
        self.samples.extend(samples);
        true
    }
}

/// The end the speech goes in.
pub struct Player {
    queue: Arc<Mutex<Queue>>,
    generation: u64,
    stretch: Option<Stretch>,
    rendered: echo::Filter,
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
        generation: 0,
        routes: watch::Sender::new(false),
        samples: VecDeque::new(),
        cut: false,
        reference: echo::Reference::default(),
    }));
    let player = Player {
        queue: queue.clone(),
        generation: 0,
        stretch: None,
        rendered: echo::Filter::default(),
    };
    (player, Outlet::new(queue))
}

impl Player {
    /// Advances on loss and on every open, even at an unchanged sample rate.
    /// A queued turn and its takeover deadline belong to one generation.
    pub fn generation(&self) -> u64 {
        lock(&self.queue).generation
    }

    /// Wakes on every close/open. A rapid switch can coalesce to `true`;
    /// compare generations even if the final availability hasn't changed.
    pub fn route_changes(&self) -> watch::Receiver<bool> {
        lock(&self.queue).routes.subscribe()
    }

    /// Queues speech. Returns whether anybody will hear it.
    pub fn push(&mut self, a: &AudioChunk) -> bool {
        self.push_on(a, self.generation())
    }

    /// Only accept speech belonging to the session's current output route.
    pub(crate) fn push_on(&mut self, a: &AudioChunk, generation: u64) -> bool {
        let to = {
            let q = lock(&self.queue);
            if q.generation != generation {
                return false;
            }
            let Some(to) = q.rate else { return false };
            to
        };
        if a.sample_rate == 0 || a.channels == 0 {
            return false;
        }
        if self.generation != generation {
            // Even at an unchanged rate the sinc filter holds old speech.
            self.stretch = None;
            self.generation = generation;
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
        lock(&self.queue).enqueue(generation, out)
    }

    pub(crate) fn remove_echo(&mut self, samples: &mut [i16]) {
        // Keep correlation off the sound card thread and outside its lock.
        if lock(&self.queue).reference.snapshot(&mut self.rendered) {
            self.rendered.subtract(samples);
        }
    }

    // Keep the short echo tail on a normal barge-in. A new recording
    // after a mute or a budget pause starts on a new timeline.
    pub(crate) fn reset_echo(&mut self) {
        lock(&self.queue).reference.clear();
        self.rendered = echo::Filter::default();
    }

    /// Forgets everything that was not played yet.
    pub fn flush(&mut self) {
        self.stretch = None;
        lock(&self.queue).samples.clear();
    }

    /// A user switching off playback must not hear the normal fade-out or
    /// see a lingering voice meter. Leave already rendered echo history intact.
    pub(crate) fn silence(&mut self) {
        self.stretch = None;
        let mut q = lock(&self.queue);
        q.samples.clear();
        q.cut = true;
    }
}

impl Outlet {
    fn new(queue: Arc<Mutex<Queue>>) -> Self {
        Self {
            queue,
            playing: false,
            waited: 0.0,
            gap: f32::MAX,
            gain: 0.0,
            last: 0.0,
            meter: Meter::voice(),
        }
    }

    /// There is a card now, which takes `rate` samples a second.
    pub fn open(&mut self, rate: u32) {
        *self = Self::new(self.queue.clone());
        let mut q = lock(&self.queue);
        q.generation = q.generation.wrapping_add(1);
        q.rate = Some(rate.max(1));
        q.samples.clear();
        q.reference.clear();
        let routes = q.routes.clone();
        drop(q);
        routes.send_replace(true);
    }

    /// The card is gone.
    pub fn close(&mut self) {
        let mut q = lock(&self.queue);
        q.generation = q.generation.wrapping_add(1);
        q.rate = None;
        q.samples.clear();
        q.reference.clear();
        let routes = q.routes.clone();
        drop(q);
        routes.send_replace(false);
    }

    /// Fills `out` with the next samples. Returns how loud they are, 0 to 1,
    /// and whether the voice is still talking.
    pub fn pull(&mut self, out: &mut [f32]) -> (f32, bool) {
        let mut q = lock(&self.queue);
        if std::mem::take(&mut q.cut) {
            self.playing = false;
            self.waited = 0.0;
            self.gap = f32::MAX;
            self.gain = 0.0;
            self.last = 0.0;
            self.meter = Meter::voice();
        }
        let Some(rate) = q.rate else {
            out.fill(0.0);
            return (0.0, false);
        };
        let rate = rate as f32;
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
        q.reference.render(out, rate as u32);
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
    use crate::audio::device::{Endpoint, Guard, Route, Signal, OPEN_TIMEOUT};
    use crate::watch::Watch;
    use cpal::traits::{DeviceTrait, HostTrait};
    use cpal::{Error, ErrorKind, FromSample, SizedSample};

    /// The default loudspeaker via cpal, and whichever takes its place. Keep
    /// the value alive to keep it playing.
    pub struct Speaker {
        _guard: Guard,
    }

    impl Speaker {
        /// `watch` hears how loud the voice is.
        pub fn start(watch: Arc<dyn Watch>) -> anyhow::Result<(Self, Player)> {
            let (player, outlet) = pair();
            let output = Output {
                outlet: Arc::new(Mutex::new(outlet)),
                watch,
            };
            Ok((
                Self {
                    _guard: Guard::start(output)?,
                },
                player,
            ))
        }
    }

    struct Output {
        outlet: Arc<Mutex<Outlet>>,
        watch: Arc<dyn Watch>,
    }

    fn lock_outlet(o: &Mutex<Outlet>) -> MutexGuard<'_, Outlet> {
        o.lock().unwrap_or_else(|e| e.into_inner())
    }

    impl Endpoint for Output {
        type Device = cpal::Device;
        type Stream = cpal::Stream;
        const NAME: &'static str = "loudspeaker";
        #[cfg(target_os = "macos")]
        const DEFAULT_PROPERTY: Option<[u8; 4]> = Some(*b"dOut");

        fn route(&self) -> Result<Route, Error> {
            let device = cpal::default_host()
                .default_output_device()
                .ok_or(ErrorKind::DeviceNotAvailable)?;
            let config = device.default_output_config()?;
            Route::new(device, config)
        }

        fn opened(&self, rate: u32) {
            lock_outlet(&self.outlet).open(rate);
        }

        fn closed(&self) {
            lock_outlet(&self.outlet).close();
            self.watch.voice(0.0, false);
        }

        fn build<T: SizedSample + FromSample<f32>>(
            &self,
            route: &Route,
            signal: Arc<Signal>,
        ) -> Result<cpal::Stream, Error> {
            // On macOS a stream built from the default output can render
            // queued private speech on the new default *before* CPAL calls
            // DeviceChanged. Resolve its UID to a specific HAL device instead.
            #[cfg(target_os = "macos")]
            let device = {
                let host = cpal::default_host();
                let device = host
                    .device_by_id(&route.device.id()?)
                    .ok_or(ErrorKind::DeviceNotAvailable)?;
                if device != route.device {
                    return Err(ErrorKind::DeviceChanged.into());
                }
                device
            };
            #[cfg(not(target_os = "macos"))]
            let device = &route.device;
            let channels = route.config.channels as usize;
            let outlet = self.outlet.clone();
            let watch = self.watch.clone();
            let failed = signal.clone();
            let mut mono = Vec::new();
            device.build_output_stream(
                route.config,
                move |out: &mut [T], _: &_| {
                    let mut outlet = lock_outlet(&outlet);
                    if !signal.callback() {
                        out.fill(T::EQUILIBRIUM);
                        return;
                    }
                    mono.resize(out.len() / channels, 0.0);
                    let (level, sounding) = outlet.pull(&mut mono);
                    for (frame, v) in out.chunks_mut(channels).zip(&mono) {
                        frame.fill(T::from_sample(*v));
                    }
                    if !signal.active() || lock(&outlet.queue).cut {
                        out.fill(T::EQUILIBRIUM);
                        return;
                    }
                    watch.voice(level, sounding);
                },
                move |e| failed.failed(e),
                Some(OPEN_TIMEOUT),
            )
        }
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
    fn switching_off_cuts_the_last_sample_and_resampler_even_between_callbacks() {
        let (mut player, mut card) = pair();
        card.open(48_000);
        let mut out = [0.0; 480];
        for fast_resume in [false, true] {
            assert!(player.push(&chunk(24_000, vec![16000; 4800])));
            assert!(card.pull(&mut out).1);
            assert!(out.last().unwrap().abs() > 0.1);
            player.silence();
            if fast_resume {
                assert!(player.push(&chunk(24_000, vec![0; 2400])));
            }
            assert_eq!(card.pull(&mut out), (0.0, fast_resume));
            assert!(out.iter().all(|v| *v == 0.0));
        }
    }

    #[test]
    fn route_changes_wake_the_session_even_across_same_rate_switches() {
        let (player, mut card) = pair();
        let mut changes = player.route_changes();
        assert!(!*changes.borrow_and_update());
        let initial = player.generation();
        card.open(48_000);
        assert!(changes.has_changed().unwrap());
        assert!(*changes.borrow_and_update());
        assert!(*player.route_changes().borrow());
        let opened = player.generation();
        assert_ne!(opened, initial);
        card.close();
        assert!(changes.has_changed().unwrap());
        assert!(!*changes.borrow_and_update());
        let lost = player.generation();
        assert_ne!(lost, opened);
        card.open(48_000);
        assert_ne!(player.generation(), lost);
        assert!(*changes.borrow_and_update());
        let before = player.generation();
        card.close();
        card.open(48_000);
        assert!(changes.has_changed().unwrap());
        assert!(*changes.borrow_and_update());
        assert_ne!(player.generation(), before);
    }

    #[test]
    fn reroute_discards_queued_in_flight_and_filter_audio_even_at_the_same_rate() {
        let (mut player, mut card) = pair();
        card.open(48_000);
        for rate in [48_000, 16_000, 48_000] {
            assert!(player.push(&chunk(24_000, vec![16000; 4800])));
            let mut output = [0.0; 480];
            assert!(card.pull(&mut output).1);
            assert!(rms(&output) > 0.1);
            let mut rendered = echo::Filter::default();
            assert!(lock(&player.queue).reference.snapshot(&mut rendered));
            let old = player.generation;
            card.close();
            assert!(!player.push(&chunk(24_000, vec![16000; 4800])));
            assert_eq!(card.pull(&mut output), (0.0, false));
            assert!(output.iter().all(|&v| v == 0.0));

            card.open(rate);
            assert!(!player.push_on(&chunk(24_000, vec![16000; 4800]), old));
            assert!(!lock(&player.queue).enqueue(old, vec![1.; 4096]));
            assert!(!lock(&player.queue).reference.snapshot(&mut rendered));
            assert_eq!(card.pull(&mut output), (0.0, false));
            assert!(output.iter().all(|&v| v == 0.0));
            assert!(player.push(&chunk(24_000, vec![0; 2400])));
            assert!(lock(&player.queue).samples.iter().all(|&v| v == 0.0));
            player.flush();
        }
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
