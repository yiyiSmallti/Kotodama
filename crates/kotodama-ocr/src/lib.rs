//! On-device OCR for local text targets and temporary dictation hints.
use image::{codecs::jpeg::JpegDecoder, DynamicImage, ImageDecoder, RgbImage};
use std::io::Cursor;

mod boxes;
pub use boxes::CheckboxList;

fn valid_size(width: u32, height: u32) -> bool {
    width > 0 && height > 0 && width <= 8192 && height <= 8192 && width * height <= 16_777_216
}

// Validate the header before allocating pixels, then reuse this decoder.
fn screen_decoder(jpeg: &[u8], width: u32, height: u32) -> Option<JpegDecoder<Cursor<&[u8]>>> {
    if jpeg.len() > 16 * 1024 * 1024 {
        return None;
    }
    let decoder = JpegDecoder::new(Cursor::new(jpeg)).ok()?;
    (decoder.dimensions() == (width, height)).then_some(decoder)
}

/// Check a single text target after user confirmation.
pub fn same_region(before: &[u8], after: &[u8], width: u32, height: u32, area: [u32; 4]) -> bool {
    same_regions(before, after, width, height, &[area])
}

/// Check all top-left `[x, y, width, height]` targets, including a three-pixel
/// margin around each label. Empty selections and unreadable frames fail closed.
pub fn same_regions(
    before: &[u8],
    after: &[u8],
    width: u32,
    height: u32,
    areas: &[[u32; 4]],
) -> bool {
    if areas.is_empty()
        || !valid_size(width, height)
        || areas.iter().any(|&[x, y, w, h]| {
            w == 0 || h == 0 || w > width.saturating_sub(x) || h > height.saturating_sub(y)
        })
    {
        return false;
    }
    let decode = |jpeg: &[u8]| {
        // The JPEG decoder tolerates truncated scans. Our screen encoder always
        // writes an end marker, so reject incomplete frames even if identical.
        if !jpeg.ends_with(&[0xff, 0xd9]) {
            return None;
        }
        let decoder = screen_decoder(jpeg, width, height)?;
        Some(DynamicImage::from_decoder(decoder).ok()?.into_rgb8())
    };
    let Some(a) = decode(before) else {
        return false;
    };
    if before == after {
        return true;
    }
    let Some(b) = decode(after) else {
        return false;
    };
    areas.iter().all(|&area| same_patch(&a, &b, area))
}

fn same_patch(a: &RgbImage, b: &RgbImage, [x, y, w, h]: [u32; 4]) -> bool {
    const NOISE: u8 = 20;
    const STRONG_CHANGE: u8 = 96;
    let left = x.saturating_sub(3);
    let top = y.saturating_sub(3);
    let right = (x + w + 3).min(a.width());
    let bottom = (y + h + 3).min(a.height());

    // Smooth moderate changes with a [1, 2, 1] filter on each axis. Signed
    // JPEG ringing tends to cancel, while a local colour shift survives even
    // when the luminance stays constant. Clip the kernel at the patch edges.
    let changed_near = |x: u32, y: u32, c: usize| {
        let mut sum = 0;
        let mut weight = 0;
        for j in y.saturating_sub(1).max(top)..(y + 2).min(bottom) {
            for i in x.saturating_sub(1).max(left)..(x + 2).min(right) {
                let k = (1 + i32::from(i == x)) * (1 + i32::from(j == y));
                let delta = i32::from(a.get_pixel(i, j)[c]) - i32::from(b.get_pixel(i, j)[c]);
                sum += k * delta;
                weight += k;
            }
        }
        sum.abs() > i32::from(NOISE) * weight
    };

    // Most label rows are byte-identical when another part of the UI changes.
    for y in top..bottom {
        let start = ((y * a.width() + left) * 3) as usize;
        let end = start + (right - left) as usize * 3;
        let p = &a.as_raw()[start..end];
        let q = &b.as_raw()[start..end];
        if p == q {
            continue;
        }
        for (offset, (&u, &v)) in p.iter().zip(q).enumerate() {
            let diff = u.abs_diff(v);
            // A single high-contrast dot can change the meaning of a label.
            if diff >= STRONG_CHANGE
                || (diff > NOISE && changed_near(left + (offset / 3) as u32, y, offset % 3))
            {
                return false;
            }
        }
    }
    true
}

#[cfg(any(target_os = "linux", test))]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
use linux as platform;
#[cfg(target_os = "macos")]
use macos as platform;
#[cfg(windows)]
use windows as platform;

/// Coordinates have the same top-left origin as a Kotodama video frame.
#[derive(Clone, PartialEq, Debug)]
pub struct Line {
    pub text: String,
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
    pub confidence: f32,
}

/// Blocking, local operation. Never pass unchecked frame metadata to a native decoder.
pub fn recognize(jpeg: &[u8], width: u32, height: u32) -> Result<Vec<Line>, &'static str> {
    recognize_with(jpeg, width, height, platform::recognize)
}

/// Fast Latin and digit recognition for checking a requested number's length.
#[cfg(target_os = "macos")]
pub fn recognize_digits(jpeg: &[u8], width: u32, height: u32) -> Result<Vec<Line>, &'static str> {
    recognize_with(jpeg, width, height, macos::digits)
}

