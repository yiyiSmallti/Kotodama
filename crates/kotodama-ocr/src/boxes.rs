//! Conservative pixel checks for a single column of empty checkboxes.
//! A row number is meaningful for one observation only. No OCR or network calls.

use super::{same_patch, screen_decoder};
use image::{DynamicImage, RgbImage};

const MIN: u32 = 12;
const MAX: u32 = 44;
const MAX_ROWS: usize = 12;

#[derive(Clone, Copy, Debug)]
struct Square {
    x: u32,
    y: u32,
    side: u32,
}

fn light(img: &RgbImage, x: u32, y: u32) -> u8 {
    let [r, g, b] = img.get_pixel(x, y).0;
    ((u16::from(r) + 2 * u16::from(g) + u16::from(b)) / 4) as u8
}

fn decode(jpeg: &[u8], w: u32, h: u32) -> Option<RgbImage> {
    if !(160..=4096).contains(&w)
        || !(120..=4096).contains(&h)
        || w * h > 4_194_304
        || !jpeg.ends_with(&[0xff, 0xd9])
    {
        return None;
    }
    let d = screen_decoder(jpeg, w, h)?;
    Some(DynamicImage::from_decoder(d).ok()?.into_rgb8())
}

// Start just inside a dark left edge. Require a bright, completely empty
// interior, four thin straight borders and label ink to the right.
fn square(img: &RgbImage, left: u32, row: u32) -> Option<Square> {
    let (w, h) = img.dimensions();
    let span = (1..=MAX.min(w - left - 1)).find(|i| light(img, left + i, row) < 185)?;
    if span < MIN {
        return None;
    }
    let x = left + span / 2;
    let up = (1..=span.min(row)).find(|i| light(img, x, row - i) < 185)?;
    let down = (1..=span.min(h - row - 1)).find(|i| light(img, x, row + i) < 185)?;
    if (up + down - 1).abs_diff(span) > 2 {
        return None;
    }
    let top = row - up + 1;
    let y = top + (up + down - 1) / 2;
    let d = span / 2;
    let bottom = row + down;
    let right = left + span;
    let mid = span / 4;
    let dark = |x, y| light(img, x, y) < 185;
    for i in 0..=2 * mid {
        let (u, v) = (x - mid + i, y - mid + i);
        if !dark(left - 1, v)
            || !dark(right, v)
            || !dark(u, top - 1)
            || !dark(u, bottom)
            || (left >= 4 && dark(left - 4, v))
            || (right + 3 < w && dark(right + 3, v))
            || (top >= 4 && dark(u, top - 4))
            || (bottom + 3 < h && dark(u, bottom + 3))
        {
            return None;
        }
    }
    for v in top + 2..bottom - 2 {
        for u in left + 2..right - 2 {
            if light(img, u, v) < 207 {
                return None;
            }
        }
    }
    let ink = (y.saturating_sub(d)..=(y + d).min(h - 1))
        .filter(|&v| (x + span..=(x + 3 * span).min(w - 1)).any(|u| dark(u, v)))
        .count();
    (ink >= (span / 4) as usize).then_some(Square { x, y, side: span })
}

fn candidates(img: &RgbImage) -> Option<Vec<Square>> {
    let mut found = Vec::<Square>::new();
    let mut attempts = 0;
    // Sampling scanlines avoids a full connected-components image. A busy
    // texture should take the ordinary path, not consume an unbounded search.
    for y in (4..img.height() - 3).step_by(5) {
        for x in 1..img.width() - MIN {
            if light(img, x - 1, y) >= 185 || light(img, x, y) < 207 {
                continue;
            }
            attempts += 1;
            if attempts > 32_768 {
                return None;
            }
            if let Some(hit) = square(img, x, y) {
                // A plausible box without room for verification still makes
                // the list ambiguous. Never silently drop a second column.
                if hit.y < hit.side
                    || hit.y + hit.side >= img.height()
                    || hit.x < hit.side
                    || hit.x + 3 * hit.side >= img.width()
                {
                    return None;
                }
                if found
                    .last()
                    .is_some_and(|s| s.x.abs_diff(hit.x) <= 2 && s.y.abs_diff(hit.y) <= 2)
                {
                    continue;
                }
                if found.len() == MAX_ROWS {
                    return None;
                }
                found.push(hit);
            }
        }
    }
    // Reject multiple columns and overlapping controls. One box gains
    // nothing from grouping and is left to the regular vision loop.
    let first = found.first()?;
    if found.len() < 2
        || found
            .iter()
            .any(|b| first.x.abs_diff(b.x) > 2 || first.side.abs_diff(b.side) > 2)
        || found
            .windows(2)
            .any(|p| p[0].y + 2 * p[0].side.max(p[1].side) > p[1].y)
    {
        return None;
    }
    Some(found)
}

