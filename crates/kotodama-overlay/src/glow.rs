//! The light in the island while somebody talks.
//!
//! This is Voice Glow by Jakub Antalik (<https://libraries.dev>, MIT, see `THIRD-PARTY.md`),
//! redrawn without a browser: its `pill` at a scale of 0.3, in one plain colour. The numbers are
//! the ones it comes to at that scale.

use std::f32::consts::TAU;

use crate::paint::{mix, shade};

/// Its seven lobes: how far beside the middle, which band of the voice drives it, and its half
/// width and height in each of the three layers.
struct Lobe {
    x: f32,
    band: usize,
    rim: [f32; 2],
    inner: [f32; 2],
    bloom: [f32; 2],
}
const fn lobe(x: f32, band: usize, rim: [f32; 2], inner: [f32; 2], bloom: [f32; 2]) -> Lobe {
    Lobe {
        x,
        band,
        rim,
        inner,
        bloom,
    }
}
const LOBES: [Lobe; 7] = [
    lobe(0.0, 0, [18.0, 16.0], [12.0, 11.0], [17.0, 46.0]),
    lobe(-4.86, 1, [13.0, 14.0], [9.0, 10.0], [13.0, 40.0]),
    lobe(4.86, 1, [13.0, 14.0], [9.0, 10.0], [13.0, 40.0]),
    lobe(-9.72, 2, [12.0, 11.0], [8.0, 8.0], [11.0, 32.0]),
    lobe(9.72, 2, [12.0, 11.0], [8.0, 8.0], [11.0, 32.0]),
    lobe(-14.58, 1, [10.0, 9.0], [7.0, 6.0], [10.0, 26.0]),
    lobe(14.58, 1, [10.0, 9.0], [7.0, 6.0], [10.0, 26.0]),
];
/// Where a lobe has faded out, in its own half widths.
const FADED: f32 = 0.62;
const BLOOM_FADED: f32 = 0.64;
/// How solid the three layers are.
const RIM: f32 = 1.39;
const INNER: f32 = 0.40;
const BLOOM: f32 = 0.89;
/// The ellipses the layers end in: half width and height.
const NEAR: [f32; 2] = [40.8, 13.4];
const FAR: [f32; 2] = [48.0, 27.3];
/// The inner light keeps to the edges.
const DEEP: f32 = 8.4;
/// How far the bloom is blurred.
const BLUR: f32 = 2.85;
/// How far a loud voice lifts it.
const BEND: f32 = 6.9;
/// The bright band along the lower edge: its strokes, by width and strength, and its blur.
const STROKES: [[f32; 2]; 4] = [[1.0, 0.16], [0.72, 0.2], [0.46, 0.26], [0.22, 0.34]];
const SOFT: f32 = 0.97;
/// It lies this far below the edge, half as wide as this.
const BELOW: f32 = 4.8;
const HALF: f32 = 40.8;

/// What the glow makes of a voice: it rises at once and falls slowly.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Voice {
    time: f32,
    level: f32,
    bands: [f32; 3],
}

fn knee(x: f32, quiet: f32) -> f32 {
    let a = (x - quiet).max(0.0) / (1.0 - quiet);
    ((1.0 - (-3.0 * a).exp()) / (1.0 - (-3.0f32).exp())).min(1.0)
}

impl Voice {
    pub fn hear(&mut self, loud: f32, dt: f32) {
        self.time += dt;
        let t = self.time;
        let follow = |a: f32, b: f32, fall: f32| {
            let slow = if b > a { 0.325 } else { fall };
            b + (a - b) * (-dt / slow).exp()
        };
        self.level = follow(self.level, knee(loud, 0.015), 0.86);
        let bands = [
            1.0,
            0.72 + 0.28 * (9.1 * t).sin(),
            0.6 + 0.4 * (13.7 * t + 2.0).sin(),
        ];
        for (band, share) in self.bands.iter_mut().zip(bands) {
            *band = follow(*band, knee(loud * share, 0.009), 0.99);
        }
    }
}

/// The value of a gradient at `x`, from its stops.
fn along(stops: &[[f32; 2]], x: f32) -> f32 {
    let i = stops.partition_point(|s| s[0] <= x);
    match (i.checked_sub(1).map(|i| stops[i]), stops.get(i)) {
        (Some([x0, a]), Some([x1, b])) => a + (b - a) * (x - x0) / (x1 - x0),
        (Some([_, a]), None) => a,
        (None, first) => first.map_or(0.0, |s| s[1]),
    }
}

/// Lays more of the colour, or more white, over what is there. Both are shares of the pixel.
fn over(under: &mut [f32; 2], color: f32, white: f32) {
    let rest = 1.0 - color - white;
    *under = [under[0] * rest + color, under[1] * rest + white];
}

