//! The small globe of dots in the island.
//!
//! This is Thinking Orbs by Jakub Antalik (<https://libraries.dev>, MIT, see
//! `THIRD-PARTY.md`), redrawn without a browser: four of its movements, with the numbers it uses
//! at 20 pixels.

use std::f64::consts::{FRAC_PI_2, PI, TAU};

use crate::paint::Bitmap;

/// Side of the square an orb lives in.
pub const SIZE: f32 = 20.0;
const MID: f64 = SIZE as f64 / 2.0;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Kind {
    /// A globe whose rings rise and fall.
    #[default]
    Listening,
    /// A globe that is turned like a cube puzzle.
    Solving,
    /// Three orbits with something on its way round each.
    Working,
    /// A wreath that swells and shrinks.
    Breathing,
}

impl Kind {
    /// The moment to show when it does not move.
    pub fn still(self) -> f64 {
        match self {
            // Its rings stand alike, and its two halves, too.
            Kind::Listening => 25.1017,
            Kind::Solving => 0.31,
            Kind::Working => 0.15,
            Kind::Breathing => 0.16,
        }
    }
}

/// One dot: where it is, how far in front, how large, how bright and how solid.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Dot {
    pub at: [f64; 2],
    z: f64,
    pub r: f64,
    pub light: f64,
    pub alpha: f64,
}

/// Looks at the orb from the front, after it was turned and tilted.
struct Eye {
    tilt: (f64, f64),
    turn: (f64, f64),
    scale: f64,
}

impl Eye {
    fn new(turn: f64, tilt: f64, scale: f64) -> Self {
        Self {
            tilt: tilt.sin_cos(),
            turn: turn.sin_cos(),
            scale,
        }
    }

    fn see(&self, [x, y, z]: [f64; 3]) -> ([f64; 2], f64) {
        let ((st, ct), (sy, cy)) = (self.tilt, self.turn);
        let (x, z) = (x * cy + z * sy, z * cy - x * sy);
        let (y, z) = (y * ct - z * st, y * st + z * ct);
        ([MID + x * self.scale, MID - y * self.scale], z)
    }
}

/// Dots are not scaled down as much as the orb is.
fn small() -> f64 {
    (SIZE as f64 / 300.0).powf(0.6)
}

/// A number between 0 and 1 that looks like chance and is always the same.
fn chance(a: f64, b: f64) -> f64 {
    let h = (a * 12.9898 + b * 78.233).sin() * 43758.5453;
    h - h.floor()
}

/// Points spread over a globe in `rings` rings, `dense` of them on the equator.
fn globe(rings: usize, dense: f64, mut each: impl FnMut(usize, [f64; 3])) {
    for i in 0..=rings {
        let (sin, cos) = (i as f64 / rings as f64 * PI - FRAC_PI_2).sin_cos();
        let n = (cos.abs() * dense).round().max(1.0) as usize;
        for j in 0..n {
            let (s, c) = (j as f64 / n as f64 * TAU).sin_cos();
            each(i, [cos * c, sin, cos * s]);
        }
    }
}

/// The orb after `secs` seconds, the dots in front last.
pub fn dots(kind: Kind, secs: f64) -> Vec<Dot> {
    let mut out = match kind {
        Kind::Listening => listening(secs * 3.998),
        Kind::Solving => solving(secs * 1.95),
        Kind::Working => working(secs * 3.9),
        Kind::Breathing => breathing(secs * 3.78),
    };
    out.retain(|d| d.alpha >= 0.02);
    for d in &mut out {
        d.r = d.r.max(0.3);
        d.light = d.light.clamp(0.0, 1.0);
    }
    out.sort_by(|a, b| a.z.total_cmp(&b.z));
    out
}

fn listening(t: f64) -> Vec<Dot> {
    let radius = MID * 0.874;
    let eye = Eye::new(t * 0.18, 0.38, 1.0);
    let small = small();
    let mut out = Vec::new();
    globe(5, 13.0, |i, p| {
        let i = i as f64;
        let swell = 0.62 * (t * 2.1 - i * 0.52).sin() + 0.38 * (t * 1.27 + i * 0.83).sin();
        let (at, z) = eye.see(p.map(|v| v * radius * (0.88 + 0.105 * swell)));
        let near = (z / radius + 1.0) / 2.0;
        let crest = swell.max(0.0);
        out.push(Dot {
            at,
            z,
            r: (0.96 + 2.72 * near) * (1.0 + 0.4 * crest) * small,
            light: 0.34 + 0.56 * near + 0.1 * crest,
            alpha: 1.0,
        });
    });
    out
}

/// A quarter turn of everything between `lo` and `lo + 0.5` on one axis.
struct Move {
    axis: usize,
    lo: f64,
    angle: f64,
}