impl Square {
    // Look for a newly filled square containing a light descending stroke
    // and a longer rising one. A dark highlight, hover or empty box fails.
    fn tick(&self, img: &RgbImage) -> bool {
        let s = self.side;
        let pixel = |a: u32, b: u32| light(img, self.x - s / 2 + a, self.y - s / 2 + b);
        let dark = (0..s)
            .filter(|&x| (0..s).filter(|&y| pixel(x, y) < 175).count() >= s as usize / 2)
            .count();
        if dark * 4 < (s * 3) as usize {
            return false;
        }
        // The search windows below can overlap. A slash can hit all four
        // without ever turning down and then back up in separate columns.
        let [Some(a), Some(b), Some(c), Some(d)] =
            [24, 43, 59, 73].map(|p: u32| (0..s).rev().find(|&y| pixel(p * s / 100, y) > 211))
        else {
            return false;
        };
        if b <= a || b <= c || c <= d {
            return false;
        }
        let near = |x: u32, y: u32| {
            let m = (s / 10).max(1);
            let x = x * s / 100;
            let y = y * s / 100;
            (x - m..=x + m).any(|a| (y - m..=y + m).any(|b| pixel(a, b) > 211))
        };
        near(26, 55)
            && near(43, 74)
            && near(59, 51)
            && near(73, 28)
            && !near(27, 26)
            && !near(78, 78)
    }

    // A selection may tint the row, darken its thin outline and update a
    // small status at the far end. Protect the text and fields in between.
    fn same_row(&self, old: &RgbImage, new: &RgbImage) -> bool {
        let (w, h) = old.dimensions();
        let s = self.side;
        let radius = s * 4 / 3;
        let tail = (w * 3 / 4).max(self.x + 3 * s + 1);
        let mut borders = [0; 2];
        let mut status = 0;
        // Chroma ringing at the edge of a bright label can exceed the
        // row tint threshold at isolated pixels. Never excuse dark ink,
        // a changed neighbourhood or a run of new pixels.
        let mut speckles = s / 4;
        for y in self.y.saturating_sub(radius)..=(self.y + radius).min(h - 1) {
            let dy = self.y.abs_diff(y);
            let mut sides = 0;
            let mut badge_left = None;
            for x in 0..w {
                let a = old.get_pixel(x, y);
                let b = new.get_pixel(x, y);
                if self.x.abs_diff(x).max(dy) <= s / 2 + 3
                    || (0..3).all(|i| a[i].abs_diff(b[i]) <= 80)
                {
                    continue;
                }
                if speckles > 0
                    && dy < s
                    && x > self.x
                    && x + 1 < tail
                    && y > 0
                    && y + 1 < h
                    && (0..3).all(|i| a[i].min(b[i]) >= 150 && a[i].abs_diff(b[i]) < 96)
                    && [(x - 1, y), (x + 1, y), (x, y - 1), (x, y + 1)]
                        .into_iter()
                        .all(|(u, v)| light(old, u, v).abs_diff(light(new, u, v)) < 56)
                {
                    speckles -= 1;
                    continue;
                }
                if x >= tail && dy <= s / 2 && x - *badge_left.get_or_insert(x) < 3 * s {
                    status += 1;
                    if status > s * s {
                        return false;
                    }
                } else if (x < self.x || x >= tail) && sides < 8 {
                    sides += 1;
                } else {
                    // Only a few scanlines at the top and bottom may span
                    // the entire row. Rounded corners count as side pixels.
                    let lines = &mut borders[usize::from(y > self.y)];
                    *lines += 1;
                    if dy < s || *lines > 3 {
                        return false;
                    }
                    break;
                }
            }
        }
        true
    }
}

/// Short-lived observation. Indices are zero-based and never change as a
/// checkbox becomes checked. The caller owns the decision to abandon a list.
pub struct CheckboxList {
    image: RgbImage,
    boxes: Vec<Square>,
}

impl CheckboxList {
    pub fn detect(jpeg: &[u8], width: u32, height: u32) -> Option<Self> {
        let image = decode(jpeg, width, height)?;
        let boxes = candidates(&image)?;
        Some(Self { image, boxes })
    }