/// One column of pixels: where the band runs there.
#[derive(Clone, Copy, Default)]
pub struct Column {
    /// From the middle of the island.
    x: f32,
    /// The soft values to its left and right: the left one's place, and how near the right one is.
    left: usize,
    right: f32,
    ridge: f32,
    lean: f32,
    band: f32,
}

/// One row of pixels: the soft layers there.
#[derive(Default)]
pub struct Row {
    y: f32,
    /// The inner light's share of colour and of white, and the bloom's share of colour. There is
    /// an empty one at both ends.
    soft: Vec<[f32; 3]>,
}

/// The lobes of one layer: where each is, and one over its half width and height.
struct Layer {
    lobes: [[f32; 3]; 7],
    solid: f32,
}

/// The glow at one moment, ready to be asked for single pixels.
pub struct Light {
    size: [f32; 2],
    shown: f32,
    glow: f32,
    /// How much wider and higher everything is than it was drawn.
    wide: f32,
    high: f32,
    lift: f32,
    lobes: [f32; 7],
    rim: Layer,
    /// The soft layers, as in [`Row`], one value per logical pixel.
    soft: Vec<[f32; 3]>,
    cols: usize,
    /// The band across its ridge, a quarter of a pixel apart: a halo, the colour, white.
    band: Vec<[f32; 3]>,
    ridge: f32,
}

/// Values of the band above its ridge and below it.
const ABOVE: f32 = 24.0;
const UNDER: f32 = 3.0;
const FINE: f32 = 4.0;

impl Light {
    /// The light of `voice` in an island of `size` logical pixels.
    pub fn new(voice: &Voice, size: [f32; 2], shown: f32, calm: bool) -> Self {
        let [w, h] = size;
        let breath = if calm {
            0.5
        } else {
            0.5 + 0.5 * (voice.time * TAU / 5.2).sin()
        };
        let level = voice.level;
        let all = level + (1.0 - level) * 0.18 * breath;
        let (wide, high) = (0.85 + 1.1 * all, 0.5 + 1.35 * all);
        let lift = BEND * all;
        let mut light = Self {
            size,
            shown,
            glow: 0.15 + 0.85 * all,
            wide,
            high,
            lift,
            lobes: std::array::from_fn(|i| {
                let Lobe { x, band, .. } = LOBES[i];
                (0.6 + 0.7 * voice.bands[band]) * (1.0 - (x / 21.01).powi(2))
            }),
            rim: Layer {
                lobes: [[0.0; 3]; 7],
                solid: 0.0,
            },
            soft: Vec::new(),
            cols: 0,
            band: Vec::new(),
            ridge: (0.246 * h).min((13.44 * high + lift) * 0.35),
        };
        light.rim = light.layer(|l| l.rim, 1.0, FADED);
        light.soften(w, h);
        light.draw_band(level, (0.93 * all).min(1.0));
        light
    }

    /// Nothing is lit further from the middle than this.
    pub fn reach(&self) -> f32 {
        HALF.max(FAR[0]) * self.wide
    }

    /// The lobes of one layer at a spot, `down` below the middle of their lower ends.
    fn lobes(&self, x: f32, down: f32, l: &Layer) -> f32 {
        let mut clear = 1.0;
        for [at, wide, high] in l.lobes {
            let (dx, dy) = ((x - at) * wide, down * high);
            clear *= 1.0 - l.solid * (1.0 - (dx * dx + dy * dy).sqrt()).max(0.0);
        }
        1.0 - clear
    }

    /// Makes one of the three layers ready: `solid` in the middle of a lobe, nothing at its end.
    fn layer(&self, of: impl Fn(&Lobe) -> [f32; 2], solid: f32, faded: f32) -> Layer {
        let lobes = std::array::from_fn(|i| {
            let (l, [w, h]) = (&LOBES[i], of(&LOBES[i]));
            [
                l.x * self.wide,
                1.0 / (w * self.wide * faded),
                1.0 / (h * self.high * self.lobes[i] * faded),
            ]
        });
        Layer { lobes, solid }
    }

    /// The ellipse a layer ends in.
    fn within(&self, x: f32, up: f32, [rx, ry]: [f32; 2], stops: &[[f32; 2]]) -> f32 {
        let (dx, dy) = (x / (rx * self.wide), up / (ry * self.high + self.lift));
        along(stops, (dx * dx + dy * dy).sqrt())
    }

