//! Raw frames, downscaling, JPEG encoding and change detection.

use image::codecs::jpeg::JpegEncoder;
use image::imageops::{self, FilterType};
use image::{ImageBuffer, RgbImage, Rgba};
use kotodama_proto::Size;

/// A captured RGBA frame, row-major, no padding.
#[derive(Clone, Debug)]
pub struct RawFrame {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

impl RawFrame {
    pub fn new(width: u32, height: u32, rgba: Vec<u8>) -> Self {
        assert_eq!(
            rgba.len(),
            (width * height * 4) as usize,
            "rgba buffer size mismatch"
        );
        Self {
            width,
            height,
            rgba,
        }
    }

    /// Solid-colour frame, handy for tests and the synthetic screen source.
    pub fn solid(width: u32, height: u32, rgb: [u8; 3]) -> Self {
        let mut rgba = Vec::with_capacity((width * height * 4) as usize);
        for _ in 0..width * height {
            rgba.extend_from_slice(&[rgb[0], rgb[1], rgb[2], 255]);
        }
        Self {
            width,
            height,
            rgba,
        }
    }

    pub fn size(&self) -> Size {
        Size::new(self.width, self.height)
    }

    /// Downscales to `target` (aspect handled by the caller) and drops alpha.
    pub fn to_rgb_scaled(&self, target: Size) -> RgbImage {
        let src = ImageBuffer::<Rgba<u8>, _>::from_raw(self.width, self.height, &self.rgba[..])
            .expect("valid frame");
        let mut rgb = RgbImage::new(target.width, target.height);
        let mut convert = |rgba: &[u8]| {
            for (d, s) in rgb
                .as_mut()
                .as_chunks_mut::<3>()
                .0
                .iter_mut()
                .zip(rgba.as_chunks::<4>().0)
            {
                *d = [s[0], s[1], s[2]];
            }
        };
        if target == self.size() {
            convert(&self.rgba);
            return rgb;
        }
        #[cfg(target_os = "macos")]
        if let Some(scaled) = scale_mac(self, target) {
            convert(&scaled);
            return rgb;
        }
        convert(&imageops::resize(
            &src,
            target.width,
            target.height,
            FilterType::Triangle,
        ));
        rgb
    }

