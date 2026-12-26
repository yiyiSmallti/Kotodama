//! Offscreen contact sheet using the same layout, input and paint code as
//! the live overlay. Set KOTODAMA_OVERLAY_PREVIEW to a JPEG path to inspect it.

use kotodama_media::{encode_jpeg, RawFrame};
use kotodama_proto::{Annotation, AnnotationKind as Kind, Point};

use crate::letters::Letters;
use crate::paint::{self, Bitmap};
use crate::scene::{Dock, Look, Msg, Question, Reply, Scene, World};

const W: u32 = 1440;
const H: u32 = 292;
const SCALE: f32 = 2.0;

#[test]
fn render_fixture() {
    let mut scene = Scene::new(Look {
        calm: true,
        ..Look::default()
    });
    scene.tell(Msg::Mic(true));
    // Leave this enabled across the three frames. Only the spoken caption
    // should change colour, never the notes, approval or pause notice.
    scene.tell(Msg::CaptionStyle {
        text_color: Some([255, 221, 153]),
        background: Some([20, 43, 72]),
    });
    let world = World {
        size: [W as f32 / SCALE, H as f32 / SCALE],
        top: 10.0,
        mic: 0.0,
        voice: 0.0,
        sounding: false,
    };
    let mut letters = Letters::new(SCALE);
    let mut film = RawFrame::solid(W, H * 2 + 100, [227, 233, 243]);
    let mut sheet = Bitmap::default();
    let mut words = Bitmap::default();
    let mut now = 0.0;
    for (row, dock, x) in [
        (0, Dock::Left, 12.0),
        (1, Dock::Center, 360.0),
        (2, Dock::Right, 710.0),
    ] {
        let before = scene.isle(&world);
        scene.begin([before.x + before.w / 2.0, 20.0], &world);
        scene.drag([x, 20.0]);
        assert_eq!(scene.release([x, 20.0], &world), Some(Reply::Dock(dock)));
        scene.tell(Msg::Annotation(Annotation::default()));
        let mut add = |kind, points: &[[i32; 2]], color: &str, text: &str| {
            scene.tell(Msg::Annotation(Annotation {
                kind,
                color: color.into(),
                text: text.into(),
                points: points
                    .iter()
                    .map(|&[x, y]| Point::new(x * 2, y * 2))
                    .collect(),
                ..Default::default()
            }));
        };
        match row {
            0 => {
                add(Kind::Point, &[[50, 90]], "", "");
                add(Kind::Arrow, &[[86, 90], [203, 90]], "#F57735", "");
                add(Kind::Circle, &[[219, 62], [359, 118]], "#F57735", "");
                add(
                    Kind::Note,
                    &[[695, 113]],
                    "#337EDD",
                    "先确认收件人，再点击发送。",
                );
                scene.tell(Msg::Words {
                    mine: false,
                    text: "请检查标记的位置".into(),
                    done: true,
                });
            }
            1 => {
                add(Kind::Highlight, &[[46, 69], [233, 115]], "#F7BC54", "");
                add(
                    Kind::Draw,
                    &[[289, 94], [314, 81], [358, 103], [399, 78], [427, 90]],
                    "#65DBB3",
                    "",
                );
                add(
                    Kind::Note,
                    &[[695, 113]],
                    "#65DBB3",
                    "核对内容\nReview before sending",
                );
                scene.tell(Msg::Ask(Question {
                    id: "send".into(),
                    text: "这一步可能会发送消息或邮件。点击这里？".into(),
                    no: "不点".into(),
                    yes: "点击".into(),
                    at: None,
                }));
            }
            _ => scene.tell(Msg::BudgetPaused(true)),
        }
        let mut tick = || {
            now += 0.05;
            scene.step(now, &world, &mut |body, w| letters.lay(body, w))
        };
        for _ in 0..19 {
            tick();
        }
        let isle = tick().picture.isle;
        assert_eq!(isle.x, dock.left(world.size[0], isle.w, None));
        assert_eq!(isle.caption.text_color.is_some(), row == 0);
        assert_eq!(isle.caption.background.is_some(), row == 0);
        let mut frame = Bitmap::default();
        frame.clear(W, H);
        let bg = if row == 1 {
            [49, 37, 29, 255]
        } else {
            [243, 233, 227, 255]
        };
        for pixel in frame.px.as_chunks_mut::<4>().0 {
            *pixel = bg;
        }
        let mut composite = |b: &Bitmap, [x, y]: [i32; 2]| {
            assert!(x >= 0 && y >= 0 && x as u32 + b.w <= W && y as u32 + b.h <= H);
            for (i, pixel) in b.px.as_chunks::<4>().0.iter().enumerate() {
                if pixel[3] != 0 {
                    frame.over(
                        x as u32 + i as u32 % b.w,
                        y as u32 + i as u32 / b.w,
                        pixel,
                        1.0,
                    );
                }
            }
        };
        let origin = scene
            .annotations
            .paint(&mut sheet, &mut letters, [W, H], SCALE);
        assert_eq!(origin.is_some(), row != 2);
        if let Some(at) = origin {
            composite(&sheet, at);
        }
        assert!(letters.paint(&mut words, None));
        let at = scene.page_at(&world).map(|v| (v * SCALE).round() as i32);
        paint::isle(&mut sheet, SCALE, [0, 0], [W, H], &isle, &words, at);
        composite(&sheet, [0, 0]);
        let from = (row * W * H * 4) as usize;
        for (dst, &[b, g, r, a]) in film.rgba[from..]
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(frame.px.as_chunks::<4>().0)
        {
            *dst = [r, g, b, a];
        }
    }
    if let Some(path) = std::env::var_os("KOTODAMA_OVERLAY_PREVIEW") {
        let jpeg = encode_jpeg(&film.to_rgb_scaled(film.size()), 97);
        std::fs::write(path, jpeg).unwrap();
    }
}
