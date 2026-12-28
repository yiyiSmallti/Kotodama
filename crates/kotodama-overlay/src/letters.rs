//! Lays out and draws the words in the island.

use cosmic_text::{
    Align, Attrs, Buffer, Color, Family, FontSystem, Metrics, Shaping, SwashCache, Weight, Wrap,
};

use crate::paint::Bitmap;
use crate::scene::{Body, Page, Rect, STOP_SIZE};

/// Fonts that suit Chinese and Latin letters alike, best first.
const FAMILIES: &[&str] = if cfg!(target_os = "macos") {
    &["PingFang SC", "Hiragino Sans GB", "Helvetica Neue"]
} else if cfg!(windows) {
    &["Microsoft YaHei UI", "Microsoft YaHei", "Segoe UI"]
} else {
    &[
        "Noto Sans CJK SC",
        "Noto Sans SC",
        "Source Han Sans SC",
        "WenQuanYi Micro Hei",
        "Noto Sans",
        "DejaVu Sans",
    ]
};

const SIZE: f32 = 13.0;
const LINE: f32 = 20.0;
/// Widest line of words.
const WIDEST: f32 = 394.0;
/// Room beside the words, and above and below a caption.
const SIDE: f32 = 13.0;
const ABOVE: f32 = 3.0;
/// Around the buttons of a question, between its text and them, and between the two.
const EDGE: f32 = 4.0;
const GAP: f32 = 12.0;
const APART: f32 = 6.0;
/// Keep even a one-glyph choice easy to hit without invisible padding.
const BUTTON: f32 = 24.0;
const MIN_BUTTON_WIDTH: f32 = 44.0;
const BESIDE: f32 = 10.0;
const LABEL: f32 = 12.0;

pub(crate) const TEXT: [u8; 3] = [0xf2, 0xf4, 0xf7];
const YES: [u8; 3] = [0xee, 0xf1, 0xf5];
const ON_YES: [u8; 3] = [0x0c, 0x0d, 0x10];

/// One run of text, laid out in device pixels.
struct Line {
    text: Buffer,
    color: [u8; 3],
    /// Top left corner, device pixels.
    at: [f32; 2],
}

impl Line {
    fn draw(&mut self, fonts: &mut FontSystem, glyphs: &mut SwashCache, out: &mut Bitmap) {
        let [x0, y0] = self.at.map(|v| v.round() as i32);
        let [r, g, b] = self.color;
        self.text
            .draw(fonts, glyphs, Color::rgb(r, g, b), |x, y, w, h, c| {
                for y in y0 + y..y0 + y + h as i32 {
                    for x in x0 + x..x0 + x + w as i32 {
                        if (0..out.w as i32).contains(&x) && (0..out.h as i32).contains(&y) {
                            let [r, g, b, a] = c.as_rgba();
                            out.lay(x as u32, y as u32, [r, g, b], a as f32 / 255.0);
                        }
                    }
                }
            });
    }
}

pub struct Letters {
    fonts: FontSystem,
    glyphs: SwashCache,
    family: Option<&'static str>,
    scale: f32,
    page: Page,
    lines: Vec<Line>,
    painted: Option<Option<bool>>,
    /// Independent of the subtitle's colour, wrapping and fade.
    pub stop_label: Bitmap,
}

impl Letters {
    /// Reads the names of all fonts on this machine; takes a moment.
    pub fn new(scale: f32) -> Self {
        let fonts = FontSystem::new();
        let has = |name: &str| {
            fonts
                .db()
                .faces()
                .any(|f| f.families.iter().any(|(n, _)| n == name))
        };
        let family = FAMILIES.iter().copied().find(|n| has(n));
        let mut letters = Self {
            fonts,
            glyphs: SwashCache::new(),
            family,
            scale,
            page: Page::default(),
            lines: Vec::new(),
            painted: None,
            stop_label: Bitmap::default(),
        };
        let (text, w, h) = letters.set("停手", LABEL, LINE, 600, STOP_SIZE[0]);
        let [width, height] = STOP_SIZE;
        letters.stop_label.clear(
            (width * scale).ceil() as u32,
            (height * scale).ceil() as u32,
        );
        // The square on the left and the text are centred as a group.
        Line {
            text,
            color: ON_YES,
            at: [(width + 14.0 - w) * scale / 2.0, (height - h) * scale / 2.0],
        }
        .draw(
            &mut letters.fonts,
            &mut letters.glyphs,
            &mut letters.stop_label,
        );
        letters
    }

    pub fn family(&self) -> &str {
        self.family.unwrap_or("sans-serif")
    }

