//! Estimate speaker feedback before VAD and dictation. Keep only the speaker
//! history and a small set of acoustic path estimates between capture blocks.

use crate::audio::{CHUNK_SAMPLES, SAMPLE_RATE};

// 20 ms of microphone input plus up to 380 ms of device and room delay.
const HISTORY: usize = SAMPLE_RATE as usize * 2 / 5;
const LAST: usize = HISTORY - CHUNK_SAMPLES;
const PATHS: usize = 8;
const MAX_GAIN: f32 = 1.2 * i16::MAX as f32;
type Block = [f32; CHUNK_SAMPLES];

// Both sides preallocate their own storage. For non-integral rates keep the
// sample-and-hold reference too: a digital loopback may use that conversion.
struct History {
    linear: Box<[f32]>,
    held: Box<[f32]>,
    fractional: bool,
}

impl Default for History {
    fn default() -> Self {
        Self {
            linear: vec![0.; HISTORY].into_boxed_slice(),
            held: vec![0.; HISTORY].into_boxed_slice(),
            fractional: false,
        }
    }
}

pub(crate) struct Reference {
    history: History,
    total: u64,
    phase: u32,
    previous: f32,
    audible: usize,
}

impl Default for Reference {
    fn default() -> Self {
        Self {
            history: History::default(),
            total: 0,
            phase: SAMPLE_RATE,
            previous: 0.,
            audible: 0,
        }
    }
}

impl Reference {
    // Called on the render thread. Record what actually reached the outlet
    // (including gaps, fades and flushes), never queued or speculative PCM.
    pub fn render(&mut self, output: &[f32], rate: u32) {
        if !(8000..=192000).contains(&rate) {
            return;
        }
        self.history.fractional = !rate.is_multiple_of(SAMPLE_RATE);
        for &sample in output {
            // Phase is relative to the preceding output sample. Wait for
            // both endpoints even when they straddle a callback boundary.
            while self.phase <= SAMPLE_RATE {
                let index = self.total as usize % HISTORY;
                let (x, held) = if self.phase == SAMPLE_RATE {
                    (sample, sample)
                } else {
                    let t = self.phase as f32 / SAMPLE_RATE as f32;
                    (self.previous + (sample - self.previous) * t, self.previous)
                };
                self.history.linear[index] = x;
                if self.history.fractional {
                    self.history.held[index] = held;
                }
                self.total += 1;
                self.audible = if x.abs().max(held.abs()) > 0.005 {
                    HISTORY
                } else {
                    self.audible.saturating_sub(1)
                };
                self.phase += rate;
            }
            self.previous = sample;
            self.phase -= SAMPLE_RATE;
        }
    }

    pub fn clear(&mut self) {
        self.history.linear.fill(0.);
        self.history.held.fill(0.);
        self.phase = SAMPLE_RATE;
        self.previous = 0.;
        // Invalidate estimates from a previous device, even between snapshots.
        self.total += HISTORY as u64 + CHUNK_SAMPLES as u64;
        self.audible = 0;
    }

    pub fn snapshot(&self, dest: &mut Filter) -> bool {
        if self.audible == 0 {
            dest.next = None;
            return false;
        }
        let next = self.total as usize % HISTORY;
        let copy = |src: &[f32], dst: &mut [f32]| {
            let (left, right) = dst.split_at_mut(HISTORY - next);
            left.copy_from_slice(&src[next..]);
            right.copy_from_slice(&src[..next]);
        };
        dest.base = self.total;
        copy(&self.history.linear, &mut dest.history.linear);
        dest.history.fractional = self.history.fractional;
        if self.history.fractional {
            copy(&self.history.held, &mut dest.history.held);
        }
        true
    }
}

pub(crate) struct Filter {
    history: History,
    low_pass: Box<[f32]>,
    base: u64,
    next: Option<Room>,
}

impl Default for Filter {
    fn default() -> Self {
        Self {
            history: History::default(),
            low_pass: vec![0.; HISTORY].into_boxed_slice(),
            base: 0,
            next: None,
        }
    }
}