    /// Crops a region given in this frame's pixels (clamped).
    pub fn crop(&self, x0: u32, y0: u32, x1: u32, y1: u32) -> RawFrame {
        let x0 = x0.min(self.width.saturating_sub(1));
        let y0 = y0.min(self.height.saturating_sub(1));
        let x1 = x1.clamp(x0 + 1, self.width);
        let y1 = y1.clamp(y0 + 1, self.height);
        let (w, h) = (x1 - x0, y1 - y0);
        let mut out = Vec::with_capacity((w * h * 4) as usize);
        for y in y0..y1 {
            let start = ((y * self.width + x0) * 4) as usize;
            out.extend_from_slice(&self.rgba[start..start + (w * 4) as usize]);
        }
        RawFrame::new(w, h, out)
    }
}

/// Accelerate scales all four channels independently. Keep the original
/// capture intact for crops and strict pixel comparisons.
#[cfg(target_os = "macos")]
fn scale_mac(frame: &RawFrame, target: Size) -> Option<Vec<u8>> {
    #[repr(C)]
    struct Buffer {
        data: *mut u8,
        height: usize,
        width: usize,
        row_bytes: usize,
    }
    #[link(name = "Accelerate", kind = "framework")]
    extern "C" {
        fn vImageScale_ARGB8888(src: &Buffer, dst: &Buffer, temp: *mut u8, flags: u32) -> isize;
    }
    let buffer = |data, size: Size| Buffer {
        data,
        height: size.height as usize,
        width: size.width as usize,
        row_bytes: size.width as usize * 4,
    };
    let src = buffer(frame.rgba.as_ptr().cast_mut(), frame.size());
    if src.row_bytes.checked_mul(src.height)? != frame.rgba.len()
        || frame.rgba.is_empty()
        || target.width == 0
        || target.height == 0
    {
        return None;
    }
    let mut pixels = vec![0; (target.width as usize * 4).checked_mul(target.height as usize)?];
    let dst = buffer(pixels.as_mut_ptr(), target);
    // SAFETY: both packed RGBA buffers cover height * row_bytes and do not
    // alias. vImage reads only the source, writes the separate destination
    // synchronously, and manages its temporary storage when passed null.
    let error = unsafe { vImageScale_ARGB8888(&src, &dst, std::ptr::null_mut(), 0) };
    (error == 0).then_some(pixels)
}

/// Encodes an RGB image as baseline JPEG.
pub fn encode_jpeg(img: &RgbImage, quality: u8) -> Vec<u8> {
    let mut out = Vec::with_capacity((img.width() * img.height() / 8) as usize);
    let mut enc = JpegEncoder::new_with_quality(&mut out, quality.clamp(1, 100));
    enc.encode_image(img)
        .expect("in-memory JPEG encode cannot fail");
    out
}

/// Decodes a JPEG into RGB (used by the training exporter and tests).
pub fn decode_jpeg(bytes: &[u8]) -> Result<RgbImage, image::ImageError> {
    Ok(image::load_from_memory_with_format(bytes, image::ImageFormat::Jpeg)?.to_rgb8())
}

/// Bounding box of changed pixels, in the frame's own coordinates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DirtyRect {
    pub x0: u32,
    pub y0: u32,
    pub x1: u32,
    pub y1: u32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Change {
    /// Fraction of grid cells that changed, 0.0..=1.0.
    pub fraction: f32,
    pub dirty: Option<DirtyRect>,
}

impl Change {
    pub fn is_static(&self) -> bool {
        self.dirty.is_none()
    }
}

/// Cheap screen-change detector.
///
/// The frame is split into `cell` x `cell` blocks; each block is summarised by
/// the mean luma of a sparse sample. A block counts as changed if its mean
/// moves by more than `threshold`. This catches cursor moves, typing and
/// scrolling while ignoring JPEG-level noise, and costs well under a
/// millisecond on a 4K frame.
pub struct ChangeDetector {
    cell: u32,
    threshold: u8,
    prev: Option<(u32, u32, Vec<u8>)>,
}

impl ChangeDetector {
    pub fn new(cell: u32, threshold: u8) -> Self {
        Self {
            cell: cell.max(4),
            threshold,
            prev: None,
        }
    }

    fn signature(&self, f: &RawFrame) -> Vec<u8> {
        let (cols, rows) = (f.width.div_ceil(self.cell), f.height.div_ceil(self.cell));
        let mut sig = Vec::with_capacity((cols * rows) as usize);
        let step = (self.cell / 4).max(1);
        for r in 0..rows {
            for c in 0..cols {
                let (mut sum, mut n) = (0u32, 0u32);
                let mut y = r * self.cell;
                while y < ((r + 1) * self.cell).min(f.height) {
                    let mut x = c * self.cell;
                    while x < ((c + 1) * self.cell).min(f.width) {
                        let i = ((y * f.width + x) * 4) as usize;
                        let px = &f.rgba[i..i + 3];
                        // integer BT.601 luma
                        sum +=
                            (299 * px[0] as u32 + 587 * px[1] as u32 + 114 * px[2] as u32) / 1000;
                        n += 1;
                        x += step;
                    }
                    y += step;
                }
                sig.push((sum / n.max(1)) as u8);
            }
        }
        sig
    }

