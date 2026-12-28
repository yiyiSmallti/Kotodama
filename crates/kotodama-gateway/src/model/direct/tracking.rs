//! Translation-only evidence for local overlays. Never use a match to dispatch
//! input. All JPEG decodes and searches run on a bounded blocking worker.

use kotodama_proto::{Annotation, AnnotationKind, Size, VideoFrame};

// Bound the number of global uniqueness searches per observation. The scene
// also budgets annotation updates and clears against the gateway's rate limit.
pub(super) const MAX_TARGETS: usize = 4;

// A caption may be longer than the visual feature used to find it. Keep
// the original search radius (including one outline pixel on either side).
const FOCUS_SPAN: usize = 160;
const MAX_FOCUS_RADIUS: usize = FOCUS_SPAN / 2 + 1;

// Last verified translations are vetoes only, never a nearest-match bias.
// A missing slot has been retired and must never be searched or revived.
pub(super) type Offsets = [Option<(i32, i32)>; MAX_TARGETS];
pub(super) const ORIGINAL: Offsets = [Some((0, 0)); MAX_TARGETS];

pub(super) struct Reference {
    w: usize,
    h: usize,
    // One immutable baseline for the whole lease. Never learn a replacement
    // from a previous translation or keep a history of decoded screens.
    source: Vec<u8>,
    anchors: Vec<Option<Anchor>>,
}

struct Anchor {
    mark: Annotation,
    area: Area,
    // Only a featureless centre can ask for a separate text proof. Failed
    // uniqueness or a changed/occluded visual match is a hard veto.
    patch: Option<Patch>,
}

#[derive(Default)]
pub(super) struct Observation {
    pub marks: Vec<Option<Annotation>>,
    pub changed: bool,
}

// Split expensive scans once, never once per mark. Small dirty regions and
// concurrent sessions stay on their own blocking worker. Both halves borrow
// the same RGB buffers, return in input order and finish before the job does.
fn map_targets<T: Sync, U: Send>(
    items: &[T],
    pixels: usize,
    visit: impl Fn(usize, &T) -> U + Sync,
) -> Vec<U> {
    static EXTRA: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let scan =
        |range: std::ops::Range<usize>| range.map(|i| visit(i, &items[i])).collect::<Vec<_>>();
    if items.len() > 1 && pixels >= 512 * 1024 {
        if let Ok(_slot) = EXTRA.try_lock() {
            let mid = items.len().div_ceil(2);
            return std::thread::scope(|scope| {
                let Ok(left) = std::thread::Builder::new()
                    .name("overlay-search".into())
                    .spawn_scoped(scope, || scan(0..mid))
                else {
                    return scan(0..items.len());
                };
                let right = scan(mid..items.len());
                let mut results = left
                    .join()
                    .unwrap_or_else(|err| std::panic::resume_unwind(err));
                results.extend(right);
                results
            });
        }
    }
    scan(0..items.len())
}

impl Reference {
    pub fn prepare(before: &VideoFrame, marks: &[Annotation]) -> Option<Self> {
        let (w, h) = (usize::from(before.width), usize::from(before.height));
        if !(1..=MAX_TARGETS).contains(&marks.len())
            || !(1..=4096).contains(&w)
            || !(1..=4096).contains(&h)
            || w * h > 4_194_304
        {
            return None;
        }
        let size = Size::new(w as u32, h as u32);
        let source = decode(before)?;
        let pixels = source.as_chunks::<3>().0;
        let anchors = map_targets(marks, w * h, |_, mark| {
            if mark.text.len() > 4 * 256 || mark.validate(size).is_err() {
                return None;
            }
            let area = Area::target(mark, w, h)?;
            let patch = Patch::focused(pixels, w, h, area);
            if let Some(patch) = &patch {
                // Another original could have survived while this one vanished.
                patch.unique(pixels, pixels, w, h, None)?;
            }
            Some(Anchor {
                mark: mark.clone(),
                area,
                patch,
            })
        });
        Some(Self {
            w,
            h,
            source,
            anchors,
        })
    }

    pub fn needs_text(&self) -> bool {
        matches!(&self.anchors[..], [Some(Anchor { patch: None, .. })])
    }

    pub fn observe(
        &self,
        after: &VideoFrame,
        previous: Offsets,
        text_boxes: impl Fn() -> Option<(Annotation, Annotation)> + Sync,
    ) -> Option<Observation> {
        let (w, h) = (self.w, self.h);
        if (usize::from(after.width), usize::from(after.height)) != (w, h) {
            return None;
        }
        let current = decode(after)?;
        let dest = current.as_chunks::<3>().0;
        let pixels = self.source.as_chunks::<3>().0;
        let changes = Changes::between(pixels, dest, w, h);
        let size = Size::new(w as u32, h as u32);
        let work = if previous[..self.anchors.len()].iter().flatten().count() > 1 {
            changes.search_pixels()
        } else {
            0
        };
        let mut marks = map_targets(&self.anchors, work, |slot, anchor| {
            let last = previous[slot]?;
            let anchor = anchor.as_ref()?;
            let (dx, dy, evidence) = if let Some(patch) = &anchor.patch {
                let (x, y) = patch.unique(pixels, dest, w, h, Some(&changes))?;
                (x - patch.area.x as i32, y - patch.area.y as i32, patch.area)
            } else if self.needs_text() {
                // OCR alone cannot prove the mark survived. Verify the full
                // label AND the annotated control at that translation.
                let (old, new) = text_boxes()?;
                old.validate(size).ok()?;
                new.validate(size).ok()?;
                let a = Area::target(&old, w, h)?;
                let b = Area::target(&new, w, h)?;
                if (a.w, a.h) != (b.w, b.h) || !a.agrees(b, pixels, dest, w, h) {
                    return None;
                }
                (b.x as i32 - a.x as i32, b.y as i32 - a.y as i32, a)
            } else {
                return None;
            };
            if (dx.abs_diff(last.0) as usize >= evidence.w
                || dy.abs_diff(last.1) as usize >= evidence.h)
                && evidence.remains(pixels, dest, w, last)
            {
                return None;
            }
            let mut mark = anchor.mark.clone();
            for p in &mut mark.points {
                p.x += dx;
                p.y += dy;
            }
            // In particular, an arrow's tail can leave the screen. Never clamp.
            mark.validate(size).ok()?;
            let moved = Area::target(&mark, w, h)?;
            anchor
                .area
                .agrees(moved, pixels, dest, w, h)
                .then_some(mark)
        });
        // Independent templates can still converge on the very same control.
        // Reject every participant in a collision, regardless of input order.
        let mut conflicts = 0u8;
        for (i, a) in marks.iter().enumerate() {
            let Some(a) = a.as_ref().and_then(|m| Area::target(m, w, h)) else {
                continue;
            };
            for (j, b) in marks.iter().enumerate().skip(i + 1) {
                let Some(b) = b.as_ref().and_then(|m| Area::target(m, w, h)) else {
                    continue;
                };
                if (a.x + a.w / 2).abs_diff(b.x + b.w / 2) <= 3
                    && (a.y + a.h / 2).abs_diff(b.y + b.h / 2) <= 3
                {
                    conflicts |= (1 << i) | (1 << j);
                }
            }
        }
        for (i, mark) in marks.iter_mut().enumerate() {
            if conflicts & (1 << i) != 0 {
                *mark = None;
            }
        }
        Some(Observation {
            marks,
            changed: changes.important,
        })
    }
}