    pub fn centers(&self) -> impl ExactSizeIterator<Item = [u32; 2]> + '_ {
        self.boxes.iter().map(|s| [s.x, s.y])
    }

    /// A page count and button must be outside the list. Avoid invoking
    /// native OCR on an empty margin. This can only veto a paging offer.
    pub fn has_margin_detail(&self) -> bool {
        let (width, height) = self.image.dimensions();
        let (Some(first), Some(last)) = (self.boxes.first(), self.boxes.last()) else {
            return false;
        };
        let above = first.y.saturating_sub(first.side);
        let below = last.y + last.side;
        (0..above).chain(below..height).step_by(2).any(|y| {
            // Enough local contrast reversals on one scan line for a label.
            (2..width)
                .step_by(2)
                .filter(|&x| light(&self.image, x, y).abs_diff(light(&self.image, x - 2, y)) >= 40)
                .nth(5)
                .is_some()
        })
    }

    /// Consume the old observation. Only the intended row may change.
    /// Small counter updates above and below the list are allowed.
    pub fn after_check(mut self, index: usize, jpeg: &[u8]) -> Option<Self> {
        let (w, h) = self.image.dimensions();
        let target = *self.boxes.get(index)?;
        let s = target.side;
        let new = decode(jpeg, w, h)?;
        if !target.tick(&new) || target.tick(&self.image) || !target.same_row(&self.image, &new) {
            return None;
        }
        for (i, b) in self.boxes.iter().enumerate() {
            if i != index && !same_patch(&self.image, &new, [0, b.y - b.side, w, 2 * b.side]) {
                return None;
            }
        }
        // In addition to the unticked controls protect the whole scene:
        // every intervening row, including ones that were already checked,
        // and changes outside the list larger than a counter.
        let top = self.boxes.first()?.y.saturating_sub(3 * s / 2);
        let bottom = self.boxes.last()?.y + 3 * s / 2;
        let mut regions = [(w, h, 0, 0); 2];
        let mut noise_budget = 3 * s;
        for y in 0..h {
            // The other rows already passed same_patch's JPEG noise filter.
            if y.abs_diff(target.y) <= s * 4 / 3
                || self.boxes.iter().any(|b| y.abs_diff(b.y) <= b.side)
            {
                continue;
            }
            let start = (y * w * 3) as usize;
            let end = start + (w * 3) as usize;
            let old = &self.image.as_raw()[start..end];
            let next = &new.as_raw()[start..end];
            if old == next {
                continue;
            }
            for (i, (&a, &b)) in old.iter().zip(next).enumerate() {
                if a.abs_diff(b) < 52 {
                    continue;
                }
                if (top..=bottom).contains(&y) {
                    return None;
                }
                // Isolated JPEG ringing by a heading must not expand a counter.
                let x = (i / 3) as u32;
                if noise_budget > 0
                    && a.abs_diff(b) < 96
                    && same_patch(&self.image, &new, [x, y, 1, 1])
                {
                    noise_budget -= 1;
                    continue;
                }
                let area = &mut regions[usize::from(y > bottom)];
                area.0 = area.0.min(x);
                area.1 = area.1.min(y);
                area.2 = area.2.max(x);
                area.3 = area.3.max(y);
                if area.2 - area.0 > 3 * s || area.3 - area.1 > s {
                    return None;
                }
            }
        }
        self.image = new;
        Some(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{codecs::jpeg::JpegEncoder, Rgb};

    const W: u32 = 400;
    const H: u32 = 300;
    const DARK: Rgb<u8> = Rgb([23, 63, 84]);
    const WHITE: Rgb<u8> = Rgb([253, 253, 253]);

    fn rect(image: &mut RgbImage, x: u32, y: u32, w: u32, h: u32, c: Rgb<u8>) {
        for u in x..x + w {
            for v in y..y + h {
                image.put_pixel(u, v, c);
            }
        }
    }

    fn row(image: &mut RgbImage, x: u32, y: u32, s: u32, checked: bool) {
        let left = x - s / 2;
        let top = y - s / 2;
        rect(image, left - 2, top - 2, s + 4, s + 4, DARK);
        if checked {
            for step in 0..=48 {
                let v = if step <= 17 {
                    54 + step
                } else {
                    71 - (step - 17) * 4 / 3
                };
                rect(
                    image,
                    left + (26 + step) * s / 100 - 1,
                    top + v * s / 100 - 1,
                    3,
                    3,
                    WHITE,
                );
            }
        } else {
            rect(image, left, top, s, s, WHITE);
        }
        rect(image, x + s + 3, y - s / 4, 3, s / 2, DARK);
        rect(image, x + s + 3, y + s / 4 - 3, s / 2, 3, DARK);
    }

    fn list(s: u32, ticks: u8) -> RgbImage {
        let mut image = RgbImage::from_pixel(W, H, WHITE);
        for (i, y) in [60, 148, 236].into_iter().enumerate() {
            row(&mut image, 60, y, s, ticks & (1 << i) != 0);
        }
        image
    }

    fn jpeg(image: &RgbImage, quality: u8) -> Vec<u8> {
        let mut bytes = vec![];
        JpegEncoder::new_with_quality(&mut bytes, quality)
            .encode_image(image)
            .unwrap();
        bytes
    }

    #[test]
    fn avoids_ocr_on_a_blank_list_margin() {
        let mut page = list(24, 0);
        let content = |page: &RgbImage| {
            CheckboxList::detect(&jpeg(page, 85), W, H)
                .unwrap()
                .has_margin_detail()
        };
        assert!(!content(&page));
        for x in [80, 90, 100, 110] {
            rect(&mut page, x, 12, 6, 16, DARK);
        }
        assert!(content(&page));
    }

    #[test]
    fn tick_survives_scaling_and_jpeg() {
        for side in MIN..=MAX {
            let target = Square { x: 60, y: 60, side };
            let mut image = RgbImage::from_pixel(160, 120, WHITE);
            row(&mut image, 60, 60, side, true);
            for q in [70, 85, 95] {
                let decoded = decode(&jpeg(&image, q), 160, 120).unwrap();
                assert!(target.tick(&decoded), "{side}px at {q}");
            }
        }
    }

    #[test]
    fn edge_boxes_cannot_hide_a_second_column() {
        for (x, y) in [
            (220, 28),
            (220, H - 28),
            (220, 10),
            (220, H - 10),
            (10, 148),
            (W - 32, 148),
        ] {
            let mut image = list(16, 0);
            row(&mut image, x, y, 16, false);
            assert!(
                CheckboxList::detect(&jpeg(&image, 85), W, H).is_none(),
                "{x},{y}"
            );
        }
    }

    #[test]
    fn a_slash_is_not_a_tick() {
        let mut image = list(24, 0);
        let initial = jpeg(&image, 85);
        rect(&mut image, 48, 48, 24, 24, DARK);
        for x in 0..24 {
            image.put_pixel(48 + x, 48 + 23 - x, WHITE);
        }
        let first = CheckboxList::detect(&initial, W, H).unwrap();
        assert!(!first.boxes[0].tick(&image));
        assert!(first.after_check(0, &jpeg(&image, 85)).is_none());
    }

    #[test]
    fn accepts_row_highlight_border_status_and_counters() {
        let green = Rgb([11, 94, 85]);
        let mut before = list(24, 0);
        rect(&mut before, 28, 30, 344, 60, Rgb([210, 218, 224]));
        rect(&mut before, 30, 32, 340, 56, WHITE);
        row(&mut before, 60, 60, 24, false);
        let mut after = before.clone();
        rect(&mut after, 28, 30, 344, 60, green);
        rect(&mut after, 30, 32, 340, 56, Rgb([215, 239, 233]));
        row(&mut after, 60, 60, 24, true);
        for x in [310, 326, 342] {
            rect(&mut after, x, 53, 3, 14, green);
            rect(&mut after, x, 63, 12, 3, green);
        }
        rect(&mut after, 309, 9, 12, 8, green);
        rect(&mut after, 142, 275, 9, 11, green);
        for a in [70, 85, 95] {
            let initial = jpeg(&before, a);
            for b in [70, 85, 95] {
                let first = CheckboxList::detect(&initial, W, H).unwrap();
                assert!(
                    first.after_check(0, &jpeg(&after, b)).is_some(),
                    "{a} -> {b}"
                );
            }
        }
    }

    #[test]
    fn a_bright_compression_speckle_is_not_a_new_label() {
        let row = Square {
            x: 60,
            y: 60,
            side: 24,
        };
        let old = list(24, 0);
        let mut updated = list(24, 1);
        let tinted = Rgb([171, 193, 192]);
        updated.put_pixel(148, 65, tinted);
        assert!(row.same_row(&old, &updated));
        updated.put_pixel(149, 65, tinted);
        assert!(!row.same_row(&old, &updated));
        updated.put_pixel(149, 65, WHITE);
        updated.put_pixel(148, 65, DARK);
        assert!(!row.same_row(&old, &updated));
    }

    #[test]
    fn original_ids_remain_stable_across_checked_rows() {
        for (s, quality) in [(16, 70), (24, 85), (36, 95)] {
            let screen = |ticks| jpeg(&list(s, ticks), quality);
            let first = CheckboxList::detect(&screen(0), W, H).unwrap();
            let centers = first.centers().collect::<Vec<_>>();
            assert_eq!(centers, [[60, 60], [60, 148], [60, 236]]);
            let next = first.after_check(0, &screen(1)).unwrap();
            assert_eq!(next.centers().collect::<Vec<_>>(), centers);
            let newly_detected = CheckboxList::detect(&screen(1), W, H).unwrap();
            assert_eq!(newly_detected.centers().collect::<Vec<_>>(), centers[1..]);
            let last = next.after_check(2, &screen(5)).unwrap();
            assert!(last.after_check(2, &screen(5)).is_none());
            assert!(CheckboxList::detect(&screen(5), W, H).is_none());
        }
    }

    #[test]
    fn rejects_bad_metadata_ambiguous_columns_and_unlabelled_shapes() {
        let raw = list(24, 0);
        let bytes = jpeg(&raw, 88);
        for (w, h) in [
            (W - 1, H),
            (W, H + 1),
            (0, 0),
            (u32::MAX, u32::MAX),
            (4096, 4096),
        ] {
            assert!(CheckboxList::detect(&bytes, w, h).is_none());
        }
        for corrupt in [&bytes[..bytes.len() - 2], &bytes[4..], &[0xff, 0xd9]] {
            assert!(CheckboxList::detect(corrupt, W, H).is_none());
        }
        let mut wide = raw.clone();
        row(&mut wide, 220, 148, 24, false);
        assert!(CheckboxList::detect(&jpeg(&wide, 90), W, H).is_none());
        let mut close = raw.clone();
        row(&mut close, 60, 99, 24, false);
        assert!(CheckboxList::detect(&jpeg(&close, 90), W, H).is_none());
        let mut bare = raw;
        rect(&mut bare, 80, 0, 100, H, WHITE);
        assert!(CheckboxList::detect(&jpeg(&bare, 90), W, H).is_none());
    }

    #[test]
    fn requires_a_new_tick_and_an_unchanged_list() {
        let initial = jpeg(&list(24, 0), 85);
        let first = || CheckboxList::detect(&initial, W, H).unwrap();
        let checked = list(24, 1);
        let with_tick = jpeg(&checked, 85);
        assert!(first().after_check(0, &initial).is_none());
        assert!(first().after_check(1, &with_tick).is_none());
        assert!(first().after_check(3, &with_tick).is_none());
        assert!(first().after_check(0, &[]).is_none());
        assert!(first().after_check(0, &jpeg(&list(24, 3), 85)).is_none());
        for (x, y, w, h) in [
            (46, 46, 28, 28),    // solid hover highlight
            (87, 55, 14, 9),     // selected item's label changed
            (160, 48, 192, 32),  // large replacement beyond the first few label characters
            (182, 54, 12, 10),   // another field on the selected row
            (300, 52, 90, 16),   // too wide for a trailing status
            (300, 52, 90, 3),    // even a thin bar can outgrow a status
            (150, 29, 210, 7),   // a banner in the border area
            (97, 144, 40, 8),    // another label changed
            (46, 218, 30, 30),   // a later target moved or disappeared
            (207, 84, 99, 116),  // an intervening dialog
            (10, 6, 180, 23),    // page title changed
            (101, 271, 172, 19), // unexpected banner
        ] {
            let mut altered = checked.clone();
            rect(&mut altered, x, y, w, h, DARK);
            assert!(
                first().after_check(0, &jpeg(&altered, 85)).is_none(),
                "{x},{y}"
            );
        }
        let mut tinted = checked.clone();
        rect(&mut tinted, 160, 48, 192, 32, Rgb([253, 253, 24]));
        assert!(first().after_check(0, &jpeg(&tinted, 85)).is_none());
        let mut counters = checked;
        rect(&mut counters, 309, 9, 12, 8, DARK);
        rect(&mut counters, 142, 275, 9, 11, DARK);
        assert!(first().after_check(0, &jpeg(&counters, 85)).is_some());
    }
}
