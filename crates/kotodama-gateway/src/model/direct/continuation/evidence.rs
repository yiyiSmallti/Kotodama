//! Compact, local evidence for page changes. A JPEG byte change alone could
//! be metadata, a new cursor or the Mac's menu-bar clock.

use kotodama_proto::{Point, VideoFrame};
use std::{
    hash::{DefaultHasher, Hash, Hasher},
    sync::Arc,
};
use tokio::sync::{oneshot, Semaphore};

// The session may be interrupted while the blocking pool is busy. Bound
// queued frame references as well as active decoders across sessions.
static DECODERS: Semaphore = Semaphore::const_new(2);

pub(super) struct Observation(oneshot::Receiver<Option<Page>>);

impl Observation {
    pub(super) fn start(image: &Arc<VideoFrame>) -> Self {
        let (tx, rx) = oneshot::channel();
        // In a running session decode alongside model inference, never
        // block the event loop or hold up Stop waiting for local evidence.
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            if let Ok(permit) = DECODERS.try_acquire() {
                let image = Arc::clone(image);
                handle.spawn_blocking(move || {
                    let _permit = permit;
                    if !tx.is_closed() {
                        let _ = tx.send(Page::read(&image));
                    }
                });
            }
        } else {
            let _ = tx.send(Page::read(image));
        }
        Self(rx)
    }

    pub(super) fn finish(mut self) -> Option<Page> {
        self.0.try_recv().ok().flatten()
    }
}

const COLS: usize = 8;
const ROWS: usize = 6;

// Only the most recent frame needs a fine-grained signature. Keep no
// image or text here. The coarser signature is for page-cycle detection.
const DETAIL_COLS: usize = 64;
const DETAIL_ROWS: usize = 48;

pub(super) struct Page {
    pub(super) content: u64,
    pub(super) layout: Layout,
    detail: Box<[u64]>,
    width: usize,
    height: usize,
}

#[derive(Clone)]
pub(super) struct Layout([u64; COLS * ROWS]);

#[derive(Clone, Copy, Debug)]
pub(super) struct Area {
    left: usize,
    right: usize,
    top: usize,
    bottom: usize,
    longest_run: usize,
}

impl Area {
    // Quantization can move an edge by one cell. An unrelated line
    // crossing this one must not suffice to corroborate a text edit.
    pub(super) fn within(self, focus: Self) -> bool {
        self.top + 1 >= focus.top
            && self.bottom <= focus.bottom + 1
            && self.left + 1 >= focus.left
            && self.right <= focus.right + 1
            && self.top <= focus.bottom
            && self.bottom >= focus.top
            && self.left <= focus.right
            && self.right >= focus.left
    }

    pub(super) fn wide(self) -> bool {
        // Distant cursor positions can have a large bounding box, but
        // cannot produce one uninterrupted horizontal line across it.
        self.longest_run >= 5 && self.right - self.left > self.bottom - self.top
    }
}

#[derive(Default)]
pub(super) struct Change {
    pub(super) new_page: bool,
    pub(super) substantial: bool,
    pub(super) field: Option<Area>,
    pub(super) on_target: bool,
}

fn signature(pixels: &[u8], w: usize, h: usize, cell: usize, cols: usize, rows: usize) -> u64 {
    let top = h / 20;
    let height = h - top * 2;
    let mut bits = 0;
    for i in 0..64 {
        let x = ((cell % cols) * 16 + (i % 8) * 2 + 1) * w / (cols * 16);
        let y = top + ((cell / cols) * 16 + (i / 8) * 2 + 1) * height / (rows * 16);
        let offset = (y * w + x) * 3;
        let px = &pixels[offset..offset + 3];
        let luma = (u16::from(px[0]) + 2 * u16::from(px[1]) + u16::from(px[2])) / 4;
        let threshold = 24 + (i * 83 % 208) as u16;
        bits |= u64::from(luma >= threshold) << i;
    }
    bits
}

impl Page {
    fn read(image: &VideoFrame) -> Option<Self> {
        let (w, h) = (usize::from(image.width), usize::from(image.height));
        if !(64..=4096).contains(&w)
            || !(48..=4096).contains(&h)
            || w * h > 4_194_304
            || !baseline(image)
        {
            return None;
        }
        let rgb = kotodama_media::decode_jpeg(&image.jpeg).ok()?;
        if rgb.dimensions() != (w as u32, h as u32) {
            return None;
        }
        let pixels = rgb.as_raw();
        // Exclude the top and bottom bars. Keep hashes, never pixels.
        let top = h / 20;
        let height = h - top * 2;
        let mut digest = DefaultHasher::new();
        pixels[top * w * 3..(top + height) * w * 3].hash(&mut digest);
        // Stratified luminance thresholds keep minor JPEG noise from
        // flipping many bits at once. Sample count is resolution independent.
        let layout = Layout(std::array::from_fn(|cell| {
            signature(pixels, w, h, cell, COLS, ROWS)
        }));
        let detail = (0..DETAIL_COLS * DETAIL_ROWS)
            .map(|cell| signature(pixels, w, h, cell, DETAIL_COLS, DETAIL_ROWS))
            .collect();
        Some(Self {
            content: digest.finish(),
            layout,
            detail,
            width: w,
            height: h,
        })
    }

