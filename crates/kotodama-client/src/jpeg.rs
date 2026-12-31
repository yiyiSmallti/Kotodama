//! Hardware-optimized ImageIO encoding for the desktop stream. Keep the
//! portable encoder for unsupported buffers, errors, crops and exports.
use objc2_core_foundation::{CFData, CFDictionary, CFMutableData, CFNumber, CFString};
use objc2_core_graphics::{
    CGBitmapInfo, CGColorRenderingIntent, CGColorSpace, CGDataProvider, CGImage,
};
use objc2_image_io::{kCGImageDestinationLossyCompressionQuality, CGImageDestination};

pub(super) fn encode(rgb: &[u8], width: u32, height: u32, quality: u8) -> Option<Vec<u8>> {
    let w = width as usize;
    let h = height as usize;
    let stride = w.checked_mul(3)?;
    if w == 0 || h == 0 || stride.checked_mul(h)? != rgb.len() {
        return None;
    }
    objc2::rc::autoreleasepool(|_| {
        let input = CFData::from_bytes(rgb);
        let provider = CGDataProvider::with_cf_data(Some(&input))?;
        let space = CGColorSpace::new_device_rgb()?;
        let output = CFMutableData::new(None, 0)?;
        let quality = CFNumber::new_cgfloat(f64::from(quality.clamp(1, 100)) / 100.0);
        // SAFETY: the provider owns a copy of the validated packed RGB8
        // buffer. No decode array is used. The only option is the documented
        // quality CFNumber. All references live until synchronous finalization.
        unsafe {
            let image = CGImage::new(
                w,
                h,
                8,
                24,
                stride,
                Some(&space),
                CGBitmapInfo(0),
                Some(&provider),
                std::ptr::null(),
                false,
                CGColorRenderingIntent::RenderingIntentDefault,
            )?;
            let dst = CGImageDestination::with_data(
                &output,
                &CFString::from_static_str("public.jpeg"),
                1,
                None,
            )?;
            let props = CFDictionary::from_slices(
                &[kCGImageDestinationLossyCompressionQuality],
                &[&*quality],
            );
            dst.add_image(&image, Some(props.as_opaque()));
            if !dst.finalize() {
                return None;
            }
        }
        let bytes = output.to_vec();
        (!bytes.is_empty()).then_some(bytes)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use kotodama_media::{decode_jpeg, encode_jpeg, RawFrame};
    #[test]
    fn mac_stream_channels_orientation_and_dimensions() {
        let mut raw = RawFrame::solid(121, 81, [255, 5, 5]);
        for px in raw.rgba[4 * 121 * 40..].as_chunks_mut::<4>().0.iter_mut() {
            px.copy_from_slice(&[5, 5, 255, 255]);
        }
        let rgb = raw.to_rgb_scaled(raw.size());
        let jpg = encode(rgb.as_raw(), 121, 81, 70).unwrap();
        let image = decode_jpeg(&jpg).unwrap();
        assert_eq!(image.dimensions(), (121, 81));
        assert!(image.get_pixel(60, 6)[0] > 230 && image.get_pixel(60, 72)[2] > 230);
        assert!(encode(rgb.as_raw(), 121, 80, 70).is_none());
        assert!(encode(&[], 0, 0, 70).is_none());
    }
    #[test]
    #[ignore = "measure release encoders on a representative stream size"]
    fn time_encoders() {
        let mut raw = RawFrame::solid(1280, 720, [255; 3]);
        for (i, p) in raw.rgba.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            if i / 1280 % 30 < 16 && i % 1280 < 955 {
                let c = (i.wrapping_mul(37) % 205) as u8;
                p[..3].fill(c);
            }
        }
        let rgb = raw.to_rgb_scaled(raw.size());
        for native in [false, true] {
            let mut ts = vec![];
            for _ in 0..41 {
                let start = std::time::Instant::now();
                let data = if native {
                    encode(rgb.as_raw(), 1280, 720, 70).unwrap()
                } else {
                    encode_jpeg(&rgb, 70)
                };
                ts.push(start.elapsed().as_micros());
                std::hint::black_box(data);
            }
            ts.sort_unstable();
            println!("ImageIO={native} median={}us p95={}us", ts[20], ts[38]);
        }
    }
}