    /// The inner light and the bloom, which are both soft enough for one value per pixel.
    fn soften(&mut self, w: f32, h: f32) {
        // As far as the lobes reach, and the blur beyond them. Both halves are alike.
        let half = (25.0 * self.wide + 9.0).min(w / 2.0 + 1.0).ceil() as usize;
        let (cols, rows) = (2 * half + 2, h.ceil() as usize);
        let mut bloom = vec![0.0; cols * rows];
        let mut soft = vec![[0.0; 3]; cols * rows];
        let inner = (INNER * self.glow * self.shown).min(1.0);
        let (near, far) = (
            self.layer(|l| l.inner, 0.46, FADED),
            self.layer(|l| l.bloom, 0.9, BLOOM_FADED),
        );
        let both = |r: usize, c: usize, put: &mut dyn FnMut(usize)| {
            put(r * cols + half + 1 + c);
            put(r * cols + half - c);
        };
        for r in 0..rows {
            let y = r as f32 + 0.5;
            let up = h - y;
            let level = (1.0 - y.min(up).max(0.0) / DEEP).max(0.0);
            for c in 0..half {
                let x = c as f32 + 0.5;
                let side = w / 2.0 - x;
                if side <= 0.0 || up <= 0.0 {
                    continue;
                }
                let b = self.lobes(x, up, &far);
                both(r, c, &mut |i| bloom[i] = b);
                let steep = (1.0 - side / DEEP).max(0.0);
                let edge = 1.0 - (1.0 - level) * (1.0 - steep);
                if edge <= 0.0 {
                    continue;
                }
                let ends = [[0.0, 1.0], [0.45, 0.5], [0.85, 0.3], [1.0, 0.0]];
                let k = inner * edge * self.within(x, up, NEAR, &ends);
                if k > 0.0 {
                    let gleam = 0.1 * shade((side.min(y).min(up) - 1.0) / 1.35);
                    let lit = self.lobes(x, up, &near);
                    let share = [k * lit * (1.0 - gleam), k * gleam, 0.0];
                    both(r, c, &mut |i| soft[i] = share);
                }
            }
        }
        blur(&mut bloom, cols, BLUR);
        let k = (BLOOM * self.glow * self.shown).min(1.0);
        for r in 0..rows {
            let up = h - r as f32 - 0.5;
            for c in 0..half {
                let ends = [[0.0, 1.0], [0.35, 0.5], [1.0, 0.0]];
                let k = k * self.within(c as f32 + 0.5, up, FAR, &ends);
                both(r, c, &mut |i| soft[i][2] = k * bloom[i]);
            }
        }
        (self.soft, self.cols) = (soft, cols);
    }

    fn draw_band(&mut self, level: f32, strong: f32) {
        let e = 0.42 * strong;
        let z = 7.77 * (1.0 + 0.35 * level);
        let stroke = |d: f32, width: f32, soft: f32| {
            shade((d.abs() - width / 2.0) / soft) - shade((d.abs() + width / 2.0) / soft)
        };
        self.band = (0..((ABOVE + UNDER) * FINE) as usize)
            .map(|i| {
                let d = i as f32 / FINE - ABOVE;
                let lines = |solid: f32, down: f32| {
                    STROKES.iter().fold(1.0, |clear, [width, a]| {
                        clear * (1.0 - e * solid * a * stroke(d - down, z * width, SOFT))
                    })
                };
                let color = 1.0 - lines(1.0, -1.2) * lines(0.55, -0.42) * lines(1.0, 1.2);
                [
                    0.3 * e * stroke(d, 2.2 * z, 3.0 * SOFT),
                    color,
                    1.0 - lines(0.9, 0.0),
                ]
            })
            .collect();
    }

    /// What is the same for a whole column, `x` from the middle of the island.
    pub fn column(&self, x: f32) -> Column {
        let half = HALF * self.wide;
        let bell = |x: f32| {
            let u = x / half;
            let spread = 0.38 * if u < 0.0 { 0.88 } else { 1.12 };
            let end = (-(1.0f32 / spread).powf(1.95)).exp();
            (((-(u.abs() / spread).powf(1.95)).exp() - end) / (1.0 - end)).max(0.0)
        };
        let lean = self.ridge * (bell(x + 0.5) - bell(x - 0.5));
        let at = (x + self.cols as f32 / 2.0 - 0.5).clamp(0.0, self.cols as f32 - 1.0);
        let left = (at as usize).min(self.cols - 2);
        Column {
            x,
            left,
            right: at - left as f32,
            ridge: self.size[1] + BELOW - self.ridge * bell(x),
            lean: 1.0 / (1.0 + lean * lean).sqrt(),
            band: ((1.0 - x.abs() / half) / 0.36).clamp(0.0, 1.0),
        }
    }

