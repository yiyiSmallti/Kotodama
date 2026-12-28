//! Synchronous, on-device recognition of an already captured JPEG.
use super::Line;
use objc2::rc::{autoreleasepool, Allocated, Retained};
use objc2::runtime::{AnyClass, AnyObject};
use objc2::{class, msg_send, sel};
use objc2_foundation::{ns_string, NSArray, NSData, NSDictionary, NSError, NSRect, NSString};

#[link(name = "Vision", kind = "framework")]
extern "C" {}

enum Mode {
    Labels,
    Digits,
}

pub(super) fn recognize(jpeg: &[u8], width: u32, height: u32) -> Result<Vec<Line>, &'static str> {
    recognize_text(jpeg, width, height, Mode::Labels)
}

pub(super) fn digits(jpeg: &[u8], width: u32, height: u32) -> Result<Vec<Line>, &'static str> {
    recognize_text(jpeg, width, height, Mode::Digits)
}

type StageDevices = NSDictionary<NSString, NSArray<AnyObject>>;

// Prefer CPU for short UI label reads on Apple Silicon. This is a preference
// for the exposed Vision stages only: even a CPU-only request can incur an
// initial ANE compilation inside the system text recognizer. Keep Intel's
// existing device selection.
//
// SAFETY: request is a thread-local VNRecognizeTextRequest, fully configured
// before querying support. Both the stage keys and devices come from that
// request. Dynamic lookup avoids importing macOS 14 symbols on older systems.
unsafe fn prefer_label_cpu(request: &AnyObject) {
    if !cfg!(target_arch = "aarch64") {
        return;
    }
    let class = request.class();
    if !class.responds_to(sel!(supportedComputeStageDevicesAndReturnError:))
        || !class.responds_to(sel!(setComputeDevice:forComputeStage:))
    {
        // The only public device control on pre-14 Vision.
        if class.responds_to(sel!(setUsesCPUOnly:)) {
            let _: () = unsafe { msg_send![request, setUsesCPUOnly: true] };
        }
        return;
    }

    // VNRequest permits a null NSError** here. Leave unsupported stages and
    // failed capability queries at their defaults.
    let error = std::ptr::null_mut::<*mut NSError>();
    let stages: Option<Retained<StageDevices>> =
        unsafe { msg_send![request, supportedComputeStageDevicesAndReturnError: error] };
    let (Some(stages), Some(cpu)) = (stages, AnyClass::get(c"MLCPUComputeDevice")) else {
        return;
    };
    let (keys, choices) = stages.to_vecs();
    for (stage, devices) in keys.into_iter().zip(choices) {
        for device in devices.to_vec() {
            let is_cpu: bool = unsafe { msg_send![&*device, isKindOfClass: cpu] };
            if is_cpu {
                let _: () = unsafe {
                    msg_send![request, setComputeDevice: &*device, forComputeStage: &*stage]
                };
                break;
            }
        }
    }
}