// Every differing pixel falls inside the bounds of its band. The sparse RGB
// samples are only used to revoke narration, never to accept a location.
struct Changes {
    bands: Vec<(usize, usize)>,
    important: bool,
}

impl Changes {
    const BAND: usize = 16;
    const BLOCK: usize = 64;

    fn search_pixels(&self) -> usize {
        self.bands
            .iter()
            .map(|&(lo, hi)| hi.saturating_sub(lo) * Self::BAND)
            .sum()
    }

    // The original was exhaustively searched. A competing candidate outside
    // its peak must overlap changed pixels, including at the screen edges.
    fn candidates(&self, area: Area, y: i32, top: usize, height: usize) -> (i32, i32) {
        let mut bounds = if y.abs_diff(area.y as i32) <= 2 {
            (area.x as i32 - 2, area.x as i32 + 2)
        } else {
            (i32::MAX, i32::MIN)
        };
        for &(lo, hi) in &self.bands[top / Self::BAND..=(top + height - 1) / Self::BAND] {
            if lo < hi {
                bounds.0 = bounds.0.min(lo as i32 - area.w as i32 + 1);
                bounds.1 = bounds.1.max(hi as i32 - 1);
            }
        }
        bounds
    }

    fn between(a: &[Pixel], b: &[Pixel], w: usize, h: usize) -> Self {
        // A small indicator may blink, but a new panel, local block of text
        // or dimmed background invalidates a description even when the
        // control itself is stationary. Always compare with the original.
        let step = (w.max(h) / 320).clamp(1, 8);
        let limit = (w * h / 64).max(128);
        let mut strong = 0;
        let mut moderate = 0;
        let cols = w.div_ceil(32) + 1;
        let mut cells = vec![0usize; cols * (h.div_ceil(32) + 1)];
        let mut bands = vec![(w, 0); h.div_ceil(Self::BAND)];
        for (y, (left, right)) in a.chunks_exact(w).zip(b.chunks_exact(w)).enumerate() {
            if left == right {
                continue;
            }
            let (lo, hi) = &mut bands[y / Self::BAND];
            for (i, (p, q)) in left
                .chunks(Self::BLOCK)
                .zip(right.chunks(Self::BLOCK))
                .enumerate()
            {
                let x = i * Self::BLOCK;
                if (x < *lo || x + p.len() > *hi) && p != q {
                    *lo = (*lo).min(x);
                    *hi = (*hi).max(x + p.len());
                }
            }
            if strong >= limit || y % step != 0 {
                continue;
            }
            for x in ((y / step) % step..w).step_by(step) {
                let delta = distance(&left[x], &right[x]);
                if delta > 20 {
                    moderate += step * step;
                }
                if delta > 40 {
                    strong += step * step;
                    cells[(y / 32) * cols + x / 32] += step * step;
                }
            }
        }
        // Overlapping 64x64 windows avoid a blind spot at cell boundaries.
        let important = strong >= limit
            || moderate >= (w * h / 8).max(128)
            || strong >= 640
                && cells
                    .chunks_exact(cols)
                    .zip(cells.chunks_exact(cols).skip(1))
                    .any(|(a, b)| (0..cols - 1).any(|x| a[x] + a[x + 1] + b[x] + b[x + 1] >= 640));
        Self { bands, important }
    }
}

// Keep the single-target entry point for other display-only callers.
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn locate(
    before: &VideoFrame,
    after: &VideoFrame,
    mark: &Annotation,
) -> Option<Annotation> {
    Reference::prepare(before, std::slice::from_ref(mark))?
        .observe(after, ORIGINAL, || None)?
        .marks
        .pop()?
}

