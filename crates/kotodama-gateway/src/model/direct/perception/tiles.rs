//! Reduce one baseline JPEG to local tile statistics. Only the categorical
//! location and extent of a change can cross the prompt boundary.

use kotodama_proto::VideoFrame;

const COLS: usize = 24;
const ROWS: usize = 16;
const CELLS: usize = COLS * ROWS;

pub(super) fn within_budget(f: &VideoFrame) -> bool {
    let (w, h) = (usize::from(f.width), usize::from(f.height));
    (COLS..=4096).contains(&w)
        && (ROWS..=4096).contains(&h)
        && w * h <= 4 * 1024 * 1024
        && f.jpeg.len() <= 4 * 1024 * 1024
        && f.jpeg.capacity() <= 8 * 1024 * 1024
        && f.jpeg.starts_with(&[0xff, 0xd8])
        && f.jpeg.ends_with(&[0xff, 0xd9])
}

// decode_jpeg allocates according to the encoded dimensions. Accept only
// bounded, single-scan baseline data like the client encoder produces. Skip
// length-delimited metadata, never search it for a plausible SOF marker.
fn baseline(f: &VideoFrame) -> Option<()> {
    let mut rest = f.jpeg.get(2..f.jpeg.len().checked_sub(2)?)?;
    let mut components = None;
    for _ in 0..64 {
        let &[0xff, marker, a, b, ..] = rest else {
            return None;
        };
        let end = 2 + usize::from(u16::from_be_bytes([a, b]));
        let body = rest.get(4..end)?;
        rest = rest.get(end..)?;
        match marker {
            0xc0 if components.is_none() => {
                let &[8, y, yy, x, xx, n @ (1 | 3), ref spec @ ..] = body else {
                    return None;
                };
                if u16::from_be_bytes([x, xx]) != f.width
                    || u16::from_be_bytes([y, yy]) != f.height
                    || spec.len() != 3 * usize::from(n)
                    || spec
                        .as_chunks::<3>()
                        .0
                        .iter()
                        .any(|c| !matches!(c[1], 0x11 | 0x21 | 0x22))
                {
                    return None;
                }
                components = Some(n);
            }
            0xda => {
                let n = components?;
                if body.len() != 4 + 2 * usize::from(n)
                    || body[0] != n
                    || !body.ends_with(&[0, 63, 0])
                    || rest.is_empty()
                {
                    return None;
                }
                // No second image, scan, or dimensions hidden in the payload.
                while let Some(pos) = rest.iter().position(|&byte| byte == 0xff) {
                    if !matches!(rest.get(pos + 1), Some(0 | 0xd0..=0xd7)) {
                        return None;
                    }
                    rest = &rest[pos + 2..];
                }
                return Some(());
            }
            0xc4 | 0xdb | 0xdd | 0xe0..=0xef | 0xfe => {}
            _ => return None,
        }
    }
    None
}

pub(super) fn decode(f: &VideoFrame) -> Option<Grid> {
    if !within_budget(f) {
        return None;
    }
    baseline(f)?;
    let rgb = kotodama_media::decode_jpeg(&f.jpeg).ok()?;
    if rgb.dimensions() != (f.width.into(), f.height.into()) {
        return None;
    }
    let (w, h) = (usize::from(f.width), usize::from(f.height));
    let pixels = rgb.as_raw().as_chunks::<3>().0;
    Some(Grid(Box::new(std::array::from_fn(|i| {
        let (col, row) = (i % COLS, i / COLS);
        // Stratified samples at tile sub-cell centers. Cost after decode is
        // independent of stream size (6,144 samples, even for a 4 MP screen).
        let mut sum = [0u16; 3];
        let mut light = [0u16; 16];
        for (j, value) in light.iter_mut().enumerate() {
            let x = (8 * col + 2 * (j % 4) + 1) * w / (8 * COLS);
            let y = (8 * row + 2 * (j / 4) + 1) * h / (8 * ROWS);
            let [r, g, b] = pixels[y * w + x].map(u16::from);
            sum[0] += r;
            sum[1] += g;
            sum[2] += b;
            *value = (r + 2 * g + b) / 4;
        }
        let mean = light.iter().sum::<u16>() / 16;
        let mut pattern = 0;
        let mut detail = 0;
        for value in light {
            detail += value.abs_diff(mean);
            pattern = (pattern << 1) | u16::from(value + 20 < mean);
        }
        Tile {
            color: sum.map(|s| (s / 64) as u8),
            detail: (detail / 16) as u8,
            pattern,
        }
    }))))
}

