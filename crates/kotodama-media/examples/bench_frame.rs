//! Run with cargo run --release -p kotodama-media --example bench_frame.
use kotodama_media::{encode_jpeg, RawFrame};
use kotodama_proto::Size;
use std::{hint::black_box, time::Instant};

fn main() {
    let mut frame = RawFrame::solid(1920, 1080, [248, 248, 248]);
    for (i, pixel) in frame.rgba.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let (x, y) = (i % 1920, i / 1920);
        if y % 30 < 13 && x % 480 < 360 && x % 9 < 6 {
            pixel[..3].copy_from_slice(&[(x ^ y) as u8, 70, 105]);
        }
    }
    for width in [1280, 960, 1600] {
        let to = Size::new(width, width * 9 / 16);
        let mut scale = Vec::new();
        let mut total = Vec::new();
        for i in 0..105 {
            frame.rgba[0] = i;
            let start = Instant::now();
            let image = black_box(&frame).to_rgb_scaled(to);
            let scaled = start.elapsed().as_micros();
            black_box(encode_jpeg(&image, 70));
            if i >= 5 {
                scale.push(scaled);
                total.push(start.elapsed().as_micros());
            }
        }
        scale.sort();
        total.sort();
        println!(
            "{width} scale p50={}us, scale+jpeg p50={}us p95={}us",
            scale[49], total[49], total[94]
        );
    }
}
