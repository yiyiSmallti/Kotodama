//! The light round the screen.
//!
//! While nobody talks there is a line one pixel wide. While somebody does, it breathes with the
//! voice: the person's comes in at the bottom and runs up both sides, the model's starts at the
//! island and runs down. While the model works, one light travels round.
//!
//! The two lights are Border Beam by Jakub Antalik (<https://libraries.dev>, MIT, see
//! `THIRD-PARTY.md`), redrawn without a browser: its `pulse-inner` and its `md`, in one plain
//! colour and stretched to the size of a screen.

use std::f64::consts::TAU;

use crate::paint::{mix, Bitmap};

/// The nine patches of light that breathe: where each sits, in shares of the screen, its half
/// width and height, whose turn it is to be bright, and which clock moves it.
struct Patch {
    at: [f32; 2],
    half: [f32; 2],
    side: usize,
    clock: usize,
}
const fn patch(x: f32, y: f32, w: f32, h: f32, side: usize, clock: usize) -> Patch {
    // The original is made for cards; a screen needs larger ones.
    Patch {
        at: [x / 100.0, y / 100.0],
        half: [w * 4.0, h * 5.0],
        side,
        clock,
    }
}
const PATCHES: [Patch; 9] = [
    patch(33.0, -7.4, 70.0, 40.0, 0, 0),
    patch(12.0, -5.0, 60.0, 35.0, 0, 1),
    patch(2.1, 68.3, 40.0, 70.0, 2, 2),
    patch(2.1, 68.3, 20.0, 35.0, 2, 0),
    patch(74.4, 100.0, 180.0, 32.0, 3, 1),
    patch(55.0, 100.0, 85.0, 26.0, 3, 2),
    patch(93.9, 0.0, 74.0, 32.0, 1, 0),
    patch(100.0, 27.1, 26.0, 42.0, 1, 1),
    patch(100.0, 27.1, 52.0, 48.0, 1, 2),
];

/// How far in from the edge the light reaches, and how it fades on the way.
const DEEP: f32 = 14.0;
const FALL: [f32; 9] = [1.0, 0.74, 0.52, 0.345, 0.21, 0.115, 0.05, 0.013, 0.0];
/// How round it takes the corners.
const ROUND: f32 = 12.0;
/// The travelling light, by the share of its turn: how much of it there is, how much of that is
/// white, and a gleam on top.
const TURN: [[f32; 2]; 9] = [
    [0.30, 0.0],
    [0.36, 0.1],
    [0.44, 0.35],
    [0.52, 1.0],
    [0.80, 1.0],
    [0.86, 0.35],
    [0.92, 0.1],
    [0.95, 0.0],
    [1.0, 0.0],
];
const CORE: [[f32; 2]; 9] = [
    [0.54, 0.0],
    [0.57, 0.1],
    [0.60, 0.3],
    [0.63, 0.6],
    [0.66, 0.75],
    [0.69, 0.6],
    [0.72, 0.3],
    [0.75, 0.1],
    [0.78, 0.0],
];
const GLEAM: [[f32; 2]; 13] = [
    [0.58, 0.0],
    [0.62, 0.03],
    [0.65, 0.08],
    [0.67, 0.2],
    [0.69, 0.45],
    [0.70, 0.85],
    [0.705, 0.85],
    [0.715, 0.45],
    [0.73, 0.2],
    [0.75, 0.08],
    [0.78, 0.03],
    [0.82, 0.0],
    [1.0, 0.0],
];
/// The light is worked out this often along the edge, in logical pixels, and is smooth between.
const EVERY: f32 = 8.0;

const RING: usize = 200;
/// Seconds between two entries of the ring.
const STEP: f32 = 0.01;
/// Seconds a voice needs from one end of the border to the other.
const TRAVEL: f32 = 0.5;

