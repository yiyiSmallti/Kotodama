//! Draws the overlay on the processor: everything it shows is small and flat.
//!
//! Lengths are logical pixels; `density` says how many device pixels go into one.

use crate::glow::{Column, Light};
use crate::orb;
use crate::scene::{Isle, Mark, MicButton, Rect, Tip, IT, YOU};

/// What lies under the words in the island, and the thin line round it.
pub(crate) const INK: [u8; 3] = [0x0b, 0x0c, 0x0f];
const WHITE: [u8; 3] = [255; 3];
const HAIR: f32 = 0.12;

/// The round corners of the arrow, each a Bézier curve, seen from the point it points at.
///
/// This is the pointer of friends.dev by Jakub Antalik (MIT, see `THIRD-PARTY.md`).
const ARROW: [[[f32; 2]; 4]; 4] = [
    [[14.2, 5.9], [14.9, 6.2], [14.8, 7.2], [14.1, 7.4]],
    [[8.6, 8.9], [8.3, 9.0], [8.0, 9.2], [7.9, 9.6]],
    [[6.3, 15.0], [6.1, 15.7], [5.1, 15.8], [4.8, 15.1]],
    [[-0.2, 0.6], [-0.5, 0.0], [0.1, -0.5], [0.6, -0.2]],
];
/// Its white rim reaches this far to both sides of the outline.
const RIM: f32 = 0.75;
/// The pointer's sheet, and where in it the arrow points.
pub const TIP: [f32; 2] = [38.0, 40.0];
pub const HOT: [f32; 2] = [9.0, 9.0];

/// Thickness of a ring.
const THICK: f32 = 2.5;
/// Largest ring, with room around it.
pub const MARK: f32 = 46.0;

pub fn mix(a: f32, b: f32, k: f32) -> f32 {
    a + (b - a) * k
}

/// Leaves and arrives gently.
pub fn soft(x: f32) -> f32 {
    let x = x.clamp(0.0, 1.0);
    x * x * x * (x * (x * 6.0 - 15.0) + 10.0)
}

/// Blue, green, red and alpha of every pixel, row by row, the colours multiplied by alpha: the
/// way all three systems want them.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Bitmap {
    pub w: u32,
    pub h: u32,
    pub px: Vec<u8>,
}

impl Bitmap {
    /// Makes room for `w` times `h` pixels, all of them empty.
    pub fn clear(&mut self, w: u32, h: u32) {
        (self.w, self.h) = (w, h);
        self.px.clear();
        self.px.resize((w * h * 4) as usize, 0);
    }

    /// Lays a colour over one pixel.
    pub fn lay(&mut self, x: u32, y: u32, color: [u8; 3], alpha: f32) {
        if alpha <= 0.0 {
            return;
        }
        let i = ((y * self.w + x) * 4) as usize;
        let [r, g, b] = color;
        for (d, s) in self.px[i..i + 4].iter_mut().zip([b, g, r, 255]) {
            *d = (s as f32 * alpha + *d as f32 * (1.0 - alpha) + 0.5) as u8;
        }
    }

    /// Composite one premultiplied BGRA pixel, e.g. from a shaped glyph.
    pub fn over(&mut self, x: u32, y: u32, src: &[u8], alpha: f32) {
        let rest = 1.0 - src[3] as f32 / 255.0 * alpha;
        let i = ((y * self.w + x) * 4) as usize;
        for (d, s) in self.px[i..i + 4].iter_mut().zip(src) {
            *d = (*s as f32 * alpha + *d as f32 * rest + 0.5) as u8;
        }
    }

    /// Lights one pixel up: with this much of a colour, and this much white.
    fn light(&mut self, x: u32, y: u32, color: [u8; 3], [tint, white]: [f32; 2]) {
        let i = ((y * self.w + x) * 4) as usize;
        let [r, g, b] = color;
        let rest = 1.0 - tint - white;
        for (d, s) in self.px[i..i + 4].iter_mut().zip([b, g, r, 255]) {
            *d = (s as f32 * tint + 255.0 * white + *d as f32 * rest + 0.5) as u8;
        }
    }
}

/// How much of a pixel lies within a shape whose edge is `d` device pixels away; inside is
/// negative.
fn cover(d: f32) -> f32 {
    (0.5 - d).clamp(0.0, 1.0)
}

/// The share of a blurred edge that is left `x` standard deviations outside of it.
pub fn shade(x: f32) -> f32 {
    let t = 1.0 / (1.0 + 0.33267 * x.abs());
    let tail = (-0.5 * x * x).exp() * t * (0.17401 + t * (-0.04794 + t * 0.37393));
    if x < 0.0 {
        1.0 - tail
    } else {
        tail
    }
}