// The media decoder allocates from the JPEG header, not the packet dimensions.
// Walk length-prefixed segments up to the baseline scan written by our encoder
// before handing it the bytes. Reject mismatches, incomplete scans and excess
// metadata, including misleading marker bytes embedded inside APP segments.
fn decode(frame: &VideoFrame) -> Option<Vec<u8>> {
    let bytes = &frame.jpeg;
    if bytes.len() > 16 * 1024 * 1024 || !bytes.ends_with(&[0xff, 0xd9]) {
        return None;
    }
    let mut rest = bytes.strip_prefix(&[0xff, 0xd8])?;
    let mut found = false;
    for _ in 0..64 {
        let &[0xff, marker, a, b, ..] = rest else {
            return None;
        };
        let end = 2 + usize::from(u16::from_be_bytes([a, b]));
        let body = rest.get(4..end)?;
        match marker {
            0xc0 if !found => {
                let &[8, y, yy, x, xx, ..] = body else {
                    return None;
                };
                if u16::from_be_bytes([x, xx]) != frame.width
                    || u16::from_be_bytes([y, yy]) != frame.height
                {
                    return None;
                }
                found = true;
            }
            0xda if found => {
                let rgb = kotodama_media::decode_jpeg(bytes).ok()?;
                return (rgb.dimensions() == (frame.width.into(), frame.height.into()))
                    .then(|| rgb.into_raw());
            }
            0xc4 | 0xdb | 0xdd | 0xe0..=0xef | 0xfe => {}
            _ => return None,
        }
        rest = &rest[end..];
    }
    None
}

#[derive(Clone, Copy)]
struct Area {
    x: usize,
    y: usize,
    w: usize,
    h: usize,
}

impl Area {
    fn target(mark: &Annotation, w: usize, h: usize) -> Option<Self> {
        use AnnotationKind::*;
        let (left, top, right, bottom) = match mark.kind {
            Circle | Highlight => {
                let (a, b) = (mark.points[0], mark.points[1]);
                (a.x.min(b.x), a.y.min(b.y), a.x.max(b.x), a.y.max(b.y))
            }
            Point | Arrow => {
                // Only the tip of an arrow indicates the target.
                let p = mark.points.last()?;
                if mark.kind == Arrow && *p == mark.points[0] {
                    return None;
                }
                return Some(Self {
                    x: p.x as usize,
                    y: p.y as usize,
                    w: 1,
                    h: 1,
                });
            }
            Clear | Draw | Note => return None,
        };
        let area = Self {
            x: left as usize,
            y: top as usize,
            w: (right - left + 1) as usize,
            h: (bottom - top + 1) as usize,
        };
        // Permit wide labels without admitting arbitrary strips or panels.
        // The entire box still has to agree after the unique centre moves.
        let short = area.w.min(area.h);
        let long = area.w.max(area.h);
        (short >= 5
            && (long <= FOCUS_SPAN || (long <= 2 * FOCUS_SPAN && long <= 8 * short))
            && area.w * area.h <= 16_384
            && area.w * area.h * 4 <= w * h)
            .then_some(area)
    }

    // An off-centre box can reach a neighbouring tile before it reaches
    // the far side of its own tile. Keep only the nearest outline when it
    // encloses a flat fill, so a second copy still vetoes the match.
    fn solid_tile(self, source: &[Pixel], stride: usize, cx: usize, cy: usize) -> Option<Self> {
        let centre = &source[cy * stride + cx];
        let outside = |x: usize, y: usize| distance(centre, &source[y * stride + x]) > 96;
        let left = (self.x..cx).rev().find(|&x| outside(x, cy))?;
        let right = (cx + 1..self.x + self.w).find(|&x| outside(x, cy))?;
        let top = (self.y..cy).rev().find(|&y| outside(cx, y))?;
        let bottom = (cy + 1..self.y + self.h).find(|&y| outside(cx, y))?;
        let w = right - left + 1;
        let h = bottom - top + 1;
        if (w, h) == (self.w, self.h)
            || (top + 1..bottom).any(|y| (left + 1..right).any(|x| outside(x, y)))
        {
            return None;
        }
        Some(Self {
            x: left,
            y: top,
            w,
            h,
        })
    }

    // A partially covered control can leave two characteristic edges at
    // its last location while a new copy wins the full-patch search. For a
    // disjoint jump, surviving colour transitions in both axes veto the move.
    fn remains(self, source: &[Pixel], dest: &[Pixel], w: usize, (dx, dy): (i32, i32)) -> bool {
        let h = dest.len() / w;
        let mut retained = [0usize; 2];
        for y in self.y..self.y + self.h {
            for x in self.x..self.x + self.w {
                let (x2, y2) = ((x as i32 + dx) as usize, (y as i32 + dy) as usize);
                if x2 >= w || y2 >= h {
                    continue;
                }
                let i = y * w + x;
                let j = y2 * w + x2;
                if distance(&source[i], &dest[j]) > 36 {
                    continue;
                }
                for (axis, step) in [2, 2 * w].into_iter().enumerate() {
                    if (axis == 0 && (x + 2 >= self.x + self.w || x2 + 2 >= w))
                        || (axis == 1 && (y + 2 >= self.y + self.h || y2 + 2 >= h))
                    {
                        continue;
                    }
                    if distance(&source[i], &source[i + step]) >= 80
                        && distance(&source[i + step], &dest[j + step]) <= 36
                    {
                        retained[axis] += 1;
                        if retained[0] >= 4 && retained[1] >= 4 {
                            return true;
                        }
                    }
                }
            }
        }
        false
    }

    fn agrees(self, moved: Self, pixels: &[Pixel], dest: &[Pixel], w: usize, h: usize) -> bool {
        // Compare the whole box, or the common visible neighbourhood of two
        // point anchors. Allow isolated ringing, but reject a changed feature.
        let pad = if self.w == 1 { 12 } else { 0 };
        let mut changed = 0;
        let left = pad.min(self.x).min(moved.x);
        let top = pad.min(self.y).min(moved.y);
        let width = left + (self.w + pad).min(w - self.x.max(moved.x));
        let height = top + (self.h + pad).min(h - self.y.max(moved.y));
        let limit = (width * height / 128).clamp(2, 12);
        for row in 0..height {
            let start = |a: Area| (a.y + row - top) * w + a.x - left;
            let (i, j) = (start(self), start(moved));
            for (a, b) in pixels[i..i + width].iter().zip(&dest[j..j + width]) {
                if distance(a, b) > 96 {
                    changed += 1;
                    if changed > limit {
                        return false;
                    }
                }
            }
        }
        true
    }
}

type Pixel = [u8; 3];

