//! Windows.Media.Ocr uses only the recognition languages installed on this PC.

use super::Line;
use std::thread;
use windows::{
    core::Result as WinResult,
    Graphics::Imaging::{
        BitmapAlphaMode, BitmapDecoder, BitmapPixelFormat, BitmapTransform, ColorManagementMode,
        ExifOrientationMode, SoftwareBitmap,
    },
    Media::Ocr::{OcrEngine, OcrResult},
    Storage::Streams::{DataWriter, InMemoryRandomAccessStream},
    Win32::{
        Foundation::E_INVALIDARG,
        System::WinRT::{RoInitialize, RoUninitialize, RO_INIT_MULTITHREADED},
    },
};

pub(super) fn recognize(jpeg: &[u8], width: u32, height: u32) -> Result<Vec<Line>, &'static str> {
    // Blocking WinRT waits need an MTA, even when the caller owns a UI apartment.
    thread::scope(|scope| {
        thread::Builder::new()
            .spawn_scoped(scope, || recognize_mta(jpeg, width, height))
            .map_err(|_| "无法启动 Windows 文字识别线程。")?
            .join()
            .map_err(|_| "Windows 文字识别线程异常退出。")?
    })
}

fn recognize_mta(jpeg: &[u8], width: u32, height: u32) -> Result<Vec<Line>, &'static str> {
    struct Apartment;
    impl Drop for Apartment {
        fn drop(&mut self) {
            // SAFETY: balances successful initialization on this same thread, after
            // all of the frame's WinRT objects have been released.
            unsafe { RoUninitialize() }
        }
    }
    // SAFETY: this worker is a fresh thread and owns its apartment until return.
    unsafe { RoInitialize(RO_INIT_MULTITHREADED) }.map_err(|_| "无法初始化 Windows 运行时。")?;
    let _apartment = Apartment;
    let engine = engine()?;
    let limit = OcrEngine::MaxImageDimension()
        .ok()
        .filter(|&n| n > 0)
        .ok_or("无法获取 Windows 文字识别支持的画面尺寸。")?;
    let size = fit(width, height, limit);
    let bitmap = decode(jpeg, (width, height), size).map_err(|_| "Windows 无法解码当前画面。")?;
    let result = engine
        .RecognizeAsync(&bitmap)
        .and_then(|operation| operation.join())
        .map_err(|_| "Windows 文字识别失败，请检查系统的文字识别语言包。")?;
    read_lines(&result, (width, height), size).map_err(|_| "无法读取 Windows 文字识别结果。")
}

fn engine() -> Result<OcrEngine, &'static str> {
    if let Ok(engine) = OcrEngine::TryCreateFromUserProfileLanguages() {
        return Ok(engine);
    }
    // The profile can contain only languages without an installed OCR pack.
    const UNAVAILABLE: &str = "无法读取 Windows 文字识别语言列表。";
    let languages = OcrEngine::AvailableRecognizerLanguages().map_err(|_| UNAVAILABLE)?;
    let count = languages.Size().map_err(|_| UNAVAILABLE)?;
    if count == 0 {
        return Err("请在 Windows 语言设置中安装所需语言的文字识别功能。");
    }
    for i in 0..count {
        if let Ok(engine) = languages
            .GetAt(i)
            .and_then(|lang| OcrEngine::TryCreateFromLanguage(&lang))
        {
            return Ok(engine);
        }
    }
    Err("无法启动 Windows 文字识别，请检查已安装的文字识别语言包。")
}

fn fit(width: u32, height: u32, limit: u32) -> (u32, u32) {
    let longest = width.max(height);
    if longest <= limit {
        return (width, height);
    }
    let scale = |n: u32| ((n as f64 * limit as f64 / longest as f64).round() as u32).max(1);
    (scale(width), scale(height))
}