fn apart(a: [f32; 2], b: [f32; 2]) -> f32 {
    (a[0] - b[0]).hypot(a[1] - b[1])
}

/// Squared distance to the segment. Only the nearest segment needs a square root.
fn distance_squared(p: [f32; 2], a: [f32; 2], b: [f32; 2]) -> f32 {
    let (e, q) = ([b[0] - a[0], b[1] - a[1]], [p[0] - a[0], p[1] - a[1]]);
    let t = (q[0] * e[0] + q[1] * e[1]) / (e[0] * e[0] + e[1] * e[1]).max(1e-9);
    let t = t.clamp(0.0, 1.0);
    let (x, y) = (q[0] - e[0] * t, q[1] - e[1] * t);
    x * x + y * y
}

fn beside(p: [f32; 2], a: [f32; 2], b: [f32; 2]) -> f32 {
    distance_squared(p, a, b).sqrt()
}

/// The outline of the arrow: its corners cut into short straight pieces.
fn outline() -> [[f32; 2]; 20] {
    std::array::from_fn(|i| {
        let [a, b, c, d] = ARROW[i / 5];
        let t = (i % 5) as f32 / 4.0;
        [0, 1].map(|n| {
            let (ab, bc, cd) = (mix(a[n], b[n], t), mix(b[n], c[n], t), mix(c[n], d[n], t));
            mix(mix(ab, bc, t), mix(bc, cd, t), t)
        })
    })
}

/// How far `p` is from the edge of a shape; inside is negative.
fn outside(shape: &[[f32; 2]], p: [f32; 2]) -> f32 {
    let (mut d, mut inside) = (f32::MAX, false);
    let mut a = shape[shape.len() - 1];
    for &b in shape {
        d = d.min(distance_squared(p, a, b));
        if (a[1] > p[1]) != (b[1] > p[1])
            && p[0] < (b[0] - a[0]) * (p[1] - a[1]) / (b[1] - a[1]) + a[0]
        {
            inside = !inside;
        }
        a = b;
    }
    let d = d.sqrt();
    if inside {
        -d
    } else {
        d
    }
}

/// The pointer: one plain colour with a white rim. The point it points at is [`HOT`], moved to a
/// whole device pixel; that pixel is returned.
pub fn tip(out: &mut Bitmap, density: f32, t: &Tip) -> [i32; 2] {
    let [w, h] = TIP.map(|v| (v * density).ceil() as u32);
    let hot = HOT.map(|v| (v * density).round());
    out.clear(w, h);
    let k = density * t.size * 1.4;
    let arrow = outline();
    for y in 0..h {
        for x in 0..w {
            let p = [x as f32 + 0.5, y as f32 + 0.5];
            let at = |down: f32| [(p[0] - hot[0]) / k, (p[1] - hot[1]) / k - down];
            let under = shade((outside(&arrow, at(1.0)) - RIM) / 1.5);
            out.lay(x, y, [0, 6, 16], 0.65 * under * t.shown);
            let d = outside(&arrow, at(0.0));
            out.lay(x, y, IT, cover(d * k) * t.shown);
            out.lay(x, y, WHITE, cover((d.abs() - RIM) * k) * t.shown);
        }
    }
    hot.map(|v| v as i32)
}

/// A ring round the middle of its sheet.
pub fn mark(out: &mut Bitmap, density: f32, m: &Mark) {
    let side = (MARK * density).ceil() as u32;
    out.clear(side, side);
    let mid = [side as f32 / 2.0; 2];
    for y in 0..side {
        for x in 0..side {
            let far = apart([x as f32 + 0.5, y as f32 + 0.5], mid);
            let d = (far - (m.r - THICK / 2.0) * density).abs() - THICK / 2.0 * density;
            // A dark keyline keeps the warm ripple legible on white pages.
            out.lay(x, y, INK, cover(d - density) * 0.65 * m.shown);
            out.lay(x, y, m.color, cover(d) * m.shown);
        }
    }
}