fn solving(t: f64) -> Vec<Dot> {
    const MOVES: usize = 14;
    const LASTS: f64 = 0.42;
    let moves: [Move; MOVES] = std::array::from_fn(|i| {
        let i = i as f64;
        Move {
            axis: ((chance(i, 2.3) * 3.0) as usize).min(2),
            lo: -1.0 + 0.5 * (chance(i, 5.9) * 4.0).floor().min(3.0),
            angle: if chance(i, 7.7) < 0.5 {
                FRAC_PI_2
            } else {
                -FRAC_PI_2
            },
        }
    });
    // Every move is made, one after the other, and then taken back.
    let mut done = [0.0; MOVES];
    let mut active = None;
    let step = t % (2.0 * MOVES as f64 * LASTS + 1.2) / LASTS;
    if step < 2.0 * MOVES as f64 {
        let slot = step as usize;
        let eased = 1.0 - (1.0 - ((step - slot as f64) / 0.7).min(1.0)).powi(3);
        let (i, part) = if slot < MOVES {
            (slot, eased)
        } else {
            (2 * MOVES - 1 - slot, 1.0 - eased)
        };
        done[..i].fill(1.0);
        done[i] = part;
        active = Some(i);
    }
    let eye = Eye::new(t * 0.55, 0.35 + 0.1 * (t * 0.9).sin(), MID * 0.82);
    let small = small();
    let mut out = Vec::new();
    globe(4, 12.0, |_, mut p| {
        let mut turning = false;
        for (i, m) in moves.iter().enumerate() {
            if done[i] <= 0.0 || p[m.axis] < m.lo || p[m.axis] >= m.lo + 0.5 {
                continue;
            }
            turning |= active == Some(i);
            let (s, c) = (m.angle * done[i]).sin_cos();
            let (a, b) = ((m.axis + 1) % 3, (m.axis + 2) % 3);
            (p[a], p[b]) = (p[a] * c - p[b] * s, p[a] * s + p[b] * c);
        }
        let (at, z) = eye.see(p);
        let near = (z + 1.0) / 2.0;
        out.push(Dot {
            at,
            z,
            r: (1.14 + 3.23 * near + if turning { 0.57 } else { 0.0 }) * small,
            light: 0.38 + 0.54 * near + if turning { 0.14 } else { 0.0 },
            alpha: 1.0,
        });
    });
    out
}

fn working(t: f64) -> Vec<Dot> {
    let eye = Eye::new(t * 0.12, 0.3, 1.0);
    let small = small();
    let mut out = Vec::new();
    for i in 0..3 {
        let [h1, h2, h3] = [1.7, 5.2, 8.9].map(|k| chance(i as f64, k));
        let radius = MID * 0.82 * (0.45 + 0.52 * h1);
        // Two directions that span the orbit.
        let (sin, cos) = (2.0 * h2 - 1.0).acos().sin_cos();
        let (st, ct) = (h1 * TAU).sin_cos();
        let n = [sin * ct, cos, sin * st];
        let long = n[0].hypot(n[1]).max(1e-6);
        let (ux, uy) = (-n[1] / long, n[0] / long);
        let v = [-n[2] * uy, n[2] * ux, n[0] * uy - n[1] * ux];
        let on = |a: f64| {
            let (s, c) = a.sin_cos();
            let p = [ux * c + v[0] * s, uy * c + v[1] * s, v[2] * s];
            let (at, z) = eye.see(p.map(|v| v * radius));
            (at, z, (z / radius + 1.0) / 2.0)
        };
        for k in 0..10 {
            let (at, z, near) = on(k as f64 / 10.0 * TAU);
            out.push(Dot {
                at,
                z,
                r: 2.16 * small,
                light: 0.28,
                alpha: 0.5 * (0.4 + 0.6 * near),
            });
        }
        let speed = (0.25 + 0.55 * h3) * if h3 > 0.5 { 1.0 } else { -1.0 };
        for m in 0..3 {
            let (at, z, near) = on(t * speed + m as f64 / 3.0 * TAU + h2 * 6.0);
            out.push(Dot {
                at,
                z,
                r: (2.88 + 3.84 * near) * small,
                light: 0.7 + 0.22 * near,
                alpha: 1.0,
            });
        }
    }
    out
}

fn breathing(t: f64) -> Vec<Dot> {
    const LANES: usize = 8;
    const TILT: f64 = 0.3;
    const SWING: f64 = 0.565;
    let radius = MID * 0.78;
    let eye = Eye::new(0.0, TILT, 1.0);
    let small = small();
    let (sin, cos) = TILT.sin_cos();
    let mut out = Vec::new();
    for lane in 0..LANES {
        let lane = lane as f64;
        let half = (LANES - 1) as f64 / 2.0;
        let off = (lane - half) * 0.075;
        let edge = (lane - half).abs() / half;
        for k in 0..15 {
            let a = k as f64 / 15.0 * TAU;
            let swell =
                0.16 * (a * 3.0 - t * 1.7 + lane * 0.22).sin() + 0.07 * (a * 5.0 + t * 1.1).sin();
            // The wreath faces the eye, whatever the tilt.
            let (s, c) = a.sin_cos();
            let p = [c, cos * s + sin * off, cos * off - sin * s];
            let long = (p[0] * p[0] + p[1] * p[1] + p[2] * p[2]).sqrt();
            let far = radius / (1.0 + 0.85 * 0.23 * SWING) * (1.0 + swell * SWING);
            let (at, z) = eye.see(p.map(|v| v / long * far));
            let near = (z / radius + 1.0) / 2.0;
            out.push(Dot {
                at,
                z,
                r: (1.7842 + 2.7574 * near) * (1.0 - 0.25 * edge) * small,
                light: 0.48 + 0.44 * near - 0.18 * edge,
                alpha: 0.4 + 0.6 * near,
            });
        }
    }
    out
}