#[derive(Clone, Copy, Default)]
enum Response {
    #[default]
    Linear,
    Held,
    LowPass,
}

#[derive(Clone, Copy, Default)]
struct Room {
    // Absolute position in the render stream, independent of callback jitter.
    index: u64,
    response: Response,
    matches: u8,
    misses: u8,
    learned: bool,
    paths: [Path; PATHS],
    len: usize,
}

// Three adjacent samples model sub-sample delay and some speaker colouring.
// Offsets are relative to the first strong arrival, not the end of the ring.
#[derive(Clone, Copy, Default)]
struct Path {
    offset: isize,
    gain: [f32; 3],
}

impl Filter {
    pub fn subtract(&mut self, mic: &mut [i16]) {
        let previous = self.next.take();
        if mic.len() != CHUNK_SAMPLES {
            return;
        }
        let y: Block = std::array::from_fn(|i| mic[i] as f32);
        let energy = dot(&y, &y);
        let sum = y.iter().sum::<f32>();
        // Constant input or a device's DC offset can look like a scaled
        // copy of any steady output. Neither is evidence of acoustic echo.
        if energy < CHUNK_SAMPLES as f32 * 80.0_f32.powi(2)
            || sum * sum > 0.80 * CHUNK_SAMPLES as f32 * energy
        {
            return;
        }

        let white = whiten(&y);
        if let Some(mut room) = previous {
            if let Some(at) = room
                .index
                .checked_sub(self.base)
                .filter(|&at| at <= LAST as u64)
            {
                let samples = self.samples(room.response);
                let mut candidate = room;
                if let Some((pos, prediction)) = candidate.follow(samples, at as usize, &y, &white)
                {
                    subtract_prediction(mic, &prediction, 1.);
                    candidate.index = self.base + (pos + CHUNK_SAMPLES) as u64;
                    candidate.matches = candidate.matches.saturating_add(1);
                    candidate.misses = 0;
                    self.next = Some(candidate);
                    return;
                }
                // Allow up to 60 ms of masking by a louder voice. Leave
                // those blocks untouched and never update from a miss.
                if room.matches >= 5 && room.misses < 3 {
                    room.misses += 1;
                    room.index += CHUNK_SAMPLES as u64;
                    self.next = Some(room);
                    return;
                }
            }
        }

        // A clear single copy can be removed immediately. A weaker peak in
        // a reverberant room must predict another block before we use it.
        let (at, response, x) = self.find(&y, &white);
        let (gain, score) = correlation(x, &y);
        if !gain.is_finite() || gain.abs() > MAX_GAIN || score < 0.16 {
            return;
        }
        // Similar vowels can match almost perfectly at the fundamental
        // pitch. Look for shared high-frequency detail before locking.
        let (detail_gain, detail) = correlation(&differences(x), &differences(&y));
        if score >= 0.9999 || (score >= 0.80 && detail > 0.20 && detail_gain / gain > 0.68) {
            subtract_prediction(mic, x, gain);
        } else {
            let (edge_gain, edge) = correlation(&whiten(x), &white);
            if edge < 0.14
                || gain * edge_gain <= 0.
                || detail_gain / gain < 0.18
                || detail < 0.16 * score
            {
                return;
            }
        }
        let mut room = Room {
            index: self.base + (at + CHUNK_SAMPLES) as u64,
            response,
            matches: 1,
            len: 1,
            ..Room::default()
        };
        room.paths[0].gain[1] = gain;
        self.next = Some(room);
    }

    fn samples(&mut self, response: Response) -> &[f32] {
        match response {
            Response::Linear => &self.history.linear,
            Response::Held => &self.history.held,
            Response::LowPass => {
                // Approximate speaker roll-off with two one-pole filters.
                // This runs on the capture side, outside the playback lock.
                let (mut first, mut second) = (0., 0.);
                for (&x, out) in self.history.linear.iter().zip(&mut self.low_pass) {
                    first += 0.45 * (x - first);
                    second += 0.45 * (first - second);
                    *out = second;
                }
                &self.low_pass
            }
        }
    }