struct Tile {
    color: [u8; 3],
    detail: u8,
    pattern: u16,
}

impl Tile {
    fn changed(&self, other: &Self) -> bool {
        self.color
            .iter()
            .zip(other.color)
            .any(|(a, b)| a.abs_diff(b) >= 4)
            || self.detail.abs_diff(other.detail) >= 14
            || (self.detail.max(other.detail) >= 12
                && (self.pattern ^ other.pattern).count_ones() >= 3)
    }
}

pub(super) struct Grid(Box<[Tile; CELLS]>);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Extent {
    View,
    Window,
    Local,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Change {
    pub extent: Extent,
    pub location: &'static str,
    pub compact: bool,
    pub substantial: bool,
}

impl Grid {
    fn differences<'a>(&'a self, other: &'a Self) -> impl Iterator<Item = usize> + 'a {
        self.0
            .iter()
            .zip(other.0.iter())
            .enumerate()
            .filter_map(|(i, (a, b))| a.changed(b).then_some(i))
    }

    pub(super) fn resembles(&self, other: &Self) -> bool {
        self.differences(other).nth(3).is_none()
    }

    pub(super) fn change(&self, other: &Self) -> Option<Change> {
        let mut changed = [false; CELLS];
        let mut total = 0;
        for i in self.differences(other) {
            changed[i] = true;
            total += 1;
        }
        if total < 4 {
            return None;
        }
        // A cursor or clock in the opposite corner must not turn a small
        // dialog into a screen-wide bounding box. Find the largest island.
        let mut largest = Island::default();
        let mut pending = Vec::with_capacity(CELLS);
        for start in 0..CELLS {
            if !std::mem::take(&mut changed[start]) {
                continue;
            }
            let mut island = Island::default();
            pending.push(start);
            while let Some(i) = pending.pop() {
                let (x, y) = (i % COLS, i / COLS);
                island.include(x, y);
                let mut visit = |j| {
                    if std::mem::take(&mut changed[j]) {
                        pending.push(j);
                    }
                };
                if x > 0 {
                    visit(i - 1);
                }
                if x + 1 < COLS {
                    visit(i + 1);
                }
                if y > 0 {
                    visit(i - COLS);
                }
                if y + 1 < ROWS {
                    visit(i + COLS);
                }
            }
            if island.count > largest.count {
                largest = island;
            }
        }
        largest.classify(total)
    }
}

#[derive(Default)]
struct Island {
    count: usize,
    left: usize,
    top: usize,
    right: usize,
    bottom: usize,
}

impl Island {
    fn include(&mut self, x: usize, y: usize) {
        if self.count == 0 {
            self.left = x;
            self.top = y;
        }
        self.count += 1;
        self.left = self.left.min(x);
        self.top = self.top.min(y);
        self.right = self.right.max(x);
        self.bottom = self.bottom.max(y);
    }

    fn classify(self, total: usize) -> Option<Change> {
        let w = self.right - self.left + 1;
        let h = self.bottom - self.top + 1;
        let broad = total >= CELLS / 2 || (total >= CELLS / 5 && self.count * 2 < total);
        if !broad && self.count < 4 {
            return None;
        }
        let extent = if broad {
            Extent::View
        } else if self.count >= CELLS / 7 && w >= 5 && h >= 4 {
            Extent::Window
        } else {
            Extent::Local
        };
        let col = (self.left + self.right + 1) * 3 / (2 * COLS);
        let row = (self.top + self.bottom + 1) * 3 / (2 * ROWS);
        let location = [
            "top left",
            "top center",
            "top right",
            "middle left",
            "center",
            "middle right",
            "bottom left",
            "bottom center",
            "bottom right",
        ][row * 3 + col];
        Some(Change {
            extent,
            location,
            compact: !broad
                && w >= 2
                && h >= 2
                && total <= CELLS / 3
                && self.count * 4 >= 3 * total
                && self.count * 2 >= w * h,
            substantial: broad || self.count >= CELLS / 24,
        })
    }
}