fn distance(a: &Pixel, b: &Pixel) -> u8 {
    a[0].abs_diff(b[0])
        .max(a[1].abs_diff(b[1]))
        .max(a[2].abs_diff(b[2]))
}

#[derive(Default)]
struct Edge {
    light: usize,
    dark: usize,
    channel: usize,
    contrast: u8,
}

impl Edge {
    #[inline]
    fn present(&self, pixels: &[Pixel], at: usize) -> bool {
        pixels[at + self.light][self.channel].saturating_sub(pixels[at + self.dark][self.channel])
            >= self.contrast / 3
    }
}

struct Patch {
    area: Area,
    edges: [Edge; 4],
    energy: u32,
}

impl Patch {
    // Grow from the anchor just until there is detail on all four sides.
    // Neighbouring controls must not make two identical icons seem unique.
    fn focused(source: &[Pixel], stride: usize, height: usize, target: Area) -> Option<Self> {
        let cx = target.x + target.w / 2;
        let cy = target.y + target.h / 2;
        // A single point has no stated extent. For a box allow just one
        // pixel outside it, enough to see the outline of a solid tile.
        let pad = if target.w == 1 { 25 } else { 1 };
        let max_radius = (target.w.max(target.h) / 2 + pad + 1).clamp(4, MAX_FOCUS_RADIUS);
        for r in 4..=max_radius {
            let x = cx.saturating_sub(r).max(target.x.saturating_sub(pad));
            let y = cy.saturating_sub(r).max(target.y.saturating_sub(pad));
            let w = (cx + r).min(target.x + target.w + pad).min(stride) - x;
            let h = (cy + r).min(target.y + target.h + pad).min(height) - y;
            if let Some(patch) = Self::new(source, stride, Area { x, y, w, h }) {
                return patch
                    .area
                    .solid_tile(source, stride, cx, cy)
                    .and_then(|tile| Self::new(source, stride, tile))
                    .or(Some(patch));
            }
        }
        None
    }

    fn new(source: &[Pixel], stride: usize, area: Area) -> Option<Self> {
        let start = area.y * stride + area.x;
        let mut edges: [Edge; 4] = Default::default();
        // Look for opposite colour transitions on the same scan line through
        // the middle of the patch. A single curve, or just the corners around
        // a hollow centre, can otherwise satisfy all four edge counts.
        const STRONG: u8 = 60;
        let mut energy = 0u32;
        let axes = [(1, stride, area.w, area.h), (stride, 1, area.h, area.w)];
        for (axis, (step, pitch, span, lines)) in axes.into_iter().enumerate() {
            let mut paired = 0;
            for line in 0..lines {
                // One bit per RGB channel, on either side of the anchor.
                let mut rising = [0u8; 2];
                let mut falling = [0u8; 2];
                for pos in 0..span.saturating_sub(2) {
                    let i = line * pitch + pos * step;
                    let j = i + 2 * step;
                    let (a, b) = (source[start + i], source[start + j]);
                    let side = usize::from(2 * (pos + 1) >= span);
                    let edge = &mut edges[2 * axis + side];
                    let mut contrast = 0;
                    for channel in 0..3 {
                        let diff = a[channel].abs_diff(b[channel]);
                        contrast = contrast.max(diff);
                        if diff >= STRONG {
                            if a[channel] > b[channel] {
                                falling[side] |= 1 << channel;
                            } else {
                                rising[side] |= 1 << channel;
                            }
                        }
                        if diff > edge.contrast {
                            let (light, dark) = if a[channel] > b[channel] {
                                (i, j)
                            } else {
                                (j, i)
                            };
                            *edge = Edge {
                                light,
                                dark,
                                channel,
                                contrast: diff,
                            };
                        }
                    }
                    if contrast >= STRONG {
                        energy += u32::from(contrast).pow(2);
                    }
                }
                if (lines / 4..lines - lines / 4).contains(&line)
                    && (rising[0] & falling[1] != 0 || falling[0] & rising[1] != 0)
                {
                    paired += 1;
                }
            }
            if paired < 3 {
                return None;
            }
        }
        Some(Self {
            area,
            edges,
            energy,
        })
    }

    fn unique(
        &self,
        source: &[Pixel],
        dest: &[Pixel],
        w: usize,
        h: usize,
        changes: Option<&Changes>,
    ) -> Option<(i32, i32)> {
        let area = self.area;
        let start = area.y * w + area.x;
        let mut best = None;
        // Bound even pathological frames full of repeated texture. Exhausting
        // the budget must fail closed, never return a partially searched hit.
        let mut remaining = 8_000_000usize;
        // Allow the thin outline around a tile to fall beyond the image.
        // Otherwise an identical copy flush with the edge escapes the
        // ambiguity check. Only compare pixels visible in both frames.
        let max_x = (w - area.w) as i32;
        let max_y = (h - area.h) as i32;
        for y in -2..=max_y + 2 {
            let top = (-y).max(0) as usize;
            let dest_y = y.max(0) as usize;
            let height = (area.h - top).min(h - dest_y);
            let (lo, hi) =
                changes.map_or((-2, max_x + 2), |c| c.candidates(area, y, dest_y, height));
            'candidate: for x in lo.max(-2)..=hi.min(max_x + 2) {
                let (src, at, width) = if height == area.h && (0..=max_x).contains(&x) {
                    let at = dest_y * w + x as usize;
                    // One horizontal and one vertical edge suffice to run
                    // the full comparison, even if a corner is obscured.
                    if (!self.edges[0].present(dest, at) && !self.edges[1].present(dest, at))
                        || (!self.edges[2].present(dest, at) && !self.edges[3].present(dest, at))
                    {
                        continue;
                    }
                    (start, at, area.w)
                } else {
                    let left = (-x).max(0) as usize;
                    let dest_x = x.max(0) as usize;
                    let width = (area.w - left).min(w - dest_x);
                    let src = start + top * w + left;
                    let at = dest_y * w + dest_x;
                    let centre = height / 2 * w + width / 2;
                    if distance(&source[src + centre], &dest[at + centre]) > 96 {
                        continue;
                    }
                    (src, at, width)
                };
                // Compare full RGB to distinguish similar-luminance icons.
                // Discount JPEG noise, then scale by edge energy so whitespace
                // cannot overwhelm a small missing glyph.
                let mut error = 0u32;
                for row in 0..height {
                    remaining = remaining.checked_sub(width)?;
                    let i = src + row * w;
                    let j = at + row * w;
                    for (a, b) in source[i..i + width].iter().zip(&dest[j..j + width]) {
                        error += u32::from(distance(a, b).saturating_sub(20)).pow(2);
                    }
                    if error > self.energy / 9 {
                        continue 'candidate;
                    }
                }
                // Validate the full baseline against the true anchor, even
                // if a run of progressively better neighbours leads to it.
                if std::ptr::eq(source, dest)
                    && (x.abs_diff(area.x as i32) > 2 || y.abs_diff(area.y as i32) > 2)
                {
                    return None;
                }
                // Neighbouring offsets can describe the same peak. A separate
                // plausible match vetoes even an exact match (JPEG alignment).
                if let Some((bx, by, score)) = best {
                    if x.abs_diff(bx) > 2 || y.abs_diff(by) > 2 {
                        return None;
                    }
                    if error >= score {
                        continue;
                    }
                }
                best = Some((x, y, error));
            }
        }
        let (x, y, error) = best?;
        // Acceptance is stricter than the veto for competing locations.
        (error <= self.energy / 14).then_some((x, y))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kotodama_media::{encode_jpeg, RawFrame};
    use kotodama_proto::{AnnotationKind::*, Point as Pos};