    fn find(&mut self, y: &Block, white: &Block) -> (usize, Response, &[f32]) {
        let at = best_delay(white, &self.history.linear);
        let x = &self.history.linear[at..at + CHUNK_SAMPLES];
        if self.history.fractional {
            let pos = best_delay(white, &self.history.held);
            let held = &self.history.held[pos..pos + CHUNK_SAMPLES];
            let (_, score) = correlation(held, y);
            if score >= 0.80 && score > correlation(x, y).1 {
                return (
                    pos,
                    Response::Held,
                    &self.history.held[pos..pos + CHUNK_SAMPLES],
                );
            }
        }
        // If much less high-frequency energy reaches the mic, try a
        // band-limited reference under the same double-talk checks.
        let dx = differences(x);
        let dy = differences(y);
        if dot(&dy, &dy) * dot(x, x) < 0.15 * dot(&dx, &dx) * dot(y, y) {
            let samples = self.samples(Response::LowPass);
            let pos = best_delay(white, samples);
            return (pos, Response::LowPass, &samples[pos..pos + CHUNK_SAMPLES]);
        }
        (
            at,
            Response::Linear,
            &self.history.linear[at..at + CHUNK_SAMPLES],
        )
    }
}

impl Room {
    fn predict(&self, samples: &[f32], at: usize) -> Block {
        let mut prediction = [0.; CHUNK_SAMPLES];
        for path in &self.paths[..self.len] {
            for (i, &gain) in path.gain.iter().enumerate() {
                if let Some(x) = window(samples, at, path.offset + i as isize - 1) {
                    add(&mut prediction, x, gain);
                }
            }
        }
        prediction
    }

    fn can_scale(&self, scale: f32) -> bool {
        self.paths[..self.len]
            .iter()
            .all(|p| p.gain.iter().all(|gain| (gain * scale).abs() <= MAX_GAIN))
    }

    fn follow(
        &mut self,
        samples: &[f32],
        at: usize,
        y: &Block,
        white: &Block,
    ) -> Option<(usize, Block)> {
        // Accommodate clock drift without searching for an unrelated new
        // peak during double-talk. Require agreement on the fine structure
        // too: two voices with similar pitch can be strongly correlated.
        let (mut best, min_edge) = if self.matches >= 2 {
            (0.06, 0.025)
        } else {
            (0.19, 0.12)
        };
        let mut found = None;
        for pos in at.saturating_sub(1)..=(at + 1).min(LAST) {
            let p = self.predict(samples, pos);
            let (scale, score) = correlation(&p, y);
            let (slope, edge) = correlation(&whiten(&p), white);
            let quality = (score + edge) * 0.5;
            // A level controller can move by more than 8 dB in a block.
            // Follow it only when both the waveform and its transients
            // agree with a confirmed path. Don't train on near-end speech.
            let tracking_level = self.matches >= 2
                && scale > 0.
                && score > 0.95
                && edge > 0.95
                && self.can_scale(scale);
            if ((scale > 0.25 && scale < 2.5) || tracking_level)
                && slope > 0.
                && edge >= min_edge
                && quality > best
            {
                best = quality;
                found = Some((pos, p, scale));
            }
        }
        let (pos, mut prediction, scale) = found?;
        // Keep the same physical gain limit after acquisition. A large
        // change in level must not let a previously valid path bypass it.
        if self.len == 1 && (self.paths[0].gain[1] * scale).abs() > MAX_GAIN {
            return None;
        }
        if self.matches == 1 && best < 0.99 {
            let (gain, detail) = correlation(&differences(&prediction), &differences(y));
            if gain < 0.18 || detail < 0.24 * best {
                return None;
            }
        }
        // If both voices started together the first few blocks may not
        // have exposed all the paths. Keep learning slowly on echo-dominant
        // blocks until the room is known, then freeze during double-talk.
        let step = if !self.learned && self.matches <= 6 && best > 0.28 {
            0.85
        } else if best > 0.88 {
            0.55
        } else if !self.learned && best > 0.55 {
            0.35
        } else {
            0.
        };
        if step > 0. {
            self.learned |= best > 0.88;
            // Device gain affects both direct sound and reflections. Fit the
            // common scale before updating taps. Otherwise level compression
            // becomes a spurious new path, even after the room has converged.
            if best > 0.95 && self.can_scale(scale) {
                for path in &mut self.paths[..self.len] {
                    for gain in &mut path.gain {
                        *gain *= scale;
                    }
                }
                for v in &mut prediction {
                    *v *= scale;
                }
            }
            let mut error = *y;
            add(&mut error, &prediction, -1.);
            self.adapt(samples, pos, &error, step);
            prediction = self.predict(samples, pos);
        }
        // Reject a stale response that would increase the block's energy.
        (2. * dot(&prediction, y) > dot(&prediction, &prediction)).then_some((pos, prediction))
    }