/// The island, in a sheet of `size` device pixels whose corner lies at `corner` on the monitor.
/// `words` is what stands in it, `at` where: device pixels of the monitor, too.
pub fn isle(
    out: &mut Bitmap,
    density: f32,
    corner: [i32; 2],
    size: [u32; 2],
    i: &Isle,
    (words, at): (&Bitmap, [i32; 2]),
    stop_label: &Bitmap,
) {
    out.clear(size[0], size[1]);
    let k = density;
    let (left, top) = (i.x * k - corner[0] as f32, i.y * k - corner[1] as f32);
    let (cx, cy) = (left + i.w * k / 2.0, top + i.h * k / 2.0);
    let round = i.radius.min(i.h / 2.0) * k;
    let half = [i.w * k / 2.0 - round, i.h * k / 2.0 - round];
    // How far a pixel is from the edge; inside is negative.
    let far = |x: u32, y: u32| {
        let dx = (x as f32 + 0.5 - cx).abs() - half[0];
        let dy = (y as f32 + 0.5 - cy).abs() - half[1];
        if dx > 0.0 && dy > 0.0 {
            dx.hypot(dy) - round
        } else {
            dx.max(dy) - round
        }
    };
    let light = (i.glow > 0.0).then(|| Light::new(&i.voice, [i.w, i.h], i.glow, i.calm));
    let lit: Vec<Option<Column>> = (0..size[0])
        .map(|x| {
            let (light, x) = (light.as_ref()?, (x as f32 + 0.5 - cx) / k);
            (x.abs() < light.reach()).then(|| light.column(x))
        })
        .collect();
    let background = i.caption.background.unwrap_or(INK);
    let custom = i.caption.background.is_some() || i.caption.text_color.is_some();
    let [r, g, b] = background;
    for y in 0..size[1] {
        let row = light.as_ref().map(|l| l.row((y as f32 + 0.5 - top) / k));
        for x in 0..size[0] {
            let d = far(x, y);
            if d >= k + 0.5 {
                continue;
            }
            let body = cover(d);
            if body == 1.0 && i.shown == 1.0 {
                let here = ((y * size[0] + x) * 4) as usize;
                out.px[here..here + 4].copy_from_slice(&[b, g, r, 255]);
            } else {
                out.lay(x, y, WHITE, HAIR * (cover(d - k) - body) * i.shown);
                out.lay(x, y, background, body * i.shown);
            }
            if body == 0.0 {
                continue;
            }
            if let (Some(light), Some(row), Some(col)) = (&light, &row, &lit[x as usize]) {
                let rim = 1.0 - cover(d + k) / body;
                // Keep the voice indicator at the edge of custom subtitles.
                // Its bright interior would change the checked contrast.
                if custom && rim <= 0.0 {
                    continue;
                }
                let share = light.at(col, row, rim);
                out.light(x, y, i.color, share.map(|v| v * body * i.shown));
            }
        }
    }
    if i.orb.shown > 0.0 {
        let mid = [left + i.orb.at[0] * k, top + i.orb.at[1] * k];
        orb::paint(out, k, mid, i.orb.kind, i.orb.time, i.orb.shown * i.shown);
    }
    if let Some(button) = i.stop {
        stop(out, k, corner, button, stop_label, i.shown);
    }
    if let Some(button) = i.mic {
        microphone(out, k, corner, button, i.shown);
    }
    if i.words <= 0.0 {
        return;
    }
    let (dx, dy) = (at[0] - corner[0], at[1] - corner[1]);
    let span = |d: i32, long: u32, end: u32| {
        d.max(0) as u32..(d + long as i32).clamp(0, end as i32) as u32
    };
    // During expansion the page may be wider than the available space.
    let end = i.mic.map(|m| m.rect).or(i.stop).map_or(size[0], |b| {
        ((b.x - 3.0) * k - corner[0] as f32).floor() as u32
    });
    for y in span(dy, words.h, size[1]) {
        for x in span(dx, words.w, end.min(size[0])) {
            let s = (((y as i32 - dy) as u32 * words.w + (x as i32 - dx) as u32) * 4) as usize;
            let s = &words.px[s..s + 4];
            if s[3] == 0 {
                continue;
            }
            // The words end where the island does.
            let a = cover(far(x, y)) * i.words * i.shown;
            // Reuse the shaped glyph coverage when colours change mid-sentence.
            if let Some(rgb) = i.caption.text_color {
                out.lay(x, y, rgb, a * (s[3] as f32 / 255.0));
            } else {
                out.over(x, y, s, a);
            }
        }
    }
}