    /// Compares with the previous frame and remembers this one.
    pub fn observe(&mut self, f: &RawFrame) -> Change {
        let sig = self.signature(f);
        let cols = f.width.div_ceil(self.cell);
        let change = match &self.prev {
            Some((w, h, prev)) if *w == f.width && *h == f.height => {
                let mut changed = 0usize;
                let mut rect: Option<DirtyRect> = None;
                for (i, (a, b)) in sig.iter().zip(prev.iter()).enumerate() {
                    if a.abs_diff(*b) > self.threshold {
                        changed += 1;
                        let (c, r) = (i as u32 % cols, i as u32 / cols);
                        let cell = DirtyRect {
                            x0: c * self.cell,
                            y0: r * self.cell,
                            x1: ((c + 1) * self.cell).min(f.width),
                            y1: ((r + 1) * self.cell).min(f.height),
                        };
                        rect = Some(match rect {
                            None => cell,
                            Some(d) => DirtyRect {
                                x0: d.x0.min(cell.x0),
                                y0: d.y0.min(cell.y0),
                                x1: d.x1.max(cell.x1),
                                y1: d.y1.max(cell.y1),
                            },
                        });
                    }
                }
                Change {
                    fraction: changed as f32 / sig.len().max(1) as f32,
                    dirty: rect,
                }
            }
            // First frame or resolution change: everything is new.
            _ => Change {
                fraction: 1.0,
                dirty: Some(DirtyRect {
                    x0: 0,
                    y0: 0,
                    x1: f.width,
                    y1: f.height,
                }),
            },
        };
        self.prev = Some((f.width, f.height, sig));
        change
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_change_region() {
        let mut d = ChangeDetector::new(16, 8);
        let a = RawFrame::solid(64, 64, [10, 10, 10]);
        assert_eq!(d.observe(&a).fraction, 1.0);
        assert!(d.observe(&a).is_static());

        let mut b = a.clone();
        for y in 20..30 {
            for x in 40..50 {
                let i = ((y * 64 + x) * 4) as usize;
                b.rgba[i..i + 3].copy_from_slice(&[250, 250, 250]);
            }
        }
        let c = d.observe(&b);
        let r = c.dirty.expect("change seen");
        assert!(
            r.x0 <= 40 && r.x1 >= 50 && r.y0 <= 20 && r.y1 >= 30,
            "{r:?}"
        );
        assert!(c.fraction > 0.0 && c.fraction < 0.5);
    }

    #[test]
    fn scaling_preserves_orientation_channels_and_original_pixels() {
        let mut f = RawFrame::solid(161, 99, [0, 0, 0]);
        for (i, p) in f.rgba.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            p[0] = if i % 161 < 80 { 225 } else { 16 };
            p[1] = if i / 161 < 50 { 36 } else { 203 };
            p[2] = 94;
        }
        let original = f.rgba.clone();
        for size in [f.size(), Size::new(98, 55), Size::new(80, 49)] {
            let rgb = f.to_rgb_scaled(size);
            assert_eq!(rgb.dimensions(), (size.width, size.height));
            for (x, y, expected) in [
                (6, 6, [225, 36, 94]),
                (size.width - 6, 6, [16, 36, 94]),
                (6, size.height - 6, [225, 203, 94]),
                (size.width - 6, size.height - 6, [16, 203, 94]),
            ] {
                assert!(rgb
                    .get_pixel(x, y)
                    .0
                    .iter()
                    .zip(expected)
                    .all(|(a, b)| a.abs_diff(b) <= 1));
            }
        }
        assert_eq!(original, f.rgba);
    }

    #[test]
    fn jpeg_roundtrip_and_scale() {
        let f = RawFrame::solid(200, 100, [200, 30, 30]);
        let rgb = f.to_rgb_scaled(Size::new(100, 50));
        assert_eq!((rgb.width(), rgb.height()), (100, 50));
        let jpg = encode_jpeg(&rgb, 70);
        assert_eq!(&jpg[..2], &[0xff, 0xd8]);
        let back = decode_jpeg(&jpg).unwrap();
        assert_eq!((back.width(), back.height()), (100, 50));
        let p = back.get_pixel(50, 25);
        assert!(p[0] > 150 && p[1] < 80, "{p:?}");
    }

    #[test]
    fn crop_clamps() {
        let f = RawFrame::solid(10, 10, [1, 2, 3]);
        let c = f.crop(8, 8, 50, 50);
        assert_eq!((c.width, c.height), (2, 2));
    }
}
