//! OCR locates text, not controls. Look for a bounded, strongly coloured
//! button around the complete label and for a second copy missed by OCR.

use super::Rect;
use kotodama_proto::VideoFrame;

type Pixel = [u8; 3];

fn distance(a: Pixel, b: Pixel) -> u8 {
    a[0].abs_diff(b[0])
        .max(a[1].abs_diff(b[1]))
        .max(a[2].abs_diff(b[2]))
}

fn light([r, g, b]: Pixel) -> u8 {
    ((u16::from(r) + u16::from(g) * 2 + u16::from(b)) / 4) as u8
}

pub(super) struct Image {
    width: u32,
    height: u32,
    rgb: Vec<u8>,
}

impl Image {
    // Only after recognize or CheckboxList has validated the JPEG header
    // against the bounded frame dimensions.
    pub fn decoded(frame: &VideoFrame) -> Option<Self> {
        let image = kotodama_media::decode_jpeg(&frame.jpeg).ok()?;
        let (width, height) = image.dimensions();
        if (width, height) != (frame.width.into(), frame.height.into()) {
            return None;
        }
        Some(Self {
            width,
            height,
            rgb: image.into_raw(),
        })
    }

    fn at(&self, x: u32, y: u32) -> Pixel {
        self.rgb.as_chunks::<3>().0[(self.width * y + x) as usize]
    }

    pub fn button(&self, label: Rect) -> Option<Rect> {
        let (x, y) = label.center();
        let size = label.h;
        let pad = (size / 6).max(2);
        if label.w * 2 < size * 3
            || label.w > size * 8
            || label.y <= pad
            || label.right() >= self.width
            || label.bottom() >= self.height
        {
            return None;
        }
        let fill = self.at(x, label.y - pad);
        // Muted/grey controls, flat text on a panel, a washed-out modal
        // background and links without edges are not positive evidence.
        if fill.iter().max()? - fill.iter().min()? < 50 {
            return None;
        }
        let outside = |x, y| distance(self.at(x, y), fill) > 56;
        let left = (0..label.x).rev().find(|&u| outside(u, y))? + 1;
        let right = (label.right()..self.width).find(|&u| outside(u, y))?;
        let top = (0..label.y).rev().find(|&v| outside(x, v))? + 1;
        let bottom = (label.bottom()..self.height).find(|&v| outside(x, v))?;
        let area = Rect {
            x: left,
            y: top,
            w: right - left,
            h: bottom - top,
        };
        let (cx, cy) = area.center();
        if left < 3
            || top < 3
            || right + 3 >= self.width
            || bottom + 3 >= self.height
            || left + pad > label.x
            || right < label.right() + pad
            || top + pad > label.y
            || bottom < label.bottom() + pad
            || area.h > size * 4
            || area.w > size * 14
            || area.w <= area.h
            || cx.abs_diff(x) > size / 2
            || cy.abs_diff(y) > size / 3
        {
            return None;
        }
        // Corroborate all four edges over their straight portions. Sampling
        // across the centre tolerates rounded corners and antialiasing.
        for i in 2..=6 {
            let u = left + area.w * i / 8;
            let v = top + area.h * i / 8;
            if outside(u, top + 2)
                || outside(u, bottom - 3)
                || outside(left + 2, v)
                || outside(right - 3, v)
                || !outside(u, top - 3)
                || !outside(u, bottom + 2)
                || !outside(left - 3, v)
                || !outside(right + 2, v)
            {
                return None;
            }
        }
        self.unique_ink(label, fill).then_some(area)
    }

    // Pre-filter with ink in each third and one background pixel. Verify
    // competing locations against the whole label, never relocate the click.
    fn unique_ink(&self, label: Rect, fill: Pixel) -> bool {
        let w = self.width as usize;
        let height = label.h as usize;
        let width = label.w as usize;
        let start = (label.y * self.width + label.x) as usize;
        let rgb = self.rgb.as_chunks::<3>().0;
        let mut ink = [None; 3];
        let mut count = 0;
        for y in 0..height {
            for x in 0..width {
                let offset = y * w + x;
                if light(rgb[start + offset]).abs_diff(light(fill)) > 110 {
                    ink[3 * x / width] = Some(offset);
                    count += 1;
                }
            }
        }
        let [Some(a), Some(b), Some(c)] = ink else {
            return false;
        };
        if count * 24 < width * height || count * 2 > width * height {
            return false;
        }
        let mut budget = 4_000_000usize;
        for y in 0..=self.height as usize - height {
            'location: for x in 0..=w - width {
                let at = y * w + x;
                if distance(rgb[at], rgb[start]) > 55
                    || distance(rgb[at + a], rgb[start + a]) > 60
                    || distance(rgb[at + b], rgb[start + b]) > 60
                    || distance(rgb[at + c], rgb[start + c]) > 60
                    || x.abs_diff(label.x as usize) <= 2 && y.abs_diff(label.y as usize) <= 2
                {
                    continue;
                }
                let mut errors = 0;
                for row in 0..height {
                    if budget < width {
                        return false;
                    }
                    budget -= width;
                    for i in row * w..row * w + width {
                        if distance(rgb[start + i], rgb[at + i]) > 48 {
                            errors += 1;
                        }
                    }
                    if errors > count / 5 {
                        continue 'location;
                    }
                }
                return false;
            }
        }
        true
    }
}