fn decode(jpeg: &[u8], frame: (u32, u32), size: (u32, u32)) -> WinResult<SoftwareBitmap> {
    let writer = DataWriter::new()?;
    writer.WriteBytes(jpeg)?;
    let stream = InMemoryRandomAccessStream::new()?;
    if stream.WriteAsync(&writer.DetachBuffer()?)?.join()? as usize != jpeg.len() {
        return Err(E_INVALIDARG.into());
    }
    stream.Seek(0)?;
    let decoder =
        BitmapDecoder::CreateWithIdAsync(BitmapDecoder::JpegDecoderId()?, &stream)?.join()?;
    if (decoder.PixelWidth()?, decoder.PixelHeight()?) != frame {
        return Err(E_INVALIDARG.into());
    }
    let transform = BitmapTransform::new()?;
    if size != frame {
        transform.SetScaledWidth(size.0)?;
        transform.SetScaledHeight(size.1)?;
    }
    decoder
        .GetSoftwareBitmapTransformedAsync(
            BitmapPixelFormat::Gray8,
            BitmapAlphaMode::Ignore,
            &transform,
            ExifOrientationMode::IgnoreExifOrientation,
            ColorManagementMode::DoNotColorManage,
        )?
        .join()
}

fn read_lines(result: &OcrResult, frame: (u32, u32), size: (u32, u32)) -> WinResult<Vec<Line>> {
    let lines = result.Lines()?;
    let mut out = Vec::new();
    // Index explicitly so a failed COM collection read propagates to the caller.
    for i in 0..lines.Size()? {
        let line = lines.GetAt(i)?;
        let words = line.Words()?;
        let mut bounds = (frame.0, frame.1, 0, 0);
        for j in 0..words.Size()? {
            let r = words.GetAt(j)?.BoundingRect()?;
            include_word(&mut bounds, [r.X, r.Y, r.Width, r.Height], frame, size);
        }
        let (x, y, right, bottom) = bounds;
        if right > x && bottom > y {
            out.push(Line {
                text: line.Text()?.to_string_lossy(),
                x,
                y,
                w: right - x,
                h: bottom - y,
                confidence: 1.0,
            });
        }
    }
    Ok(out)
}

// WinRT gives word rectangles in top-left bitmap pixels. Round outwards and
// clip each word before taking the union so off-screen words cannot widen it.
fn include_word(
    bounds: &mut (u32, u32, u32, u32),
    [x, y, w, h]: [f32; 4],
    frame: (u32, u32),
    size: (u32, u32),
) {
    if ![x, y, w, h].iter().all(|v| v.is_finite()) || w <= 0.0 || h <= 0.0 {
        return;
    }
    let sx = frame.0 as f64 / size.0 as f64;
    let sy = frame.1 as f64 / size.1 as f64;
    let left = (x as f64 * sx).floor() as u32;
    let top = (y as f64 * sy).floor() as u32;
    let right = (((x as f64 + w as f64) * sx).ceil() as u32).min(frame.0);
    let bottom = (((y as f64 + h as f64) * sy).ceil() as u32).min(frame.1);
    if right > left && bottom > top {
        bounds.0 = bounds.0.min(left);
        bounds.1 = bounds.1.min(top);
        bounds.2 = bounds.2.max(right);
        bounds.3 = bounds.3.max(bottom);
    }
}

#[cfg(test)]
mod tests {
    use super::{fit, include_word};

    #[test]
    fn fits_the_engine_limit_without_upscaling_or_losing_a_dimension() {
        assert_eq!(fit(800, 600, 4096), (800, 600));
        assert_eq!(fit(5120, 2880, 4096), (4096, 2304));
        assert_eq!(fit(1, 8192, 1024), (1, 1024));
    }

    #[test]
    fn maps_each_axis_back_to_frame_pixels_and_unions_words() {
        let frame = (200, 101);
        let size = fit(200, 101, 100);
        assert_eq!(size, (100, 51));
        let mut bounds = (200, 101, 0, 0);
        include_word(&mut bounds, [4.25, 5.0, 7.0, 5.0], frame, size);
        assert_eq!(bounds, (8, 9, 23, 20));
        include_word(&mut bounds, [95.5, 4.0, 8.0, 7.0], frame, size);
        assert_eq!(bounds, (8, 7, 200, 22));
    }

    #[test]
    fn clips_partial_words_and_ignores_invalid_or_invisible_ones() {
        let frame = (100, 50);
        let mut bounds = (100, 50, 0, 0);
        for word in [
            [-2.0, 45.0, 10.0, 9.0],
            [f32::NAN, 1.0, 10.0, 4.0],
            [10.0, 1.0, 0.0, 4.0],
            [110.0, 1.0, 8.0, 4.0],
        ] {
            include_word(&mut bounds, word, frame, frame);
        }
        assert_eq!(bounds, (0, 45, 8, 50));
    }
}