fn recognize_text(
    jpeg: &[u8],
    width: u32,
    height: u32,
    mode: Mode,
) -> Result<Vec<Line>, &'static str> {
    autoreleasepool(|_| {
        let data = NSData::with_bytes(jpeg);
        let options = NSDictionary::<NSString, AnyObject>::new();
        let languages = NSArray::from_slice(&[
            ns_string!("zh-Hans"),
            ns_string!("zh-Hant"),
            ns_string!("en-US"),
        ]);

        // SAFETY: The immutable image data outlives the synchronous request.
        // The handler and request stay on this thread. Vision's default
        // accurate recognition level supports Chinese as well as English.
        let observations: Option<Retained<NSArray<AnyObject>>> = unsafe {
            let alloc: Allocated<AnyObject> = msg_send![class!(VNImageRequestHandler), alloc];
            let handler: Option<Retained<AnyObject>> =
                msg_send![alloc, initWithData: &*data, options: &*options];
            let handler = handler.ok_or("无法读取当前画面。")?;
            let request: Retained<AnyObject> = msg_send![class!(VNRecognizeTextRequest), new];
            let _: () = msg_send![&*request, setUsesLanguageCorrection: false];
            if matches!(mode, Mode::Labels) {
                // Keep the accurate level for Chinese. Select revision 2 up
                // front where supported: on some systems revision 3 loads a
                // handwriting model that breaks subsequent requests, including
                // a later fallback to revision 2 in the same process.
                let revisions: Retained<AnyObject> =
                    msg_send![class!(VNRecognizeTextRequest), supportedRevisions];
                let available: bool = msg_send![&*revisions, containsIndex: 2usize];
                if available {
                    let _: () = msg_send![&*request, setRevision: 2usize];
                }
            }
            if matches!(mode, Mode::Digits) {
                // VNRequestTextRecognitionLevelFast, which defaults to en-US.
                let _: () = msg_send![&*request, setRecognitionLevel: 1isize];
            } else {
                let _: () = msg_send![&*request, setRecognitionLanguages: &*languages];
                prefer_label_cpu(&request);
            }
            let requests = NSArray::from_slice(&[&*request]);
            let result: Result<(), Retained<NSError>> =
                msg_send![&*handler, performRequests: &*requests, error: _];
            result.map_err(|_| "macOS 文字识别失败，请重试。")?;
            msg_send![&*request, results]
        };

        let Some(observations) = observations else {
            return Ok(Vec::new());
        };
        let count = observations.count();
        let mut lines = Vec::with_capacity(count);
        for i in 0..count {
            let observation = observations.objectAtIndex(i);
            // SAFETY: VNRecognizeTextRequest returns VNRecognizedTextObservation
            // objects. Their candidates are VNRecognizedText, with a float
            // confidence. NSRect aliases CGRect on macOS.
            let (text, confidence, bounds): (Retained<NSString>, f32, NSRect) = unsafe {
                let candidates: Retained<NSArray<AnyObject>> =
                    msg_send![&*observation, topCandidates: 1usize];
                let Some(best) = candidates.firstObject() else {
                    continue;
                };
                (
                    msg_send![&*best, string],
                    msg_send![&*best, confidence],
                    msg_send![&*observation, boundingBox],
                )
            };
            let (x, y, w, h) = pixel_bounds(bounds, width, height);
            lines.push(Line {
                text: text.to_string(),
                x,
                y,
                w,
                h,
                confidence,
            });
        }
        Ok(lines)
    })
}