    fn fill(raw: &mut RawFrame, x: u32, y: u32, w: u32, h: u32, rgb: Pixel) {
        for row in y..y + h {
            for col in x..x + w {
                let i = ((row * raw.width + col) * 4) as usize;
                raw.rgba[i..i + 3].copy_from_slice(&rgb);
            }
        }
    }

    fn icon(raw: &mut RawFrame, x: u32, y: u32) {
        fill(raw, x, y, 24, 24, [31, 90, 195]);
        fill(raw, x + 5, y + 5, 5, 14, [250; 3]);
        fill(raw, x + 10, y + 14, 8, 5, [250; 3]);
    }

    fn jpeg(raw: &RawFrame, quality: u8) -> VideoFrame {
        VideoFrame {
            width: raw.width as u16,
            height: raw.height as u16,
            seq: 1,
            ts_us: 0,
            jpeg: encode_jpeg(&raw.to_rgb_scaled(raw.size()), quality),
        }
    }

    fn scene(icons: &[(u32, u32)]) -> VideoFrame {
        let mut raw = RawFrame::solid(320, 192, [240; 3]);
        for &(x, y) in icons {
            icon(&mut raw, x, y);
        }
        jpeg(&raw, 70)
    }

    fn mark(kind: AnnotationKind, points: &[(i32, i32)]) -> Annotation {
        Annotation {
            kind,
            points: points.iter().map(|&(x, y)| Pos::new(x, y)).collect(),
            color: "#123aBc".into(),
            id: "focus".into(),
            text: "Here".into(),
            ttl_ms: 2300,
        }
    }

    #[test]
    fn horizontal_and_diagonal_moves_preserve_shape_order_and_style() {
        let original = scene(&[(51, 70)]);
        for a in [
            mark(Circle, &[(77, 96), (48, 67)]),
            mark(Highlight, &[(51, 70), (74, 93)]),
            mark(Point, &[(63, 82)]),
            mark(Arrow, &[(23, 54), (63, 82)]),
        ] {
            for (dx, dy) in [(217, 0), (1, 2), (0, -37), (148, 70), (-20, -43)] {
                let next = scene(&[((51 + dx) as u32, (70 + dy) as u32)]);
                let mut expected = a.clone();
                for p in &mut expected.points {
                    p.x += dx;
                    p.y += dy;
                }
                assert_eq!(
                    locate(&original, &next, &a),
                    Some(expected),
                    "{a:?} {dx} {dy}"
                );
            }
        }
    }

    #[test]
    fn hollow_icon_tracks_with_offset_loose_and_cropped_circles() {
        let left = (80, 88);
        let right = (301, 93); // Different JPEG block alignment.
        let toolbar = |gears: &[(i32, i32)], changed| {
            let mut raw = RawFrame::solid(384, 224, [251; 3]);
            for (x, y) in [left, right] {
                let gear = gears.contains(&(x, y));
                for dy in -21i32..=21 {
                    for dx in -21i32..=21 {
                        let (u, v) = (dx.abs(), dy.abs());
                        let r2 = u * u + v * v;
                        let ink = if gear {
                            let tooth = u <= 3 || v <= 3 || (u - v).abs() <= 4;
                            r2 >= 8 * 8 && (r2 < 17 * 17 || (r2 < 22 * 22 && tooth))
                        } else {
                            u <= 2 || v <= 2 // A plus replaces the missing gear.
                        };
                        if ink {
                            fill(
                                &mut raw,
                                (x + dx) as u32,
                                (y + dy) as u32,
                                1,
                                1,
                                [27, 42, 60],
                            );
                        }
                    }
                }
            }
            if changed {
                fill(&mut raw, 0, 159, 384, 65, [80, 152, 160]);
            }
            jpeg(&raw, 80)
        };
        let old = toolbar(&[left], false);
        let moved = toolbar(&[right], false);
        let background = toolbar(&[right], true);
        let gone = toolbar(&[], false);
        let pair = toolbar(&[left, right], false);

        for (dx, dy, rx, ry) in [
            (1, 0, 39, 38),
            (0, 1, 40, 39),
            (-3, 4, 52, 50),
            (4, 4, 12, 12),
        ] {
            let circle = |(x, y)| {
                mark(
                    Circle,
                    &[(x + dx - rx, y + dy - ry), (x + dx + rx, y + dy + ry)],
                )
            };
            let a = circle(left);
            let b = circle(right);
            assert_eq!(locate(&old, &moved, &a), Some(b.clone()), "{a:?}");
            assert_eq!(locate(&old, &background, &a), Some(b.clone()));
            assert_eq!(locate(&moved, &background, &b), Some(b.clone()));
            assert!(locate(&old, &gone, &a).is_none());
            assert!(locate(&background, &gone, &b).is_none());
            assert!(locate(&old, &pair, &a).is_none());
            assert!(locate(&pair, &moved, &a).is_none());
        }
    }