/// What the border looks like at one moment.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Edge {
    /// The thin line, and how strong it is.
    pub line: [u8; 3],
    pub thin: f32,
    /// The colour of the lights.
    pub color: [u8; 3],
    /// How strong the breathing light is, and each of its patches.
    pub pulse: f32,
    pub levels: [f32; 9],
    /// Seconds on the clock it breathes by.
    pub time: f64,
    /// How strong the travelling light is, and how much of its turn it has made.
    pub beam: f32,
    pub turn: f32,
}

/// How loud the two were a moment ago.
pub struct Voices {
    you: [f32; RING],
    it: [f32; RING],
    head: usize,
    left: f32,
    last: [f32; 2],
}

impl Default for Voices {
    fn default() -> Self {
        Self {
            you: [0.0; RING],
            it: [0.0; RING],
            head: 0,
            left: 0.0,
            last: [0.0; 2],
        }
    }
}

impl Voices {
    pub fn push(&mut self, dt: f32, you: f32, it: f32) {
        self.left += dt;
        let k = ((self.left / STEP) as usize).min(60);
        for i in 1..=k {
            let f = i as f32 / k as f32;
            self.head = (self.head + 1) % RING;
            self.you[self.head] = mix(self.last[0], you, f);
            self.it[self.head] = mix(self.last[1], it, f);
        }
        if k > 0 {
            self.left = (self.left - k as f32 * STEP).min(STEP);
            self.last = [you, it];
        }
    }

    fn ago(&self, h: &[f32; RING], t: f32) -> f32 {
        let t = (t / STEP).clamp(0.0, (RING - 3) as f32);
        let i = t as usize;
        let at = self.head + 2 * RING;
        mix(h[(at - i) % RING], h[(at - i - 1) % RING], t - i as f32)
    }

    /// How loud it is at each patch: the further away, the later it hears the voice. `calm`
    /// lights all of them at once.
    pub fn levels(&self, [w, h]: [f32; 2], calm: bool) -> [f32; 9] {
        PATCHES.map(|p| {
            let (x, y) = (p.at[0].clamp(0.0, 1.0) * w, p.at[1].clamp(0.0, 1.0) * h);
            // The way along the edge to the middle of the bottom, where the person is.
            let side = (x - w / 2.0).abs();
            let way = if y >= h {
                side
            } else if y <= 0.0 {
                w + h - side
            } else {
                side + h - y
            };
            let u = way / (w + h);
            let travel = if calm { 0.0 } else { TRAVEL };
            let you = self.ago(&self.you, travel * u);
            you.max(self.ago(&self.it, travel * (1.0 - u)))
        })
    }
}

/// Where the sheet of one side lies on a monitor of `size`: x, y, width, height, all in device
/// pixels. The sides are top, right, bottom and left.
pub fn sheet(side: usize, size: [u32; 2], density: f32) -> [i32; 4] {
    let [w, h] = size.map(|v| v as i32);
    let d = (DEEP * density).round() as i32;
    match side {
        0 => [0, 0, w, d],
        1 => [w - d, d, d, h - 2 * d],
        2 => [0, h - d, w, d],
        _ => [0, d, d, h - 2 * d],
    }
}

fn fall(far: f32) -> f32 {
    let x = (far / DEEP * 8.0).clamp(0.0, 8.0);
    let i = (x as usize).min(7);
    mix(FALL[i], FALL[i + 1], x - i as f32)
}

/// The value of a gradient at `x`; before its first stop it is nothing.
fn along(stops: &[[f32; 2]], x: f32) -> f32 {
    let i = stops.partition_point(|s| s[0] <= x);
    if i == 0 {
        return 0.0;
    }
    let [x0, a] = stops[i - 1];
    stops
        .get(i)
        .map_or(a, |[x1, b]| a + (b - a) * (x - x0) / (x1 - x0))
}