/// How much of the pixel at `x`, `y` a disc covers.
fn covered(x: f64, y: f64, at: [f64; 2], r: f64) -> f64 {
    const CUTS: usize = 8;
    let (dx, dy) = (x + 0.5 - at[0], y + 0.5 - at[1]);
    let far = dx.hypot(dy);
    if far > r + 0.71 {
        return 0.0;
    }
    if far + 0.71 < r {
        return 1.0;
    }
    (0..CUTS)
        .map(|i| {
            let dx = x + (i as f64 + 0.5) / CUTS as f64 - at[0];
            let half = (r * r - dx * dx).max(0.0).sqrt();
            let (top, end) = ((at[1] - half).max(y), (at[1] + half).min(y + 1.0));
            (end - top).max(0.0)
        })
        .sum::<f64>()
        / CUTS as f64
}

/// Draws the orb with its middle at `mid`, a device pixel of `out`.
pub fn paint(out: &mut Bitmap, density: f32, mid: [f32; 2], kind: Kind, secs: f64, shown: f32) {
    let k = density as f64;
    let mid = mid.map(|v| v as f64);
    for d in dots(kind, secs) {
        let at = [0, 1].map(|i| mid[i] + (d.at[i] - MID) * k);
        let r = d.r * k;
        let [xs, ys] = [(at[0], out.w), (at[1], out.h)].map(|(v, end)| {
            (v - r).floor().max(0.0) as u32..((v + r).ceil().max(0.0) as u32).min(end)
        });
        let grey = (d.light * 255.0).round() as u8;
        for y in ys {
            for x in xs.clone() {
                let a = covered(x as f64, y as f64, at, r) * d.alpha;
                out.lay(x, y, [grey; 3], a as f32 * shown);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_disc_covers_what_it_should() {
        for (at, r) in [
            ([5.0, 5.0], 3.0),
            ([5.3, 4.8], 0.3),
            ([4.5, 5.5], 0.5),
            ([5.1, 5.2], 1.4),
        ] {
            let all: f64 = (0..100)
                .map(|i| covered((i % 10) as f64, (i / 10) as f64, at, r))
                .sum();
            assert!((all / (PI * r * r) - 1.0).abs() < 0.05, "{r}: {all}");
        }
    }

    /// The first dot, the one in the middle and the last of each orb after 3.37 seconds, as the
    /// original has them: x, y, radius, brightness and alpha.
    #[test]
    fn the_same_dots_as_the_original() {
        #[rustfmt::skip]
        let known = [
            (Kind::Listening, 42, [
                [11.485, 9.5171, 0.3, 0.4136, 1.0],
                [17.6064, 12.8893, 0.5644, 0.6841, 1.0],
                [8.4514, 10.5036, 0.9631, 0.9751, 1.0],
            ]),
            (Kind::Solving, 30, [
                [12.5223, 7.5905, 0.3, 0.4056, 1.0],
                [4.4828, 3.9344, 0.5462, 0.6531, 1.0],
                [7.4777, 12.4095, 0.8304, 0.8944, 1.0],
            ]),
            (Kind::Working, 39, [
                [9.9544, 10.1608, 0.4254, 0.28, 0.2],
                [3.1648, 13.4882, 0.4254, 0.28, 0.3485],
                [10.0456, 9.8392, 0.4254, 0.28, 0.5],
            ]),
            (Kind::Breathing, 120, [
                [12.3377, 2.8052, 0.4153, 0.464, 0.6236],
                [6.8717, 4.5816, 0.6085, 0.6809, 0.709],
                [12.3618, 17.2688, 0.5196, 0.5766, 0.7772],
            ]),
        ];
        for (kind, n, spots) in known {
            let all = dots(kind, 3.37);
            assert_eq!(all.len(), n, "{kind:?}");
            for (i, spot) in [0, n / 2, n - 1].into_iter().zip(spots) {
                let d = &all[i];
                let ours = [d.at[0], d.at[1], d.r, d.light, d.alpha];
                for (a, b) in ours.iter().zip(spot) {
                    assert!((a - b).abs() < 1e-4, "{kind:?} {i}: {ours:?} {spot:?}");
                }
            }
        }
    }

    #[test]
    fn every_orb_stays_in_its_square() {
        use Kind::*;
        for kind in [Listening, Solving, Working, Breathing] {
            for i in 0..400 {
                for d in dots(kind, i as f64 * 0.37) {
                    let r = d.r - 0.6;
                    assert!(
                        d.at.iter().all(|v| v - r > 0.0 && v + r < SIZE as f64),
                        "{kind:?} {d:?}"
                    );
                }
            }
        }
    }
}