/// A blue microphone when listening, a crossed-out one when muted. Keep
/// both legible over arbitrary subtitle colours, even without an icon font.
fn microphone(out: &mut Bitmap, k: f32, corner: [i32; 2], button: MicButton, shown: f32) {
    let r = button.rect;
    let (fill, ink) = if button.listening {
        (YOU, INK)
    } else {
        ([68, 76, 90], WHITE)
    };
    let x0 = r.x * k - corner[0] as f32;
    let y0 = r.y * k - corner[1] as f32;
    for y in y0.floor() as u32..((y0 + r.h * k).ceil() as u32).min(out.h) {
        for x in x0.floor() as u32..((x0 + r.w * k).ceil() as u32).min(out.w) {
            let (u, v) = ((x as f32 + 0.5 - x0) / k, (y as f32 + 0.5 - y0) / k);
            let d = r.pill_distance([r.x + u, r.y + v]);
            out.lay(x, y, fill, cover(d * k) * shown);
            let p = [u - r.w / 2.0, v - r.h / 2.0];
            let capsule = beside(p, [0.0, -4.5], [0.0, 0.0]) - 2.5;
            let arc = (p[0].hypot(p[1].max(0.0)) - 4.7).hypot((-1.5 - p[1]).max(0.0));
            let stand = beside(p, [0.0, 4.7], [0.0, 6.5]);
            let foot = beside(p, [-2.0, 6.5], [2.0, 6.5]);
            let mut icon = capsule.min(arc.min(stand).min(foot) - 0.75);
            if !button.listening {
                let slash = beside(p, [-5.0; 2], [5.0; 2]);
                icon = icon.max(2.0 - slash).min(slash - 0.85);
            }
            out.lay(x, y, ink, cover(icon * k) * shown);
        }
    }
}