/// The lights at one spot, before they fade inwards.
#[derive(Clone, Copy, Default)]
struct Spot {
    /// Of the breathing light: on the edge, and inside of it.
    ring: f32,
    inner: f32,
    turn: f32,
    core: f32,
    gleam: f32,
}
impl Spot {
    fn mix(a: &Self, b: &Self, k: f32) -> Self {
        Self {
            ring: mix(a.ring, b.ring, k),
            inner: mix(a.inner, b.inner, k),
            turn: mix(a.turn, b.turn, k),
            core: mix(a.core, b.core, k),
            gleam: mix(a.gleam, b.gleam, k),
        }
    }
}

/// The lights of one [`Edge`], worked out for a screen of `size` logical pixels.
struct Lights<'a> {
    e: &'a Edge,
    size: [f32; 2],
    /// Middle and half size of every patch right now, and how bright it is.
    now: [([f32; 2], [f32; 2], f32); 9],
}

impl<'a> Lights<'a> {
    fn new(e: &'a Edge, size: [f32; 2]) -> Self {
        // Everything swings between two values, each by a clock of its own.
        let swing = |a: f64, b: f64, period: f64, late: f64| {
            (a + (b - a) * (1.0 - ((e.time - late) / period * TAU).cos()) / 2.0) as f32
        };
        let wide = [
            swing(0.72, 1.308, 2.34, 0.0),
            swing(1.28, 0.762, 2.86, 0.0),
            swing(0.832, 1.322, 2.548, 0.0),
        ];
        let high = [
            swing(1.252, 0.762, 3.276, 0.0),
            swing(0.776, 1.294, 2.106, 0.0),
            swing(1.21, 0.72, 3.64, 0.0),
        ];
        let right = [
            swing(-33.0, 29.7, 3.04, 0.0),
            swing(26.4, -29.7, 3.572, 0.0),
            swing(-19.8, 33.0, 2.755, 0.0),
        ];
        let down = [
            swing(18.15, -23.1, 3.04, 0.0),
            swing(-33.0, 21.45, 3.572, 0.0),
            swing(-28.05, 14.85, 2.755, 0.0),
        ];
        let tall = swing(0.66, 1.34, 2.4, 0.0);
        let bright = [
            swing(0.52, 1.0, 1.9, 0.0),
            swing(0.52, 1.0, 2.508, 0.532),
            swing(0.52, 1.0, 1.596, 1.045),
            swing(0.52, 1.0, 3.002, 1.577),
        ];
        let now = std::array::from_fn(|i| {
            let (p, c) = (&PATCHES[i], PATCHES[i].clock);
            let at = [
                p.at[0] * size[0] + 3.0 * right[c],
                p.at[1] * size[1] + 3.0 * down[c],
            ];
            let half = [p.half[0] * wide[c], p.half[1] * high[c] * tall];
            (at, half, e.levels[i] * bright[p.side])
        });
        Self { e, size, now }
    }

    fn at(&self, x: f32, y: f32) -> Spot {
        let mut spot = Spot::default();
        if self.e.pulse > 0.0 {
            // What shows through all patches, on the edge and inside.
            let (mut ring, mut inner) = (0.6, 0.84);
            for (at, half, light) in &self.now {
                let (dx, dy) = ((x - at[0]) / half[0], (y - at[1]) / half[1]);
                let a = light * (1.0 - (dx * dx + dy * dy).sqrt()).max(0.0);
                ring *= 1.0 - a;
                inner *= 1.0 - 0.8 * a;
            }
            (spot.ring, spot.inner) = (1.0 - ring, 1.0 - inner);
        }
        if self.e.beam > 0.0 {
            let [w, h] = self.size;
            let angle = (x - w / 2.0).atan2(h / 2.0 - y) / std::f32::consts::TAU;
            let turn = (angle - self.e.turn).rem_euclid(1.0);
            spot.turn = along(&TURN, turn);
            spot.core = along(&CORE, turn);
            spot.gleam = along(&GLEAM, turn);
        }
        spot
    }