    #[test]
    fn unrelated_changes_do_not_move_a_stationary_target() {
        let old = scene(&[(51, 70)]);
        let mut raw = RawFrame::solid(320, 192, [240; 3]);
        icon(&mut raw, 51, 70);
        fill(&mut raw, 81, 0, 239, 192, [16, 116, 98]);
        fill(&mut raw, 0, 0, 81, 60, [5; 3]);
        let a = mark(Circle, &[(48, 67), (77, 96)]);
        assert_eq!(locate(&old, &jpeg(&raw, 85), &a), Some(a));
    }

    #[test]
    fn a_tightly_boxed_solid_tile_needs_its_outline() {
        let tile = |x| {
            let mut raw = RawFrame::solid(320, 192, [245; 3]);
            fill(&mut raw, x, 61, 40, 30, [40, 70, 100]);
            jpeg(&raw, 75)
        };
        let a = mark(Highlight, &[(30, 61), (69, 90)]);
        assert_eq!(
            locate(&tile(30), &tile(203), &a),
            Some(mark(Highlight, &[(203, 61), (242, 90)]))
        );
    }

    #[test]
    fn no_preference_for_stationary_or_block_aligned_copies() {
        let one = scene(&[(32, 64)]);
        let two = scene(&[(32, 64), (191, 103)]);
        let moved = scene(&[(191, 103), (236, 39)]);
        let a = mark(Circle, &[(30, 62), (57, 89)]);
        for (old, new) in [(&one, &two), (&two, &one), (&one, &moved), (&two, &two)] {
            assert!(locate(old, new, &a).is_none());
        }
    }

    #[test]
    fn a_copy_flush_with_the_screen_edge_still_counts() {
        let tile = |positions: &[(u32, u32)]| {
            let mut raw = RawFrame::solid(180, 112, [231; 3]);
            for &(x, y) in positions {
                fill(&mut raw, x, y, 24, 24, [34, 93, 189]);
            }
            jpeg(&raw, 70)
        };
        let old = tile(&[(32, 32)]);
        let mark = mark(Highlight, &[(32, 32), (55, 55)]);
        for (x, y) in [(0, 0), (156, 88), (56, 0), (0, 72)] {
            let moved = locate(&old, &tile(&[(x, y)]), &mark).unwrap();
            assert_eq!(moved.points[0], Pos::new(x as i32, y as i32));
            let two = tile(&[(32, 32), (x, y)]);
            assert!(locate(&old, &two, &mark).is_none());
        }
    }

    #[test]
    fn adjacent_icons_do_not_borrow_distinguishing_detail_from_neighbours() {
        let mut raw = RawFrame::solid(180, 112, [239; 3]);
        fill(&mut raw, 36, 44, 8, 8, [31, 90, 195]);
        let one = jpeg(&raw, 70);
        fill(&mut raw, 45, 44, 8, 8, [31, 90, 195]);
        let pair = jpeg(&raw, 70);
        for a in [
            mark(Point, &[(40, 48)]),
            mark(Circle, &[(33, 41), (46, 54)]),
            mark(Circle, &[(31, 38), (51, 58)]),
        ] {
            assert_eq!(locate(&one, &one, &a), Some(a.clone()));
            assert!(locate(&one, &pair, &a).is_none());
            assert!(locate(&pair, &one, &a).is_none());
            assert!(locate(&pair, &pair, &a).is_none());
        }
    }

    #[test]
    fn matching_centre_with_a_different_border_is_not_the_same_button() {
        let old = scene(&[(51, 70)]);
        let a = mark(Highlight, &[(51, 70), (74, 93)]);
        let mut raw = RawFrame::solid(320, 192, [240; 3]);
        icon(&mut raw, 0, 0);
        assert_eq!(
            locate(&old, &jpeg(&raw, 70), &a),
            Some(mark(Highlight, &[(0, 0), (23, 23)]))
        );
        fill(&mut raw, 1, 1, 22, 3, [30, 196, 80]);
        assert!(locate(&old, &jpeg(&raw, 70), &a).is_none());
    }

    #[test]
    fn small_colour_icon_survives_jpeg_block_realignment() {
        let plus = |x| {
            let mut raw = RawFrame::solid(180, 112, [239; 3]);
            fill(&mut raw, x, 40, 16, 16, [42, 108, 208]);
            fill(&mut raw, x + 4, 47, 8, 2, [236; 3]);
            fill(&mut raw, x + 7, 44, 2, 8, [236; 3]);
            jpeg(&raw, 70)
        };
        let old = plus(32);
        let a = mark(Point, &[(40, 48)]);
        for x in 112..120 {
            assert_eq!(
                locate(&old, &plus(x), &a),
                Some(mark(Point, &[(x as i32 + 8, 48)]))
            );
        }
    }

    #[test]
    fn missing_changed_flat_and_one_dimensional_targets_fail_closed() {
        let a = mark(Point, &[(44, 76)]);
        let one = scene(&[(32, 64)]);
        let empty = scene(&[]);
        let mut raw = RawFrame::solid(320, 192, [240; 3]);
        fill(&mut raw, 32, 64, 24, 24, [31, 90, 195]);
        assert!(locate(&one, &jpeg(&raw, 70), &a).is_none());
        assert!(locate(&one, &empty, &a).is_none());
        assert!(locate(&empty, &empty, &a).is_none());
        let mut raw = RawFrame::solid(320, 192, [240; 3]);
        fill(&mut raw, 0, 74, 320, 4, [15; 3]);
        let line = jpeg(&raw, 70);
        assert!(locate(&line, &line, &a).is_none());
    }