    /// What is the same for a whole row, `y` from the top of the island.
    pub fn row(&self, y: f32) -> Row {
        // Between the two nearest rows; beyond the first and the last it goes on as it is there.
        let rows = self.soft.len() / self.cols;
        let at = (y - 0.5).clamp(0.0, rows as f32 - 1.0);
        let (a, k) = (at as usize, at.fract());
        let line = |r: usize| &self.soft[r * self.cols..(r + 1) * self.cols];
        let soft = line(a)
            .iter()
            .zip(line((a + 1).min(rows - 1)))
            .map(|(a, b)| [0, 1, 2].map(|i| mix(a[i], b[i], k)))
            .collect();
        Row { y, soft }
    }

    /// The colour's share and white's share of a pixel. `rim` is how much of it belongs to the
    /// outermost logical pixel of the island.
    pub fn at(&self, c: &Column, row: &Row, rim: f32) -> [f32; 2] {
        let (a, b) = (&row.soft[c.left], &row.soft[c.left + 1]);
        let [color, white, bloom] = [0, 1, 2].map(|i| mix(a[i], b[i], c.right));
        let mut lit = [color, white];
        if rim > 0.0 {
            let up = self.size[1] - row.y;
            let k = (RIM * self.glow * self.shown).min(1.0)
                * self.within(c.x, up, NEAR, &[[0.0, 1.0], [0.45, 0.5], [1.0, 0.0]]);
            if k > 0.0 {
                over(
                    &mut lit,
                    rim * k * self.lobes(c.x, up + 2.0, &self.rim),
                    0.0,
                );
            }
        }
        over(&mut lit, bloom, 0.0);
        let d = ((row.y - c.ridge) * c.lean + ABOVE) * FINE;
        if c.band > 0.0 && d > 0.0 {
            let i = (d as usize).min(self.band.len() - 2);
            let f = (d - i as f32).min(1.0);
            let (a, b) = (&self.band[i], &self.band[i + 1]);
            let [halo, color, white] = [0, 1, 2].map(|n| {
                let a = mix(a[n], b[n], f);
                // Its strokes grow fainter towards both ends, each of them for itself.
                a * c.band * (1.0 + (1.0 - c.band) * a / 2.0) * self.shown
            });
            over(&mut lit, 0.0, halo);
            over(&mut lit, color, 0.0);
            over(&mut lit, 0.0, white);
        }
        lit
    }
}

/// Blurs a picture of `cols` columns; around it there is nothing.
fn blur(px: &mut [f32], cols: usize, soft: f32) {
    let n = (3.0 * soft).ceil() as usize;
    let mut bell: Vec<f32> = (0..=n)
        .map(|i| (-0.5 * (i as f32 / soft).powi(2)).exp())
        .collect();
    let all = 2.0 * bell.iter().sum::<f32>() - bell[0];
    bell.iter_mut().for_each(|b| *b /= all);
    let rows = px.len() / cols.max(1);
    let mut line = vec![0.0; cols.max(rows)];
    let mut pass = |len: usize, at: &dyn Fn(usize) -> usize| {
        for (i, l) in line[..len].iter_mut().enumerate() {
            *l = (i.saturating_sub(n)..(i + n + 1).min(len))
                .map(|j| px[at(j)] * bell[i.abs_diff(j)])
                .sum();
        }
        for (i, l) in line[..len].iter().enumerate() {
            px[at(i)] = *l;
        }
    };
    for r in 0..rows {
        pass(cols, &|i| r * cols + i);
    }
    for c in 0..cols {
        pass(rows, &|i| i * cols + c);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn talk(loud: f32, secs: f32) -> Voice {
        let mut v = Voice::default();
        for _ in 0..(secs * 60.0) as usize {
            v.hear(loud, 1.0 / 60.0);
        }
        v
    }
    fn lit(v: &Voice, x: f32, y: f32) -> f32 {
        let l = Light::new(v, [143.0, 26.0], 1.0, false);
        let [c, w] = l.at(&l.column(x), &l.row(y), 0.0);
        c + w
    }

    #[test]
    fn a_loud_voice_glows_more() {
        let at = |loud| lit(&talk(loud, 2.0), 0.0, 20.0);
        assert!(
            at(0.0) < at(0.2) && at(0.2) < at(1.0),
            "{} {} {}",
            at(0.0),
            at(0.2),
            at(1.0)
        );
    }

    #[test]
    fn it_comes_from_the_middle_of_the_lower_edge() {
        let v = talk(0.8, 2.0);
        assert!(lit(&v, 0.0, 24.0) > lit(&v, 0.0, 12.0));
        assert!(lit(&v, 0.0, 24.0) > lit(&v, 40.0, 24.0));
        assert!(lit(&v, 70.0, 13.0) < 0.01);
    }

    #[test]
    fn it_dies_down() {
        let mut v = talk(1.0, 2.0);
        for _ in 0..600 {
            v.hear(0.0, 1.0 / 60.0);
        }
        assert!(v.level < 1e-3);
    }
}