    /// Everything over one another at one pixel: `edge` of it lies on the outermost logical
    /// pixel, `fall` is how much of the light is left this far inside.
    fn pixel(&self, s: &Spot, edge: f32, fall: f32) -> [u8; 4] {
        let e = self.e;
        // Shares of the thin line, the colour and white.
        let mut lit = [0.0f32; 3];
        let mut over = |line: f32, color: f32, white: f32| {
            let rest = 1.0 - line - color - white;
            lit = [
                lit[0] * rest + line,
                lit[1] * rest + color,
                lit[2] * rest + white,
            ];
        };
        over(e.thin * edge, 0.0, 0.0);
        over(0.0, e.pulse * 0.5 * fall * s.inner, 0.0);
        over(0.0, e.pulse * edge * s.ring, 0.0);
        over(0.0, e.pulse * edge * 0.363, 0.0);
        over(0.0, e.beam * 0.31 * fall * s.turn, 0.0);
        let ring = e.beam * 0.8 * edge * s.turn;
        over(0.0, ring * (1.0 - s.core), ring * s.core);
        over(0.0, 0.0, e.beam * 0.133 * edge * s.gleam);
        let mix =
            |i: usize| lit[0] * e.line[i] as f32 + lit[1] * e.color[i] as f32 + lit[2] * 255.0;
        let all = (lit[0] + lit[1] + lit[2]) * 255.0;
        [mix(2), mix(1), mix(0), all].map(|v| (v + 0.5) as u8)
    }
}

impl Edge {
    /// True if there is nothing to be seen of it.
    pub fn dark(&self) -> bool {
        self.thin <= 0.0 && self.pulse <= 0.0 && self.beam <= 0.0
    }

    /// Draws one side into its [`sheet`].
    pub fn paint(&self, out: &mut Bitmap, side: usize, size: [u32; 2], density: f32) {
        let k = density;
        let [x0, y0, pw, ph] = sheet(side, size, k);
        let (pw, ph) = (pw.max(1) as u32, ph.max(1) as u32);
        out.clear(pw, ph);
        let [w, h] = size.map(|v| v as f32 / k);
        let lights = Lights::new(self, [w, h]);
        let flat = side == 0 || side == 2;
        let (long, deep, from) = if flat { (pw, ph, x0) } else { (ph, pw, y0) };
        // `far` in from the edge, `q` along it.
        let spot = |q: f32, far: f32| match side {
            0 => lights.at(q, far),
            1 => lights.at(w - far, q),
            2 => lights.at(q, h - far),
            _ => lights.at(far, q),
        };
        let first = from as f32 / k;
        let marks: Vec<[Spot; 2]> = (0..(long as f32 / k / EVERY) as usize + 2)
            .map(|i| [0.0, DEEP].map(|far| spot(first + i as f32 * EVERY, far)))
            .collect();
        let row: Vec<[Spot; 2]> = (0..long)
            .map(|n| {
                let q = (n as f32 + 0.5) / k / EVERY;
                let i = q as usize;
                [0, 1].map(|d| Spot::mix(&marks[i][d], &marks[i + 1][d], q - i as f32))
            })
            .collect();
        // Inside of the thin line there is one colour, and only its strength differs.
        let dye: Vec<[u8; 4]> = (0..=255)
            .map(|a| {
                let [r, g, b] = self.color.map(|c| ((c as u32 * a + 127) / 255) as u8);
                [b, g, r, a as u8]
            })
            .collect();
        let (pulse, beam) = (self.pulse * 0.5, self.beam * 0.31);
        let lit = pulse > 0.0 || beam > 0.0;
        for m in 0..deep {
            let far = (m as f32 + 0.5) / k;
            let edge = (k - m as f32).clamp(0.0, 1.0);
            let left = fall(far);
            if edge <= 0.0 && !lit {
                break;
            }
            for (n, [near, inside]) in row.iter().enumerate() {
                let c = if edge > 0.0 {
                    lights.pixel(&Spot::mix(near, inside, far / DEEP), edge, left)
                } else {
                    let a = pulse * left * mix(near.inner, inside.inner, far / DEEP);
                    let b = beam * left * near.turn;
                    dye[((a + b - a * b) * 255.0 + 0.5) as usize & 255]
                };
                let n = n as u32;
                let (x, y) = match side {
                    0 => (n, m),
                    1 => (pw - 1 - m, n),
                    2 => (n, ph - 1 - m),
                    _ => (m, n),
                };
                let i = ((y * pw + x) * 4) as usize;
                out.px[i..i + 4].copy_from_slice(&c);
            }
        }
        if flat {
            for right in [false, true] {
                corner(out, &lights, side == 2, right, k);
            }
        }
    }
}