fn recognize_with(
    jpeg: &[u8],
    width: u32,
    height: u32,
    run: impl FnOnce(&[u8], u32, u32) -> Result<Vec<Line>, &'static str>,
) -> Result<Vec<Line>, &'static str> {
    if !valid_size(width, height) || screen_decoder(jpeg, width, height).is_none() {
        return Err("无法识别当前画面，请检查画面尺寸和录屏权限。");
    }
    let mut lines = run(jpeg, width, height)?;
    lines.retain(|line| {
        !line.text.trim().is_empty()
            && line.text.len() <= 2048
            && !line.text.contains(char::is_control)
            && line.w > 0
            && line.h > 0
            && line.x.saturating_add(line.w) <= width
            && line.y.saturating_add(line.h) <= height
            && (0.0..=1.0).contains(&line.confidence)
    });
    lines.sort_by_key(|line| (line.y, line.x));
    lines.truncate(4096);
    Ok(lines)
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
mod platform {
    pub fn recognize(_: &[u8], _: u32, _: u32) -> Result<Vec<super::Line>, &'static str> {
        Err("此平台暂不支持本机文字识别。")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{codecs::jpeg::JpegEncoder, Rgb};

    const TARGETS: [[u32; 4]; 2] = [[8, 8, 12, 16], [64, 28, 12, 16]];

    fn labels() -> RgbImage {
        let mut frame = RgbImage::from_pixel(96, 56, Rgb([240; 3]));
        // Two H glyphs far enough apart for an unrelated update between them.
        for [x, y, w, h] in TARGETS {
            for j in 0..h {
                for i in 0..w {
                    if i < 2 || i >= w - 2 || (7..9).contains(&j) {
                        frame.put_pixel(x + i, y + j, Rgb([24; 3]));
                    }
                }
            }
        }
        frame
    }

    fn jpeg(frame: &RgbImage, quality: u8) -> Vec<u8> {
        let mut data = Vec::new();
        JpegEncoder::new_with_quality(&mut data, quality)
            .encode_image(frame)
            .unwrap();
        data
    }

    #[test]
    fn compares_each_label_without_including_the_gap() {
        let mut frame = labels();
        let before = jpeg(&frame, 70);
        for y in 20..30 {
            frame.put_pixel(42, y, Rgb([0; 3]));
        }
        let elsewhere = jpeg(&frame, 70);
        assert_ne!(before, elsewhere);
        assert!(same_regions(&before, &elsewhere, 96, 56, &TARGETS));

        // A dot in the second label matters even when the first still matches.
        frame.put_pixel(69, 32, Rgb([0; 3]));
        let changed = jpeg(&frame, 70);
        assert!(same_region(&before, &changed, 96, 56, TARGETS[0]));
        assert!(!same_region(&before, &changed, 96, 56, TARGETS[1]));
        assert!(!same_regions(&before, &changed, 96, 56, &TARGETS));
    }

    #[test]
    fn detects_colour_changes_at_similar_luminance() {
        let coloured = |x, y, colour| {
            let mut frame = labels();
            for j in y..y + 2 {
                for i in x..x + 2 {
                    frame.put_pixel(i, j, Rgb(colour));
                }
            }
            jpeg(&frame, 90)
        };
        for (x, y) in [(11, 11), (11, 12), (12, 11), (12, 12)] {
            let before = coloured(x, y, [175, 90, 65]);
            let after = coloured(x, y, [115, 108, 65]);
            assert!(!same_regions(&before, &after, 96, 56, &TARGETS), "{x}, {y}");
        }
    }

    #[test]
    fn tolerates_jpeg_noise_around_text_edges() {
        let mut frame = labels();
        let before = jpeg(&frame, 70);
        for (x, y, p) in frame.enumerate_pixels_mut() {
            p[0] += ((x + 3 * y) % 5) as u8;
        }
        assert!(same_regions(&before, &jpeg(&frame, 90), 96, 56, &TARGETS));
    }

    #[test]
    fn validates_all_rectangles_even_for_identical_frames() {
        let data = jpeg(&labels(), 70);
        assert!(same_regions(&data, &data, 96, 56, &[[95, 55, 1, 1]]));
        assert!(!same_regions(&data, &data, 96, 56, &[]));
        for bad in [
            [0, 0, 0, 1],
            [0, 0, 1, 0],
            [95, 0, 2, 1],
            [0, 55, 1, 2],
            [u32::MAX, 0, 2, 1],
            [0, 1, 1, u32::MAX],
        ] {
            assert!(!same_regions(&data, &data, 96, 56, &[TARGETS[0], bad]));
        }
        assert!(!same_regions(&data, &data, 97, 56, &TARGETS));
        assert!(!same_regions(&data, &data, u32::MAX, u32::MAX, &TARGETS));
    }

    #[test]
    fn unreadable_or_mismatched_frames_fail_closed() {
        let data = jpeg(&labels(), 70);
        let other_size = jpeg(&RgbImage::new(96, 55), 70);
        for bad in [&data[..data.len() - 2], b"bad\xff\xd9", &[], &other_size] {
            assert!(!same_regions(bad, bad, 96, 56, &TARGETS));
            assert!(!same_regions(bad, &data, 96, 56, &TARGETS));
            assert!(!same_regions(&data, bad, 96, 56, &TARGETS));
        }
    }

    #[test]
    fn only_jpegs_matching_the_declared_geometry_are_accepted() {
        let mut data = Vec::new();
        JpegEncoder::new(&mut data)
            .encode(&[255; 100], 10, 10, image::ExtendedColorType::L8)
            .unwrap();
        assert!(recognize(&data, 9, 10).is_err());
        assert!(recognize(b"no image", 10, 10).is_err());
        assert!(recognize(&[], u32::MAX, u32::MAX).is_err());
    }
}