    fn adapt(&mut self, samples: &[f32], at: usize, residual: &Block, step: f32) {
        let mut error = whiten(residual);
        // Normalized block updates, removing each correction from the
        // residual before fitting the next tap to avoid counting it twice.
        for path in &mut self.paths[..self.len] {
            for i in [1, 0, 2] {
                let Some(x) = window(samples, at, path.offset + i as isize - 1) else {
                    continue;
                };
                let w = whiten(x);
                let delta = step * correlation(&w, &error).0;
                if (path.gain[i] + delta).abs() < MAX_GAIN {
                    path.gain[i] += delta;
                    add(&mut error, &w, -delta);
                }
            }
            // Recenter on the strongest tap as the two clocks drift.
            let [left, center, right] = path.gain;
            if right.abs() > center.abs() && right.abs() > left.abs() {
                path.offset += 1;
                path.gain = [left + center, right, 0.];
            } else if left.abs() > center.abs() {
                path.offset -= 1;
                path.gain = [0., left, center + right];
            }
        }

        // At most one new reflection per block, within 70 ms after or
        // 10 ms before the strongest arrival. Ignore the diffuse floor.
        if self.len == PATHS || dot(&error, &error) < 100.0_f32.powi(2) * CHUNK_SAMPLES as f32 {
            return;
        }
        let start = at.saturating_sub(SAMPLE_RATE as usize * 70 / 1000);
        let end = (at + SAMPLE_RATE as usize / 100).min(LAST);
        let lag = start + best_delay(&error, &samples[start..end + CHUNK_SAMPLES]);
        let offset = lag as isize - at as isize;
        if self.paths[..self.len]
            .iter()
            .any(|p| p.offset.abs_diff(offset) <= 2)
        {
            return;
        }
        let x = whiten(&samples[lag..lag + CHUNK_SAMPLES]);
        let (gain, score) = correlation(&x, &error);
        if score > 0.085 && gain.abs() <= MAX_GAIN {
            self.paths[self.len] = Path {
                offset,
                gain: [0., step * gain, 0.],
            };
            self.len += 1;
        }
    }
}

fn window(samples: &[f32], at: usize, offset: isize) -> Option<&[f32]> {
    let pos = at.checked_add_signed(offset)?;
    samples.get(pos..pos + CHUNK_SAMPLES)
}

fn add(y: &mut Block, x: &[f32], gain: f32) {
    for (s, t) in y.iter_mut().zip(x) {
        *s += gain * t;
    }
}

fn subtract_prediction(mic: &mut [i16], prediction: &[f32], gain: f32) {
    for (s, p) in mic.iter_mut().zip(prediction) {
        *s = (*s as f32 - gain * p).round() as i16;
    }
}

fn dot(x: &[f32], y: &[f32]) -> f32 {
    x.iter().zip(y).map(|(x, y)| x * y).sum()
}

// Least-squares gain and fraction of the observed energy explained by x.
fn correlation(x: &[f32], y: &[f32]) -> (f32, f32) {
    let p = dot(x, x);
    if p < 0.005 {
        return (0., 0.);
    }
    let d = dot(x, y);
    (d / p, d * d / (p * dot(y, y)).max(1e-10))
}