    #[test]
    fn wide_marks_still_require_unique_centres_and_intact_outer_edges() {
        let (width, height) = (640, 192);
        let (left, right, y) = (width / 4, 3 * width / 4, height / 2);
        let half = 120;
        let board = |centres: &[u32], covered: bool| {
            let mut raw = RawFrame::solid(width, height, [240; 3]);
            for &x in centres {
                icon(&mut raw, x - 12, y - 12);
                if !covered {
                    // This stroke lies outside the bounded centre search.
                    fill(&mut raw, x + half - 12, y - 8, 6, 16, [24; 3]);
                }
            }
            jpeg(&raw, 80)
        };
        let source = board(&[left], false);
        let moved = board(&[right], false);
        let obscured = board(&[right], true);
        let duplicate = board(&[left, right], false);
        for kind in [Circle, Highlight] {
            let at = |x| {
                mark(
                    kind,
                    &[
                        ((x - half) as i32, (y - 24) as i32),
                        ((x + half - 1) as i32, (y + 23) as i32),
                    ],
                )
            };
            let a = at(left);
            assert_eq!(locate(&source, &moved, &a), Some(at(right)));
            assert!(locate(&source, &obscured, &a).is_none());
            assert!(locate(&source, &duplicate, &a).is_none());
            assert!(locate(&duplicate, &moved, &a).is_none());
        }

        // An oversized panel, an extremely thin strip, or an oversized
        // span must not gain a lease merely because its centre is unique.
        for (w, h) in [(240, 100), (240, 12), (340, 44)] {
            let bounds = mark(Circle, &[(0, 0), (w - 1, h - 1)]);
            assert!(Area::target(&bounds, width as usize, height as usize).is_none());
        }
    }

    #[test]
    fn unsupported_invalid_large_and_offscreen_marks_fail_closed() {
        let old = scene(&[(125, 80)]);
        let new = scene(&[(16, 45)]);
        for a in [
            mark(Clear, &[]),
            mark(Note, &[(137, 92)]),
            mark(Draw, &[(100, 92), (137, 92)]),
            mark(Point, &[]),
            mark(Point, &[(-1, 92)]),
            mark(Circle, &[(137, 92), (137, 92)]),
            mark(Highlight, &[(1, 0), (300, 180)]),
            mark(Arrow, &[(15, 92), (137, 92)]),
        ] {
            assert!(locate(&old, &new, &a).is_none(), "{a:?}");
        }
    }

    #[test]
    fn invalid_or_misdeclared_jpegs_are_not_evidence() {
        let a = mark(Point, &[(44, 76)]);
        let old = scene(&[(32, 64)]);
        let mut fake = old.clone();
        fake.width = 319;
        assert!(locate(&old, &fake, &a).is_none());
        assert!(locate(&fake, &fake, &a).is_none());
        fake.width = 4097;
        assert!(locate(&fake, &fake, &a).is_none());
        for bytes in [
            vec![],
            vec![0xff, 0xd8, 0xff, 0xe0, 0, 1, 0xff, 0xd9],
            old.jpeg[..old.jpeg.len() - 2].to_vec(),
        ] {
            let fake = VideoFrame {
                jpeg: bytes,
                ..old.clone()
            };
            assert!(locate(&fake, &old, &a).is_none());
            assert!(locate(&old, &fake, &a).is_none());
        }
    }

    #[test]
    fn dirty_bounds_match_an_exhaustive_scan_at_block_and_screen_edges() {
        let old = scene(&[(32, 64)]);
        let reference =
            Reference::prepare(&old, &[mark(Highlight, &[(32, 64), (55, 87)])]).unwrap();
        let patch = reference.anchors[0]
            .as_ref()
            .unwrap()
            .patch
            .as_ref()
            .unwrap();
        let original = reference.source.as_chunks::<3>().0;
        for (x, y) in [
            (0, 0),
            (0, 168),
            (296, 168),
            (296, 0),
            (63, 15),
            (64, 16),
            (127, 112),
            (240, 159),
        ] {
            for pair in [false, true] {
                let mut positions = vec![(x, y)];
                if pair {
                    positions.push((32, 64));
                }
                let bytes = decode(&scene(&positions)).unwrap();
                let current = bytes.as_chunks::<3>().0;
                let changes = Changes::between(original, current, 320, 192);
                assert_eq!(
                    patch.unique(original, current, 320, 192, Some(&changes)),
                    patch.unique(original, current, 320, 192, None),
                    "{x},{y} pair={pair}"
                );
            }
        }
    }

    #[test]
    fn duplicate_or_occluded_evidence_never_falls_back_to_an_ocr_guess() {
        let a = mark(Highlight, &[(32, 64), (55, 87)]);
        let original = scene(&[(32, 64)]);
        let two = scene(&[(32, 64), (192, 112)]);
        for (from, to) in [
            (&original, &two),
            (&two, &original),
            (&original, &scene(&[])),
        ] {
            let observed = Reference::prepare(from, std::slice::from_ref(&a))
                .unwrap()
                .observe(to, ORIGINAL, || {
                    panic!("do not override a visual veto with OCR")
                })
                .unwrap();
            assert_eq!(observed.marks, [None]);
        }
    }