    /// A bounded, padded note. Share fonts and glyphs without replacing the
    /// island's layout or invalidating the hover state of an approval.
    pub fn note(&mut self, text: &str, screen: [u32; 2]) -> Bitmap {
        let s = self.scale;
        let [width, height] = screen.map(|v| v as f32 / s);
        let room = (width - 36.0).clamp(SIZE, 290.0);
        let lines = ((height - 28.0) / LINE).floor().clamp(1.0, 8.0);
        let text = text.trim();
        let mut layout = self.set(text, SIZE, LINE, 500, room);
        if layout.2 > lines * LINE {
            // Keep whole UTF-8 characters, including for explicit line breaks.
            let ends: Vec<_> = text.char_indices().map(|(i, _)| i).collect();
            let mut fit = |end| self.set(&format!("{}…", &text[..end]), SIZE, LINE, 500, room);
            let n = ends.partition_point(|&end| fit(end).2 <= lines * LINE);
            layout = fit(ends[n.saturating_sub(1)]);
        }
        let (text, w, h) = layout;
        let mut out = Bitmap::default();
        out.clear(
            ((w + 22.0) * s).ceil() as u32,
            ((h + 12.0) * s).ceil() as u32,
        );
        Line {
            text,
            color: TEXT,
            at: [11.0 * s, 6.0 * s],
        }
        .draw(&mut self.fonts, &mut self.glyphs, &mut out);
        out
    }

    /// Lays out `text` no wider than `widest`; returns it with its size in logical pixels.
    fn set(
        &mut self,
        text: &str,
        size: f32,
        line: f32,
        bold: u16,
        widest: f32,
    ) -> (Buffer, f32, f32) {
        let s = self.scale;
        let mut b = Buffer::new(&mut self.fonts, Metrics::new(size * s, line * s));
        b.set_wrap(Wrap::WordOrGlyph);
        b.set_size(Some((widest * s).ceil()), None);
        let family = self.family.map_or(Family::SansSerif, Family::Name);
        let attrs = Attrs::new().family(family).weight(Weight(bold));
        b.set_text(text, &attrs, Shaping::Advanced, Some(Align::Left));
        b.shape_until_scroll(&mut self.fonts, false);
        let (mut w, mut rows) = (0.0f32, 0);
        for run in b.layout_runs() {
            w = w.max(run.line_w);
            rows += 1;
        }
        (b, (w / s).ceil(), rows.max(1) as f32 * line)
    }

    /// Measures `body` and keeps the layout for [`Letters::paint`].
    pub fn lay(&mut self, body: &Body, widest: f32) -> Page {
        self.lines.clear();
        self.painted = None;
        let s = self.scale;
        self.page = match body {
            Body::Empty => Page::default(),
            Body::Caption(text) => {
                let room = (widest - 2.0 * SIDE).clamp(60.0, WIDEST);
                let (b, w, h) = self.set(text, SIZE, LINE, 500, room);
                self.lines.push(Line {
                    text: b,
                    color: TEXT,
                    at: [SIDE * s, ABOVE * s],
                });
                Page {
                    w: w + 2.0 * SIDE,
                    h: h + 2.0 * ABOVE,
                    ..Page::default()
                }
            }
            Body::Question { text, no, yes } => {
                let (b_no, text_no, h_b) = self.set(no, LABEL, LINE, 600, 200.0);
                let (b_yes, text_yes, _) = self.set(yes, LABEL, LINE, 600, 200.0);
                let [w_no, w_yes] =
                    [text_no, text_yes].map(|w| (w + 2.0 * BESIDE).max(MIN_BUTTON_WIDTH));
                let taken = SIDE + GAP + w_no + APART + w_yes + EDGE;
                let room = (widest - taken).clamp(60.0, WIDEST);
                let (b, w, h) = self.set(text, SIZE, LINE, 500, room);
                let height = (h + 2.0 * EDGE).max(BUTTON + 6.0);
                let y = (height - BUTTON) / 2.0;
                let no = Rect {
                    x: SIDE + w + GAP,
                    y,
                    w: w_no,
                    h: BUTTON,
                };
                let yes = Rect {
                    x: no.x + no.w + APART,
                    y,
                    w: w_yes,
                    h: BUTTON,
                };
                let label = |r: Rect, width: f32| {
                    [
                        (r.x + (r.w - width) / 2.0) * s,
                        (r.y + (BUTTON - h_b) / 2.0) * s,
                    ]
                };
                self.lines = vec![
                    Line {
                        text: b,
                        color: TEXT,
                        at: [SIDE * s, (height - h) / 2.0 * s],
                    },
                    Line {
                        text: b_no,
                        color: TEXT,
                        at: label(no, text_no),
                    },
                    Line {
                        text: b_yes,
                        color: ON_YES,
                        at: label(yes, text_yes),
                    },
                ];
                Page {
                    w: yes.x + yes.w + EDGE,
                    h: height,
                    no,
                    yes,
                }
            }
        };
        self.page
    }