    // A single cursor, caret or distant animation is not evidence of
    // editing. Require adjacent changed cells along a line, restrict the
    // extent, and tie the change to the preceding action's actual location.
    pub(super) fn change(&self, old: &Self, target: Option<Point>) -> Change {
        let mut area = Area {
            left: DETAIL_COLS,
            right: 0,
            top: DETAIL_ROWS,
            bottom: 0,
            longest_run: 0,
        };
        let mut total = 0;
        let mut consecutive = 0;
        let mut nearby = 0;
        let top = self.height / 20;
        let target = target.map(|p| {
            (
                p.x as usize * DETAIL_COLS / self.width,
                (p.y as usize).saturating_sub(top) * DETAIL_ROWS / (self.height - top * 2),
            )
        });
        for (i, (&new, &prev)) in self.detail.iter().zip(&old.detail).enumerate() {
            let (x, y) = (i % DETAIL_COLS, i / DETAIL_COLS);
            let bits = (new ^ prev).count_ones();
            if x == 0 || bits < 3 {
                consecutive = 0;
            }
            if bits < 3 {
                continue;
            }
            total += bits;
            consecutive += 1;
            area.longest_run = area.longest_run.max(consecutive);
            area.left = area.left.min(x);
            area.right = area.right.max(x);
            area.top = area.top.min(y);
            area.bottom = area.bottom.max(y);
            if target.is_some_and(|(tx, ty)| x.abs_diff(tx) <= 1 && y.abs_diff(ty) <= 1) {
                nearby += bits;
            }
        }
        let line = area.longest_run >= 3;
        let field = (line
            && total >= 24
            && area.bottom - area.top < DETAIL_ROWS / 4
            && area.right - area.left < DETAIL_COLS * 3 / 4)
            .then_some(area);
        let on_target = nearby >= 8 && (field.is_some() || nearby * 8 >= total);
        Change {
            // At desktop resolution a real tick can fit in one cell.
            // Only an expected target can corroborate such a local change.
            substantial: total >= 24
                && (line || on_target || self.layout.different_from(&old.layout)),
            on_target,
            field,
            ..Change::default()
        }
    }
}

impl Layout {
    pub(super) fn id(&self) -> u64 {
        super::fingerprint(self.0)
    }

    pub(super) fn different_from(&self, old: &Self) -> bool {
        // Require several changed samples in separated parts of the screen.
        // A small popup at a tile corner might touch four adjacent tiles.
        let mut first = None;
        let mut changed = 0;
        let mut spread = false;
        for (i, (&a, &b)) in self.0.iter().zip(&old.0).enumerate() {
            let bits = (a ^ b).count_ones();
            if bits >= 3 {
                changed += bits;
                let (x, y) = (i % COLS, i / COLS);
                let (left, top) = *first.get_or_insert((x, y));
                spread |= x.abs_diff(left) >= 2 || y.abs_diff(top) >= 2;
                if spread && changed >= 24 {
                    return true;
                }
            }
        }
        false
    }
}

// The media decoder allocates from the embedded dimensions. Check them
// before decoding, walking segments rather than searching inside metadata.
fn baseline(image: &VideoFrame) -> bool {
    let bytes = &image.jpeg;
    if bytes.len() > 4 * 1024 * 1024 || !bytes.ends_with(&[0xff, 0xd9]) {
        return false;
    }
    let Some(mut rest) = bytes.strip_prefix(&[0xff, 0xd8]) else {
        return false;
    };
    let mut found = false;
    for _ in 0..64 {
        let &[0xff, marker, a, b, ..] = rest else {
            return false;
        };
        let end = 2 + usize::from(u16::from_be_bytes([a, b]));
        let Some(body) = rest.get(4..end) else {
            return false;
        };
        match marker {
            0xc0 if !found => {
                let &[8, y, yy, x, xx, ..] = body else {
                    return false;
                };
                if u16::from_be_bytes([x, xx]) != image.width
                    || u16::from_be_bytes([y, yy]) != image.height
                {
                    return false;
                }
                found = true;
            }
            0xda if found => {
                // The client emits a single baseline scan. Disallow a
                // second image, frame header or scan hidden in its payload.
                let Some(mut scan) = rest.get(end..rest.len().saturating_sub(2)) else {
                    return false;
                };
                if scan.is_empty() {
                    return false;
                }
                while let Some(i) = scan.iter().position(|&byte| byte == 0xff) {
                    if !matches!(scan.get(i + 1), Some(0 | 0xd0..=0xd7)) {
                        return false;
                    }
                    scan = &scan[i + 2..];
                }
                return true;
            }
            0xc4 | 0xdb | 0xdd | 0xe0..=0xef | 0xfe => {}
            _ => return false,
        }
        rest = &rest[end..];
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use kotodama_media::{encode_jpeg, RawFrame};
    use std::time::Duration;

    #[tokio::test]
    async fn real_worker_only_returns_an_observation_for_a_bounded_complete_screen() {
        let raw = RawFrame::solid(128, 96, [50, 190, 220]);
        let mut frame = VideoFrame {
            width: 128,
            height: 96,
            ts_us: 0,
            seq: 3,
            jpeg: encode_jpeg(&raw.to_rgb_scaled(raw.size()), 70),
        };
        let sample = Observation::start(&Arc::new(frame.clone()));
        let data = tokio::time::timeout(Duration::from_secs(3), sample.0)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(data.content, Page::read(&frame).unwrap().content);
        frame.width = 129;
        assert!(Page::read(&frame).is_none());
        frame.width = 128;
        let end = frame.jpeg.len() - 2;
        frame
            .jpeg
            .splice(end..end, [0xff, 0xc0, 0, 8, 8, 0xff, 0xff, 0xff, 0xff, 1]);
        assert!(Page::read(&frame).is_none());
        frame.jpeg.truncate(end);
        assert!(Page::read(&frame).is_none());
        let (_busy, pending) = oneshot::channel();
        assert!(Observation(pending).finish().is_none());
    }
}