/// Keep this opaque over speech glow and independent of caption tint.
fn stop(out: &mut Bitmap, k: f32, corner: [i32; 2], button: Rect, label: &Bitmap, shown: f32) {
    let x0 = button.x * k - corner[0] as f32;
    let y0 = button.y * k - corner[1] as f32;
    for y in y0.floor() as u32..((y0 + button.h * k).ceil() as u32).min(out.h) {
        for x in x0.floor() as u32..((x0 + button.w * k).ceil() as u32).min(out.w) {
            let px = (x as f32 + 0.5 - x0) / k;
            let py = (y as f32 + 0.5 - y0) / k;
            let d = button.pill_distance([button.x + px, button.y + py]);
            out.lay(x, y, [255, 149, 140], cover(d * k) * shown);
            // A small rounded stop square, recognisable even without a CJK font.
            let a = (px - 14.0).abs() - 2.5;
            let b = (py - button.h / 2.0).abs() - 2.5;
            let square = a.max(0.0).hypot(b.max(0.0)) - 1.5;
            out.lay(x, y, INK, cover(square * k) * shown);
            let (u, v) = (x as i32 - x0.round() as i32, y as i32 - y0.round() as i32);
            if (0..label.w as i32).contains(&u) && (0..label.h as i32).contains(&v) {
                let at = ((v as u32 * label.w + u as u32) * 4) as usize;
                out.over(x, y, &label.px[at..at + 4], shown);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::glow::Voice;
    use crate::scene::Orb;

    fn at(b: &Bitmap, x: f32, y: f32) -> [u8; 4] {
        let i = ((y as u32 * b.w + x as u32) * 4) as usize;
        [b.px[i], b.px[i + 1], b.px[i + 2], b.px[i + 3]]
    }

    #[test]
    fn blurred_edges() {
        // Against tables of the normal distribution.
        for (x, y) in [
            (0.0, 0.5),
            (1.0, 0.1587),
            (-1.0, 0.8413),
            (2.0, 0.0228),
            (4.0, 0.0),
        ] {
            assert!((shade(x) - y).abs() < 1e-3, "{x}: {}", shade(x));
        }
    }

    #[test]
    fn the_pointer_is_one_plain_colour() {
        for density in [1.0, 1.25, 2.0] {
            let mut b = Bitmap::default();
            let t = Tip {
                at: [0.0; 2],
                size: 1.0,
                shown: 1.0,
            };
            let hot = tip(&mut b, density, &t);
            let see =
                |x: f32, y: f32| at(&b, hot[0] as f32 + x * density, hot[1] as f32 + y * density);
            assert_eq!(see(5.0, 6.0), [153, 203, 255, 255]);
            assert_eq!(see(8.0, 16.0), [153, 203, 255, 255]);
            assert!(see(0.5, 0.5)[3] > 200, "it begins where it points");
            assert_eq!(see(-4.0, 18.0)[3], 0);
            // It fits its sheet with everything it throws.
            for x in 0..b.w {
                assert!(at(&b, x as f32, 0.0)[3] < 3 && at(&b, x as f32, (b.h - 1) as f32)[3] < 3);
            }
            for y in 0..b.h {
                assert!(at(&b, 0.0, y as f32)[3] < 3 && at(&b, (b.w - 1) as f32, y as f32)[3] < 3);
            }
        }
    }

    #[test]
    fn rings_fit_their_sheet() {
        let mut b = Bitmap::default();
        mark(
            &mut b,
            2.0,
            &Mark {
                at: [0.0; 2],
                r: 21.0,
                color: [255, 0, 0],
                shown: 1.0,
            },
        );
        assert_eq!([b.w, b.h], [92, 92]);
        assert_eq!(at(&b, 46.0, 46.0)[3], 0);
        assert_eq!(at(&b, 46.0 + 40.5, 46.0), [0, 0, 255, 255]);
        assert_eq!(at(&b, 91.0, 46.0)[3], 0);
    }

    #[test]
    fn subtitle_fill_and_glyph_coverage_survive_the_voice_glow() {
        use crate::scene::CaptionColors;

        let mut voice = Voice::default();
        (0..60).for_each(|_| voice.hear(0.8, 0.02));
        let mut island = Isle {
            x: 10.0,
            y: 6.0,
            w: 100.0,
            h: 26.0,
            radius: 13.0,
            shown: 1.0,
            words: 1.0,
            voice,
            glow: 1.0,
            color: [156, 203, 255],
            caption: CaptionColors {
                text_color: Some([255, 221, 153]),
                background: Some([20, 43, 72]),
            },
            ..Isle::default()
        };
        // Two pixels of a previously rendered glyph, one fully covered and
        // one half covered. No new font layout is needed to recolour it.
        let words = Bitmap {
            w: 2,
            h: 1,
            px: vec![247, 244, 242, 255, 124, 122, 121, 128],
        };
        let mut b = Bitmap::default();
        let draw = |b: &mut Bitmap, i: &Isle| {
            isle(
                b,
                1.0,
                [4, 4],
                [112, 30],
                i,
                (&words, [58, 28]),
                &Bitmap::default(),
            )
        };
        draw(&mut b, &island);
        assert_eq!(at(&b, 54.0, 24.0), [153, 221, 255, 255]);
        assert_eq!(at(&b, 55.0, 24.0), [113, 132, 138, 255]);
        assert_eq!(at(&b, 56.0, 24.0), [72, 43, 20, 255]);
        island.caption.text_color = None;
        draw(&mut b, &island);
        assert_eq!(at(&b, 54.0, 24.0), [247, 244, 242, 255]);
        assert_eq!(at(&b, 56.0, 24.0), [72, 43, 20, 255]);
        island.caption.background = None;
        draw(&mut b, &island);
        assert!(at(&b, 56.0, 24.0)[0] > 100, "original voice glow");
    }

    #[test]
    fn the_island_holds_words_an_orb_and_a_glow() {
        let i = Isle {
            x: 10.0,
            y: 6.0,
            w: 100.0,
            h: 26.0,
            radius: 13.0,
            shown: 1.0,
            words: 1.0,
            color: [156, 203, 255],
            ..Isle::default()
        };
        let words = Bitmap {
            w: 4,
            h: 4,
            px: vec![255; 64],
        };
        let ink = [0x0f, 0x0c, 0x0b, 255];
        let mut b = Bitmap::default();
        isle(
            &mut b,
            1.0,
            [4, 4],
            [112, 30],
            &i,
            (&words, [70, 18]),
            &Bitmap::default(),
        );
        assert_eq!(at(&b, 50.0, 6.0), ink);
        assert_eq!(at(&b, 6.0, 2.0)[3], 0, "round corners");
        assert_eq!(at(&b, 50.0, 1.0), [31; 4], "a thin line round it");
        assert_eq!(at(&b, 67.0, 15.0), [255; 4], "the words");

        let orb = Orb {
            at: [19.0, 13.0],
            shown: 1.0,
            ..Orb::default()
        };
        isle(
            &mut b,
            1.0,
            [4, 4],
            [112, 30],
            &Isle { orb, ..i },
            (&words, [70, 18]),
            &Bitmap::default(),
        );
        let bright = |x: std::ops::Range<u32>| {
            x.flat_map(|x| (2..28).map(move |y| (x, y)))
                .filter(|(x, y)| at(&b, *x as f32, *y as f32)[0] > 60)
                .count()
        };
        assert!(bright(15..36) > 20 && bright(37..60) == 0);

        let mut voice = Voice::default();
        (0..60).for_each(|_| voice.hear(0.8, 0.02));
        isle(
            &mut b,
            1.0,
            [4, 4],
            [112, 30],
            &Isle {
                voice,
                glow: 1.0,
                ..i
            },
            (&words, [70, 18]),
            &Bitmap::default(),
        );
        let [blue, _, red, a] = at(&b, 56.0, 24.0);
        assert!(
            a == 255 && blue > 100 && red > 50 && blue > red,
            "{red} {blue}"
        );
        assert_eq!(at(&b, 12.0, 14.0), ink, "only in the middle");
    }
}