impl Image {
    // Signed ringing cancels around an edge. A translucent patch or stroke
    // shifts neighbouring pixels together. Use the same separable [1,2,1]
    // filter as the OCR crate, only for small excursions in a boundary block.
    fn isolated_noise(&self, new: &Self, x: u32, y: u32) -> bool {
        if x == 0 || y == 0 || x + 1 >= self.width || y + 1 >= self.height {
            return false;
        }
        let mut sum = [0i32; 3];
        for v in y - 1..=y + 1 {
            for u in x - 1..=x + 1 {
                let weight = (1 + i32::from(u == x)) * (1 + i32::from(v == y));
                let a = self.at(u, v);
                let b = new.at(u, v);
                for i in 0..3 {
                    sum[i] += weight * (i32::from(a[i]) - i32::from(b[i]));
                }
            }
        }
        sum.into_iter().all(|channel| channel.abs() <= 10 * 16)
    }

    // after_check owns proof of each individual tick. This end-to-end
    // comparison catches intervening UI (including textless overlays) and
    // protects the whole control, not just the point or its OCR text.
    pub fn same_scene(
        &self,
        new: &Self,
        rows: &[[u32; 2]],
        changes: &[Rect],
        page: Rect,
        button: Rect,
    ) -> bool {
        let mut selected = Vec::new();
        for &[x, y] in rows {
            // CheckboxList gives centres of empty, bright squares. Recover
            // the scale from the first dark border on the centre scanline.
            let Some(r) = (1..=24.min(x)).find(|&r| light(self.at(x - r, y)) < 185) else {
                return false;
            };
            if r < 6 || x + r >= self.width || y < r || y + r >= self.height {
                return false;
            }
            let half = r - 2;
            let dark = (y - half..y + half)
                .map(|v| {
                    (x - half..x + half)
                        .filter(|&u| light(new.at(u, v)) < 175)
                        .count()
                })
                .sum::<usize>();
            if dark > (2 * half * half) as usize {
                selected.push((x, y, r));
            }
        }
        if selected.is_empty() || selected.len() > 5 {
            return false;
        }
        let protected = [page.padded(3), button.padded(3)];
        let mut borders = vec![[0u32; 2]; selected.len()];
        let mut noise = 128;
        let mut ringing = vec![0u32; selected.len()];
        let pixels = self.rgb.as_chunks::<3>().0;
        let other = new.rgb.as_chunks::<3>().0;
        for y in 0..self.height {
            let range = (y * self.width) as usize..((y + 1) * self.width) as usize;
            if pixels[range.clone()] == other[range.clone()] {
                continue;
            }
            // JPEG ringing can reach the end of a chroma-subsampled
            // 16x16 unit. Check block membership before distance: at a
            // midpoint only one neighbour may share this block.
            let row = selected
                .iter()
                .enumerate()
                .filter(|(_, (_, cy, r))| {
                    (cy.saturating_sub(8 * r / 3) / 16..=(cy + 8 * r / 3) / 16).contains(&(y / 16))
                })
                .min_by_key(|(_, (_, cy, _))| cy.abs_diff(y));
            let mut side = 0;
            let mut border = false;
            for (x, (&a, &b)) in pixels[range.clone()].iter().zip(&other[range]).enumerate() {
                let delta = distance(a, b);
                if delta <= 8 {
                    continue;
                }
                let x = x as u32;
                if protected.iter().any(|a| a.contains(x, y)) {
                    return false;
                }
                if changes.iter().any(|a| a.contains(x, y)) {
                    continue;
                }
                let Some((i, &(cx, cy, r))) = row else {
                    // Tolerate sparse ringing outside dynamic areas, never
                    // a broadly dimmed scene or translucent overlay.
                    if delta > 20 || noise == 0 {
                        return false;
                    }
                    noise -= 1;
                    continue;
                };
                // Selection may tint the row and darken its thin outer
                // border. Do not allow changed item ink or a new panel.
                let dy = y.abs_diff(cy);
                if dy > 8 * r / 3 {
                    if delta <= 20 && !self.isolated_noise(new, x, y) {
                        if noise == 0 {
                            return false;
                        }
                        noise -= 1;
                    }
                    if delta > 20 {
                        if delta > 32 || ringing[i] >= r / 2 || !self.isolated_noise(new, x, y) {
                            return false;
                        }
                        ringing[i] += 1;
                    }
                    continue;
                }
                if delta <= 80 || x.abs_diff(cx).max(dy) <= r + 3 {
                    continue;
                }
                // Match after_check's allowance for isolated bright
                // chroma speckles. Adjacent changes or dark ink still veto.
                if delta < 96
                    && dy < 2 * r
                    && ringing[i] < r / 2
                    && x > 0
                    && x + 1 < self.width
                    && y > 0
                    && y + 1 < self.height
                    && (0..3).all(|channel| a[channel].min(b[channel]) >= 150)
                    && [(x - 1, y), (x + 1, y), (x, y - 1), (x, y + 1)]
                        .into_iter()
                        .all(|(u, v)| light(self.at(u, v)).abs_diff(light(new.at(u, v))) < 56)
                {
                    ringing[i] += 1;
                    continue;
                }
                if (x < cx || x >= self.width * 3 / 4) && side < 8 {
                    side += 1;
                    continue;
                }
                if dy < 2 * r {
                    return false;
                }
                if !border {
                    border = true;
                    let edge = &mut borders[i][usize::from(y > cy)];
                    *edge += 1;
                    if *edge > 3 {
                        return false;
                    }
                }
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ringing_cancels_but_a_patch_of_the_same_amplitude_does_not() {
        let solid = |c| Image {
            width: 8,
            height: 8,
            rgb: vec![c; 8 * 8 * 3],
        };
        let white = solid(237);
        let mut grey = solid(237);
        grey.rgb[(4 * 8 + 4) * 3..(4 * 8 + 5) * 3].fill(210);
        assert!(white.isolated_noise(&grey, 4, 4));
        assert!(!white.isolated_noise(&solid(210), 4, 4));
        assert!(!white.isolated_noise(&solid(221), 4, 4));
        assert!(!white.isolated_noise(&grey, 0, 4));
    }
}