/// One of the round corners, at the end of the upper or the lower sheet.
fn corner(out: &mut Bitmap, lights: &Lights, low: bool, right: bool, k: f32) {
    let [w, h] = lights.size;
    let place = |dx: f32, dy: f32| {
        [
            if right { w - dx } else { dx },
            if low { h - dy } else { dy },
        ]
    };
    let ends = [[0.0, 0.0], [DEEP, 0.0], [0.0, DEEP], [DEEP, DEEP]].map(|[dx, dy]| {
        let [x, y] = place(dx, dy);
        lights.at(x, y)
    });
    let deep = out.h.min(out.w / 2);
    for m in 0..deep {
        for n in 0..deep {
            // How far the pixel is from both edges, and from the round line between them.
            let (dx, dy) = ((n as f32 + 0.5) / k, (m as f32 + 0.5) / k);
            let far = if dx < ROUND && dy < ROUND {
                ROUND - (ROUND - dx).hypot(ROUND - dy)
            } else {
                dx.min(dy)
            };
            let body = (far * k + 0.5).clamp(0.0, 1.0);
            let edge = body - ((far - 1.0) * k + 0.5).clamp(0.0, 1.0);
            let left = 1.0 - (1.0 - fall(dx)) * (1.0 - fall(dy));
            let (u, v) = (dx / DEEP, dy / DEEP);
            let [upper, lower] = [[0, 1], [2, 3]].map(|[a, b]| Spot::mix(&ends[a], &ends[b], u));
            let c = lights.pixel(&Spot::mix(&upper, &lower, v), edge, left * body);
            let x = if right { out.w - 1 - n } else { n };
            let y = if low { out.h - 1 - m } else { m };
            let i = ((y * out.w + x) * 4) as usize;
            out.px[i..i + 4].copy_from_slice(&c);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIZE: [f32; 2] = [1440.0, 900.0];
    const COLOR: [u8; 3] = [156, 203, 255];
    const REST: Edge = Edge {
        line: [196, 206, 220],
        thin: 0.3,
        color: COLOR,
        pulse: 0.0,
        levels: [0.0; 9],
        time: 0.0,
        beam: 0.0,
        turn: 0.0,
    };

    fn talk(secs: f32, you: f32, it: f32) -> Voices {
        let mut v = Voices::default();
        for _ in 0..(secs * 100.0) as usize {
            v.push(0.01, you, it);
        }
        v
    }

    #[test]
    fn your_voice_runs_up_and_its_voice_runs_down() {
        // One patch at the bottom, near the middle, and one at the top.
        const BOTTOM: usize = 5;
        const TOP: usize = 0;
        let v = talk(0.1, 1.0, 0.0).levels(SIZE, false);
        assert!(v[BOTTOM] > 0.7 && v[TOP] == 0.0, "{v:?}");
        assert!(talk(0.7, 1.0, 0.0)
            .levels(SIZE, false)
            .iter()
            .all(|l| *l > 0.99));
        let v = talk(0.1, 0.0, 1.0).levels(SIZE, false);
        assert!(v[TOP] > 0.7 && v[BOTTOM] == 0.0, "{v:?}");
        // Calm: all of them at the same time.
        assert!(talk(0.1, 1.0, 0.0)
            .levels(SIZE, true)
            .iter()
            .all(|l| *l > 0.99));
    }

    #[test]
    fn a_thin_line_at_rest_and_nothing_when_nobody_listens() {
        let mut b = Bitmap::default();
        for side in 0..4 {
            Edge { thin: 0.0, ..REST }.paint(&mut b, side, [1440, 900], 1.0);
            assert!(b.px.iter().all(|p| *p == 0));
            let [.., w, h] = sheet(side, [1440, 900], 1.0);
            assert_eq!([b.w as i32, b.h as i32], [w, h]);
        }
        assert!(Edge { thin: 0.0, ..REST }.dark() && !REST.dark());
        REST.paint(&mut b, 0, [1440, 900], 1.0);
        let alpha = |y: usize| b.px[(y * 1440 + 700) * 4 + 3];
        assert_eq!([alpha(0), alpha(1), alpha(2)], [77, 0, 0]);
        // One and a half device pixels.
        REST.paint(&mut b, 0, [1440, 900], 1.5);
        let alpha = |y: usize| b.px[(y * 1440 + 700) * 4 + 3];
        assert_eq!([alpha(0), alpha(1), alpha(2)], [77, 38, 0]);
    }

    #[test]
    fn one_plain_colour_that_gets_louder() {
        let mut b = Bitmap::default();
        let mut sum = [0; 2];
        for (sum, level) in sum.iter_mut().zip([0.1, 1.0]) {
            let e = Edge {
                thin: 0.0,
                pulse: 0.8,
                levels: [level; 9],
                ..REST
            };
            for side in 0..4 {
                e.paint(&mut b, side, [1440, 900], 1.0);
                for p in b.px.chunks(4) {
                    *sum += p[3] as u32;
                    // Whatever its strength, the colour is the same.
                    for (c, full) in p[..3].iter().zip([255.0, 203.0, 156.0]) {
                        assert!(
                            (*c as f32 - full * p[3] as f32 / 255.0).abs() < 1.6,
                            "{p:?}"
                        );
                    }
                }
            }
        }
        assert!(sum[1] > sum[0] * 6 / 5, "{sum:?}");
    }

    #[test]
    fn the_light_goes_round_without_a_gap() {
        // What two neighbouring sheets show where they meet fits together.
        let e = Edge {
            pulse: 0.8,
            levels: [0.6; 9],
            time: 3.3,
            beam: 0.5,
            turn: 0.3,
            ..REST
        };
        let mut b = [(); 4].map(|_| Bitmap::default());
        for (side, b) in b.iter_mut().enumerate() {
            e.paint(b, side, [1440, 900], 1.0);
        }
        let see = |side: usize, x: u32, y: u32| {
            let i = ((y * b[side].w + x) * 4 + 3) as usize;
            b[side].px[i] as i32
        };
        for n in 0..14 {
            assert!((see(0, n, 13) - see(3, n, 0)).abs() < 5, "upper left, {n}");
            assert!(
                (see(0, 1426 + n, 13) - see(1, n, 0)).abs() < 5,
                "upper right, {n}"
            );
            assert!((see(2, n, 0) - see(3, n, 871)).abs() < 5, "lower left, {n}");
            assert!(
                (see(2, 1426 + n, 0) - see(1, n, 871)).abs() < 5,
                "lower right, {n}"
            );
        }
        assert_eq!(see(0, 0, 0), 0, "round corners");
    }

    #[test]
    fn the_travelling_light_moves_clockwise() {
        // The brightest spot of the upper edge.
        let mut b = Bitmap::default();
        let mut at = |turn: f32| {
            Edge {
                thin: 0.0,
                beam: 1.0,
                turn,
                ..REST
            }
            .paint(&mut b, 0, [1440, 900], 1.0);
            (0..1440).max_by_key(|x| b.px[x * 4]).unwrap()
        };
        let (a, b) = (at(0.30), at(0.36));
        assert!(a < b, "{a} {b}");
    }
}