    #[test]
    fn converging_targets_are_rejected_and_inactive_slots_are_not_searched() {
        let old = scene(&[(32, 64)]);
        let new = scene(&[(160, 80)]);
        let a = mark(Highlight, &[(32, 64), (55, 87)]);
        let b = mark(Point, &[(44, 76)]);
        let tracks = Reference::prepare(&old, &[a.clone(), b]).unwrap();
        assert_eq!(
            tracks.observe(&new, ORIGINAL, || None).unwrap().marks,
            [None, None]
        );
        assert_eq!(
            tracks
                .observe(&new, [None, Some((0, 0)), None, None], || None)
                .unwrap()
                .marks,
            [None, Some(mark(Point, &[(172, 92)]))]
        );
        assert!(Reference::prepare(&old, &[]).is_none());
        assert!(Reference::prepare(&old, &vec![a; MAX_TARGETS + 1]).is_none());
    }

    #[test]
    fn substantial_local_changes_and_dimming_revoke_voice_even_on_a_large_screen() {
        let (w, h) = (1280, 800);
        let base = vec![[240; 3]; w * h];
        let mut dest = base.clone();
        for y in 19..27 {
            dest[y * w + 95..y * w + 103].fill([12; 3]);
        }
        assert!(!Changes::between(&base, &dest, w, h).important);
        for y in 110..146 {
            dest[y * w + 110..y * w + 146].fill([18, 115, 212]);
        }
        assert!(Changes::between(&base, &dest, w, h).important);
        dest.fill([213; 3]);
        assert!(Changes::between(&base, &dest, w, h).important);
        dest.fill([236; 3]);
        assert!(!Changes::between(&base, &dest, w, h).important);
    }

    #[test]
    fn text_fallback_requires_pixels_of_both_the_label_and_the_mark() {
        // A flat point may use a nearby, independently resolved text box.
        let base = mark(Point, &[(44, 48)]);
        let label = mark(Highlight, &[(56, 40), (87, 55)]);
        let next = mark(Highlight, &[(152, 40), (183, 55)]);
        let board = |shift: u32, cover_label: bool, cover_mark: bool| {
            let mut raw = RawFrame::solid(320, 192, [240; 3]);
            if !cover_label {
                fill(&mut raw, shift + 64, 42, 13, 12, [20; 3]);
            }
            if cover_mark {
                fill(&mut raw, shift + 40, 44, 8, 8, [60; 3]);
            }
            jpeg(&raw, 90)
        };
        let tracks = Reference::prepare(&board(0, false, false), &[base]).unwrap();
        for (label_hidden, point_hidden) in [(false, false), (true, false), (false, true)] {
            let result = tracks
                .observe(&board(96, label_hidden, point_hidden), ORIGINAL, || {
                    Some((label.clone(), next.clone()))
                })
                .unwrap();
            let expected = (!label_hidden && !point_hidden).then(|| mark(Point, &[(140, 48)]));
            assert_eq!(result.marks, [expected]);
        }
    }

    #[test]
    #[ignore = "synthetic timing of a prepared four-target observation"]
    fn batch_timing() {
        use std::time::Instant;
        let colors = [[24; 3], [30, 134, 220], [200, 32, 67], [32, 164, 27]];
        for (w, h) in [(1280, 800), (1920, 1080), (2560, 1600)] {
            let board = |moved: bool, redraw: bool| {
                let mut raw = RawFrame::solid(w, h, [240; 3]);
                if redraw {
                    for row in (0..h - 5).step_by(17) {
                        fill(&mut raw, 512, row, w - 1024, 4, [96; 3]);
                    }
                }
                let mut marks = vec![];
                for (i, color) in colors.iter().enumerate() {
                    let (x, y) = (32 + i as u32 * 112, 32 + i as u32 * 72);
                    let (x, y) = if moved {
                        (w - x - 24, h - y - 24)
                    } else {
                        (x, y)
                    };
                    fill(&mut raw, x, y, 24, 24, *color);
                    marks.push(mark(
                        Highlight,
                        &[(x as i32, y as i32), (x as i32 + 23, y as i32 + 23)],
                    ));
                }
                (jpeg(&raw, 80), marks)
            };
            let (source, marks) = board(false, false);
            let now = Instant::now();
            let tracks = Reference::prepare(&source, &marks).unwrap();
            let prepared = now.elapsed();
            for redraw in [false, true] {
                let (latest, expected) = board(true, redraw);
                let mut times = vec![];
                for _ in 0..11 {
                    let start = Instant::now();
                    let result = tracks.observe(&latest, ORIGINAL, || None).unwrap();
                    times.push(start.elapsed());
                    assert_eq!(
                        result
                            .marks
                            .into_iter()
                            .collect::<Option<Vec<_>>>()
                            .unwrap(),
                        expected
                    );
                    assert!(!redraw || result.changed);
                }
                times.sort();
                eprintln!("{w}x{h} four targets, redraw {redraw}, prepare {prepared:?}, median {:?}, max {:?}",times[5],times[10]);
            }
        }
    }

    #[test]
    #[ignore = "synthetic release timing, including both JPEG decodes"]
    fn release_timing() {
        use std::time::Instant;
        for (w, h) in [(1280, 800), (1920, 1080), (2560, 1600)] {
            let frame = |x, y| {
                let mut raw = RawFrame::solid(w, h, [243; 3]);
                for row in (40..h - 20).step_by(33) {
                    for col in (17..w - 160).step_by(196) {
                        fill(&mut raw, col, row, 121, 3, [77; 3]);
                        fill(&mut raw, col, row + 7, 144, 5, [165; 3]);
                    }
                }
                icon(&mut raw, x, y);
                jpeg(&raw, 70)
            };
            let old = frame(73, 45);
            let new = frame(w - 107, h - 59);
            let a = mark(Highlight, &[(73, 45), (96, 68)]);
            let mut times = Vec::new();
            for _ in 0..11 {
                let now = Instant::now();
                let found = locate(&old, &new, &a).unwrap();
                times.push(now.elapsed());
                assert_eq!(found.points[0], Pos::new(w as i32 - 107, h as i32 - 59));
            }
            times.sort();
            eprintln!("{w}x{h}: median {:?}, max {:?}", times[5], times[10]);
        }
    }
}