// Pre-emphasis gives transients more weight than steady voiced harmonics.
fn whiten(x: &[f32]) -> Block {
    let mut w = [0.; CHUNK_SAMPLES];
    for i in 1..CHUNK_SAMPLES {
        w[i] = x[i] - 0.9 * x[i - 1];
    }
    w
}

// Second differences isolate fine detail even on nearly periodic input.
fn differences(x: &[f32]) -> Block {
    let mut d = [0.; CHUNK_SAMPLES];
    for i in 2..CHUNK_SAMPLES {
        d[i] = x[i] - 2. * x[i - 1] + x[i - 2];
    }
    d
}

// Sparse search at full delay resolution. Always verify the winning
// position with the entire block before updating the filter or microphone.
fn best_delay(y: &Block, samples: &[f32]) -> usize {
    let mut best = 0.;
    let mut at = 0;
    for (delay, window) in samples.windows(CHUNK_SAMPLES).enumerate() {
        let mut dot = 0.;
        let mut power = 0.;
        for i in (1..CHUNK_SAMPLES).step_by(4) {
            let x = window[i] - 0.9 * window[i - 1];
            dot += x * y[i];
            power += x * x;
        }
        if power > 0.001 && dot * dot > best * power {
            best = dot * dot / power;
            at = delay;
        }
    }
    at
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wave(i: usize) -> f32 {
        let t = i as f32 / 16000.;
        0.3 * (t * (1725. + 5800. * t)).sin() + 0.09 * (t * 4335.).cos()
    }

    #[test]
    fn delay_gain_and_polarity_are_estimated_from_rendered_sound() {
        for rate in [16000, 22050, 24000, 44100, 48000] {
            let mut reference = Reference::default();
            let audio: Vec<_> = (0..rate)
                .map(|i| wave((i as usize * 16000) / rate as usize))
                .collect();
            for part in audio.chunks(137) {
                reference.render(part, rate);
            }
            let mut played = Filter::default();
            assert!(reference.snapshot(&mut played));
            for lag in [0, 653, 1600, HISTORY - CHUNK_SAMPLES] {
                let at = SAMPLE_RATE as usize - CHUNK_SAMPLES - lag;
                let mut mic: Vec<_> = (at..at + CHUNK_SAMPLES)
                    .map(|i| (audio[i * rate as usize / 16000] * -12000.) as i16)
                    .collect();
                played.subtract(&mut mic);
                assert!(mic.iter().all(|s| s.abs() <= 1), "rate={rate} lag={lag}");
            }
            reference.clear();
            assert!(!reference.snapshot(&mut played));
        }
    }

    #[test]
    fn constant_input_with_a_small_amount_of_noise_does_not_count_as_echo() {
        let mut reference = Reference::default();
        let mut filter = Filter::default();
        reference.render(&[0.25; CHUNK_SAMPLES], SAMPLE_RATE);
        assert!(reference.snapshot(&mut filter));
        let mut mic = [1234; CHUNK_SAMPLES];
        mic[1] += 15;
        let original = mic;
        filter.subtract(&mut mic);
        assert_eq!(mic, original);
        assert!(filter.next.is_none());
    }

    #[test]
    fn follow_confirmed_delay_only_while_mixed_speech_still_matches() {
        let mut reference = Reference::default();
        let mut filter = Filter::default();
        let audio: Vec<_> = (0..HISTORY).map(wave).collect();
        reference.render(&audio, SAMPLE_RATE);
        // A real 20 ms capture may arrive several output callbacks late.
        assert!(reference.snapshot(&mut filter));
        for i in 0..4 {
            let start = 511 + i * CHUNK_SAMPLES;
            let voice: Vec<_> = (0..CHUNK_SAMPLES)
                .map(|j| {
                    if i < 2 {
                        0
                    } else {
                        ((j as f32 * 0.62).sin() * 4500.) as i16
                    }
                })
                .collect();
            let mut mic: Vec<_> = voice
                .iter()
                .zip(&audio[start..])
                .map(|(&s, &x)| if i == 3 { s } else { s + (x * 10000.) as i16 })
                .collect();
            filter.subtract(&mut mic);
            let limit = if i == 3 { 0 } else { 170 };
            assert!(
                mic.iter().zip(&voice).all(|(a, b)| (a - b).abs() <= limit),
                "chunk {i}"
            );
        }
        assert!(filter.next.is_none());
    }

    #[test]
    fn preserve_independent_and_overlapping_speech_and_forget_old_audio() {
        let mut reference = Reference::default();
        let audio: Vec<_> = (0..HISTORY).map(wave).collect();
        reference.render(&audio, SAMPLE_RATE);
        let mut played = Filter::default();
        assert!(reference.snapshot(&mut played));
        let voice: Vec<_> = (0..CHUNK_SAMPLES)
            .map(|i| ((i as f32 * 0.47).sin() * 840.) as i16)
            .collect();
        let mut solo = voice.clone();
        played.subtract(&mut solo);
        assert_eq!(voice, solo);
        let mut mix: Vec<_> = voice
            .iter()
            .zip(&audio[831..])
            .map(|(s, x)| *s + (x * 13000.) as i16)
            .collect();
        played.subtract(&mut mix);
        assert!(mix.iter().zip(&voice).all(|(y, x)| (y - x).abs() < 100));
        reference.render(&vec![0.; HISTORY], SAMPLE_RATE);
        assert!(!reference.snapshot(&mut played));
    }

    fn noise(seed: &mut u32) -> f32 {
        *seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        *seed as i32 as f32 / i32::MAX as f32
    }

    // Changing pitch, voiced harmonics, and bursts of coloured breath noise.
    fn speech(n: usize, mut seed: u32, pitch: f32, breath: f32) -> Vec<f32> {
        let (mut phase, mut filtered) = (0_f32, 0.);
        (0..n)
            .map(|i| {
                let t = i as f32 / SAMPLE_RATE as f32;
                phase +=
                    std::f32::consts::TAU * (pitch + 24. * (15. * t).sin()) / SAMPLE_RATE as f32;
                let voiced = phase.sin() + 0.6 * (3. * phase).sin() + 0.35 * (8. * phase).cos();
                let envelope = (t * 31.).cos();
                filtered = 0.57 * filtered + noise(&mut seed);
                (0.11 + 0.055 * (t * 24.).sin())
                    * (voiced * (0.7 + 0.3 * envelope) + breath * filtered * (1.0 - 0.5 * envelope))
            })
            .collect()
    }

    fn interpolate(x: &[f32], pos: f64) -> f32 {
        let i = pos as usize;
        x[i] + (x[i + 1] - x[i]) * pos.fract() as f32
    }

    #[test]
    fn confirmed_delay_does_not_override_the_gain_limit() {
        let mut reference = Reference::default();
        let mut filter = Filter::default();
        let mut seed = 31;
        for gain in [24000., 24000., 48000.] {
            let block: Block = std::array::from_fn(|_| noise(&mut seed) * 0.1);
            reference.render(&block, SAMPLE_RATE);
            assert!(reference.snapshot(&mut filter));
            let original = block.map(|x| (gain * x).round() as i16);
            let mut mic = original;
            filter.subtract(&mut mic);
            if gain > MAX_GAIN {
                assert_eq!(mic, original);
            } else {
                assert!(mic.iter().all(|s| s.abs() <= 1));
            }
        }
    }

    #[test]
    fn device_gain_change_scales_all_reflections_without_hiding_new_speech() {
        // Even with a fixed room response a headset limiter can change
        // levels during a single syllable. Three hot 20 ms frames would
        // otherwise trigger barge-in on the assistant's own answer.
        let mut reference = Reference::default();
        let mut filter = Filter::default();
        let n = CHUNK_SAMPLES;
        let far = speech(72 * n, 352, 183., 0.67);
        let near = speech(72 * n, 154, 211., 0.62);
        let mut longest = 0;
        let mut streak = 0;
        let mut heard = 0;
        for i in 0..72 {
            let at = i * n;
            reference.render(&far[at..at + n], SAMPLE_RATE);
            if i < 6 {
                continue;
            }
            let level = [0.23, 0.97, 0.32, 0.78][(i / 4) % 4];
            let talking = (40..50).contains(&i);
            let mut mic: [i16; CHUNK_SAMPLES] = std::array::from_fn(|j| {
                let pos = at + j - 5 * n;
                let feedback = level * (far[pos] + 0.25 * far[pos - 208]);
                let own = if talking { near[at + j] } else { 0. };
                ((feedback + own) * i16::MAX as f32).round() as i16
            });
            assert!(reference.snapshot(&mut filter));
            filter.subtract(&mut mic);
            let output = mic.map(|s| s as f32 / i16::MAX as f32);
            if talking {
                streak = 0;
                let voice = &near[at..at + n];
                if dot(&output, voice) > 0.70 * dot(voice, voice) {
                    heard += 1;
                }
            } else if dot(&output, &output) > (n as f32) * 0.02_f32.powi(2) {
                streak += 1;
                longest = longest.max(streak);
            } else {
                streak = 0;
            }
        }
        assert!(longest < 3, "false barge-in after {longest} frames");
        assert!(heard >= 9, "only {heard} voice frames survived");
    }

    #[test]
    fn fractional_render_clock_survives_uneven_callbacks() {
        for rate in [8000, 11025, 22050, 44100, 48000, 192000] {
            let mut reference = Reference::default();
            let mut filter = Filter::default();
            let mut seed = 17;
            let audio: Vec<_> = (0..rate / 10).map(|_| noise(&mut seed)).collect();
            for piece in audio.chunks(37) {
                reference.render(piece, rate);
            }
            assert!(reference.snapshot(&mut filter));
            let n = (audio.len() - 1) * SAMPLE_RATE as usize / rate as usize + 1;
            assert_eq!(filter.base as usize, n);
            for (i, x) in filter.history.linear[HISTORY - n..].iter().enumerate() {
                let pos = i as f64 * rate as f64 / SAMPLE_RATE as f64;
                let want = if pos.fract() == 0. {
                    audio[pos as usize]
                } else {
                    interpolate(&audio, pos)
                };
                assert!((x - want).abs() < 1e-5, "rate={rate}, sample={i}");
            }
        }
    }

    #[test]
    fn similar_pitch_alone_must_not_establish_a_room_path() {
        let n = 24 * CHUNK_SAMPLES;
        for breath in [0.18, 1.] {
            let far = speech(n + HISTORY, 1, 172., breath);
            let near = speech(n, 77, 165., breath);
            let mut reference = Reference::default();
            let mut filter = Filter::default();
            reference.render(&far[..HISTORY], SAMPLE_RATE);
            for (played, spoken) in far[HISTORY..]
                .chunks(CHUNK_SAMPLES)
                .zip(near.chunks(CHUNK_SAMPLES))
            {
                reference.render(played, SAMPLE_RATE);
                assert!(reference.snapshot(&mut filter));
                let original: [i16; CHUNK_SAMPLES] =
                    std::array::from_fn(|i| (13500. * spoken[i]) as i16);
                let mut mic = original;
                filter.subtract(&mut mic);
                assert_eq!(mic, original);
            }
        }
    }

    #[test]
    fn reverberant_room_with_clock_drift_noise_and_double_talk() {
        for (rate, drift, roll_off, near_from) in [
            (16000, 0., false, 35),
            (44100, 0.000135, false, 35),
            (48000, -0.000110, false, 35),
            (44100, 0.000135, true, 35),
            (48000, 0.000100, false, 0),
        ] {
            let step = rate as f64 / SAMPLE_RATE as f64;
            let n = 100 * CHUNK_SAMPLES;
            let breath = if roll_off { 0.5 } else { 1. };
            let far = speech(n + HISTORY + 2, 1, 172., breath);
            let near = speech(n, 77, 213., breath);
            let rendered: Vec<_> = (0..((n + HISTORY) as f64 * step) as usize)
                .map(|i| interpolate(&far, i as f64 / step))
                .collect();
            // Delays in capture samples. Five discrete reflections followed
            // by 80 quieter scatterers with an exponential decay.
            let mut paths = vec![
                (0., 1.),
                (34.6, -0.56),
                (91.4, 0.44),
                (176.2, 0.34),
                (287.8, -0.27),
                (552.0, 0.22),
            ];
            let mut seed = 42;
            for k in 0..80 {
                let lag = 60. + 15. * k as f64 + 7. * noise(&mut seed) as f64;
                paths.push((lag, 0.080 * noise(&mut seed) * (-lag as f32 / 560.).exp()));
            }
            let mut reference = Reference::default();
            let mut filter = Filter::default();
            let mut from = 0;
            let (mut first, mut second) = (0., 0.);
            let mut error = [0f64; 4];
            let mut echo = error;
            let (mut projection, mut voice) = (0., 0.);
            for block in 0..100 {
                // The number of samples available when capture arrives
                // varies by up to 9 ms, independent of the acoustic delay.
                let start = block * CHUNK_SAMPLES;
                let to =
                    ((HISTORY + start + CHUNK_SAMPLES - block * 71 % 149) as f64 * step) as usize;
                for piece in rendered[from..to].chunks(131) {
                    reference.render(piece, rate);
                }
                from = to;
                let section = match block {
                    0..=4 => 0,   // First 100 ms
                    5..=34 => 1,  // Far end alone unless both started together
                    35..=64 => 2, // Both speaking
                    65..=84 => 3, // Recovery
                    _ => 4,       // Near end alone, speaker still rendering
                };
                let mut desired = [0i16; CHUNK_SAMPLES];
                let mut mic = desired;
                for j in 0..CHUNK_SAMPLES {
                    let i = start + j;
                    let pos = (HISTORY + i) as f64 - 1031.45 + i as f64 * drift;
                    let local = if (near_from..=64).contains(&block) || section == 4 {
                        (near[i] * 13000.) as i16
                    } else {
                        0
                    };
                    desired[j] = local + (noise(&mut seed) * 95.) as i16;
                    mic[j] = desired[j];
                    if section != 4 {
                        let reflected = paths
                            .iter()
                            .map(|&(delay, g)| g * interpolate(&rendered, (pos - delay) * step))
                            .sum::<f32>();
                        let speaker = if roll_off {
                            first = 0.5 * (first + reflected);
                            second = 0.5 * (second + first);
                            second
                        } else {
                            reflected
                        };
                        let feedback = (speaker * 9200.) as i16;
                        mic[j] += feedback;
                        echo[section] += f64::from(feedback).powi(2);
                    }
                }
                assert!(reference.snapshot(&mut filter));
                filter.subtract(&mut mic);
                if section == 4 {
                    assert_eq!(mic, desired);
                    continue;
                }
                for j in 0..CHUNK_SAMPLES {
                    // Count any damage to the user's speech as error too.
                    error[section] += (f64::from(mic[j]) - f64::from(desired[j])).powi(2);
                    if section == 2 {
                        let local = f64::from((near[start + j] * 13000.) as i16);
                        voice += local * local;
                        projection += f64::from(mic[j]) * local;
                    }
                }
            }
            let db: [f64; 4] = std::array::from_fn(|i| 10. * (echo[i] / error[i]).log10());
            let gain = projection / voice;
            eprintln!("{rate} Hz, roll-off={roll_off}, near from block {near_from}, echo reduction {db:.2?} dB, near-end gain {gain:.3}");
            if near_from == 0 {
                assert!(db[1] > 4., "rate={rate}, dB={db:?}");
            } else if roll_off {
                assert!(db[1] > 10., "rate={rate}, dB={db:?}");
            } else {
                assert!(db[0] > 0.5 && db[1] > 14., "rate={rate}, dB={db:?}");
            }
            assert!(db[2] > 9. && db[3] > 12., "rate={rate}, dB={db:?}");
            assert!((gain - 1.).abs() < 0.04, "rate={rate}, gain={gain}");
        }
    }
}