    /// Draws the letters, unless they are the same as last time; returns whether it did. `over`
    /// is the button under the mouse.
    pub fn paint(&mut self, out: &mut Bitmap, over: Option<bool>) -> bool {
        if self.lines.is_empty() || self.painted == Some(over) {
            return false;
        }
        self.painted = Some(over);
        let s = self.scale;
        out.clear(
            (self.page.w * s).round().max(1.0) as u32,
            (self.page.h * s).round().max(1.0) as u32,
        );
        if self.page.yes.w > 0.0 {
            let no = if over == Some(false) { 0.24 } else { 0.14 };
            pill(out, self.page.no, s, [255; 3], no);
            let yes = if over == Some(true) { [255; 3] } else { YES };
            pill(out, self.page.yes, s, yes, 1.0);
        }
        for l in &mut self.lines {
            l.draw(&mut self.fonts, &mut self.glyphs, out);
        }
        true
    }
}

/// A button: a bar with round ends.
fn pill(b: &mut Bitmap, r: Rect, s: f32, color: [u8; 3], alpha: f32) {
    let (x, y, w, h) = (r.x * s, r.y * s, r.w * s, r.h * s);
    for py in y.floor() as u32..((y + h).ceil() as u32).min(b.h) {
        for px in x.floor() as u32..((x + w).ceil() as u32).min(b.w) {
            let d = r.pill_distance([(px as f32 + 0.5) / s, (py as f32 + 0.5) / s]) * s;
            b.lay(px, py, color, alpha * (0.5 - d).clamp(0.0, 1.0));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caption(text: &str) -> Body {
        Body::Caption(text.into())
    }
    fn ink(b: &Bitmap, x: std::ops::Range<u32>) -> u64 {
        (0..b.h)
            .flat_map(|y| x.clone().map(move |x| (x, y)))
            .map(|(x, y)| b.px[((y * b.w + x) * 4 + 3) as usize] as u64)
            .sum()
    }

    #[test]
    fn captions_and_questions() {
        let mut l = Letters::new(2.0);
        let mut pic = Bitmap::default();
        let one = l.lay(&caption("好，先填开票日期。"), 1400.0);
        assert_eq!(one.h, 26.0);
        assert!(l.paint(&mut pic, None));
        assert_eq!([pic.w, pic.h], [(one.w * 2.0) as u32, 52]);
        let side = (SIDE * 2.0) as u32;
        assert_eq!(
            ink(&pic, 0..side - 2) + ink(&pic, pic.w - side + 2..pic.w),
            0
        );
        assert!(ink(&pic, side..pic.w - side) > 0);
        assert!(!l.paint(&mut pic, None), "nothing new to draw");
        let more = l.lay(&caption(&"长".repeat(54)), 1400.0);
        assert_eq!(more.h, 6.0 + 2.0 * LINE);
        assert!(more.w <= 420.0);

        let q = Body::Question {
            text: "按下「提交按钮」？".into(),
            no: "不按".into(),
            yes: "按下".into(),
        };
        let p = l.lay(&q, 1400.0);
        assert_eq!(p.h, 30.0);
        assert!(p.no.x + p.no.w < p.yes.x && p.yes.x + p.yes.w < p.w);
        let at = |b: &Bitmap| {
            let (x, y) = ((p.yes.x + 5.0) * 2.0, (p.yes.y + 11.0) * 2.0);
            let i = (y as u32 * b.w + x as u32) as usize * 4;
            [b.px[i + 2], b.px[i + 1], b.px[i], b.px[i + 3]]
        };
        assert!(l.paint(&mut pic, None));
        assert_eq!(at(&pic), [0xee, 0xf1, 0xf5, 255]);
        assert!(l.paint(&mut pic, Some(true)));
        assert_eq!(at(&pic), [255; 4]);
        // Everything that is to be allowed can be read, however long it is.
        let long = Body::Question {
            text: format!("输入「{}」？", "sudo rm -rf /var/log/nginx ".repeat(8)),
            no: "不输".into(),
            yes: "输入".into(),
        };
        let tall = l.lay(&long, 1400.0);
        assert!(tall.h > 80.0 && tall.w < 560.0);
    }
}