// Vision uses normalized lower-left coordinates. Round the edges outwards
// and clip before subtracting so text at a frame boundary stays in bounds.
fn pixel_bounds(rect: NSRect, width: u32, height: u32) -> (u32, u32, u32, u32) {
    let (width, height) = (f64::from(width), f64::from(height));
    let left = (rect.min().x.clamp(0.0, 1.0) * width).floor() as u32;
    let top = ((1.0 - rect.max().y).clamp(0.0, 1.0) * height).floor() as u32;
    let right = (rect.max().x.clamp(0.0, 1.0) * width).ceil() as u32;
    let bottom = ((1.0 - rect.min().y).clamp(0.0, 1.0) * height).ceil() as u32;
    (
        left,
        top,
        right.saturating_sub(left),
        bottom.saturating_sub(top),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{codecs::jpeg::JpegEncoder, GrayImage, Luma};
    use objc2_foundation::{NSPoint, NSSize};

    #[test]
    fn label_cpu_selection_respects_the_devices_advertised_by_vision() {
        // SAFETY: Use a real request, with no image or inference. Check the
        // assigned device rather than relying on cold-start timings or caches.
        autoreleasepool(|_| unsafe {
            let request: Retained<AnyObject> = msg_send![class!(VNRecognizeTextRequest), new];
            let revisions: Retained<AnyObject> =
                msg_send![class!(VNRecognizeTextRequest), supportedRevisions];
            let supports_two: bool = msg_send![&*revisions, containsIndex: 2usize];
            if supports_two {
                let _: () = msg_send![&*request, setRevision: 2usize];
            }
            let revision: usize = msg_send![&*request, revision];
            prefer_label_cpu(&request);
            let after: usize = msg_send![&*request, revision];
            assert_eq!(after, revision);

            if !request
                .class()
                .responds_to(sel!(supportedComputeStageDevicesAndReturnError:))
            {
                let cpu_only: bool = msg_send![&*request, usesCPUOnly];
                assert_eq!(cpu_only, cfg!(target_arch = "aarch64"));
                return;
            }
            let error = std::ptr::null_mut::<*mut NSError>();
            let stages: Option<Retained<StageDevices>> =
                msg_send![&*request, supportedComputeStageDevicesAndReturnError: error];
            let cpu = AnyClass::get(c"MLCPUComputeDevice").unwrap();
            let (keys, choices) = stages.unwrap().to_vecs();
            assert!(!keys.is_empty());
            for (key, devices) in keys.into_iter().zip(choices) {
                let selected: Option<Retained<AnyObject>> =
                    msg_send![&*request, computeDeviceForComputeStage: &*key];
                let supports_cpu = devices.to_vec().iter().any(|d| {
                    let is_cpu: bool = msg_send![&**d, isKindOfClass: cpu];
                    is_cpu
                });
                if cfg!(target_arch = "aarch64") && supports_cpu {
                    let device = selected.expect("missing CPU assignment");
                    let is_cpu: bool = msg_send![&*device, isKindOfClass: cpu];
                    assert!(is_cpu);
                } else {
                    assert!(selected.is_none());
                }
            }
        });
    }

    #[test]
    fn clips_and_rounds_the_flipped_edges() {
        let rect = NSRect::new(NSPoint::new(-0.125, 0.375), NSSize::new(0.5, 0.75));
        assert_eq!(pixel_bounds(rect, 100, 50), (0, 0, 38, 32));
        let rect = NSRect::new(NSPoint::new(0.75, -0.125), NSSize::new(0.5, 0.5));
        assert_eq!(pixel_bounds(rect, 100, 50), (75, 31, 25, 19));
    }

    fn draw(frame: &mut GrayImage, left: u32, top: u32, scale: u32, rows: &[&str]) {
        for y in 0..rows.len() as u32 * scale {
            let row = rows[(y / scale) as usize].as_bytes();
            for x in 0..row.len() as u32 * scale {
                if row[(x / scale) as usize] == b'#' {
                    frame.put_pixel(left + x, top + y, Luma([0]));
                }
            }
        }
    }

    #[test]
    fn vision_reads_synthetic_jpeg() {
        // Draw SAVE and 中国 on opposite sides of the vertical midpoint.
        let mut frame = GrayImage::from_pixel(520, 320, Luma([255]));
        draw(
            &mut frame,
            40,
            32,
            10,
            &[
                ".#####....###...##...##.#######",
                "##...##...###...##...##.##.....",
                "##.......##.##..##...##.##.....",
                "###......##.##..##...##.##.....",
                ".#####..##...##..##.##..######.",
                "....###.#######..##.##..##.....",
                ".....##.##...##..##.##..##.....",
                "##...##.##...##...###...##.....",
                ".#####..##...##....#....#######",
            ],
        );
        draw(
            &mut frame,
            270,
            190,
            8,
            &[
                ".....#.......###########",
                ".....#.......#.........#",
                "###########..#.#######.#",
                "#....#....#..#....#....#",
                "#....#....#..#....#....#",
                "#....#....#..#..#####..#",
                "#....#....#..#....#.#..#",
                "###########..#....#..#.#",
                "#....#....#..#.#######.#",
                ".....#.......#.........#",
                ".....#.......###########",
            ],
        );
        let mut jpeg = Vec::new();
        JpegEncoder::new_with_quality(&mut jpeg, 95)
            .encode_image(&frame)
            .unwrap();
        // Loading models can succeed even when the second request fails.
        for _ in 0..2 {
            let lines = crate::recognize(&jpeg, frame.width(), frame.height()).unwrap();
            for (word, x, y, w, h) in [("SAVE", 40, 32, 310, 90), ("中国", 270, 190, 192, 88)] {
                let line = lines
                    .iter()
                    .find(|line| line.text.eq_ignore_ascii_case(word))
                    .unwrap_or_else(|| panic!("Expected {word}, Vision returned {lines:?}"));
                // Vision may include slightly different padding across OS releases.
                assert!(
                    line.x.abs_diff(x) <= 20 && line.y.abs_diff(y) <= 20,
                    "{line:?}"
                );
                assert!(
                    line.w.abs_diff(w) <= 35 && line.h.abs_diff(h) <= 25,
                    "{line:?}"
                );
                assert!(line.confidence > 0.0 && line.confidence <= 1.0, "{line:?}");
            }
        }
    }
}
