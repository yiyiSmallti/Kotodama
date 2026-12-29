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

fn composite(frame: &mut Bitmap, b: &Bitmap, [x, y]: [i32; 2]) {
    assert!(x >= 0 && y >= 0 && x as u32 + b.w <= frame.w && y as u32 + b.h <= frame.h);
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
}

#[test]
fn render_step_sequence() {
    use kotodama_proto::ActionStatus;
    const WIDTH: u32 = 960;
    const ROW: u32 = 164;
    let mut scene = Scene::with_density(Look::default(), SCALE);
    let world = World {
        size: [WIDTH as f32 / SCALE, ROW as f32 / SCALE],
        top: 19.0,
        mic: 0.0,
        voice: 0.0,
        sounding: false,
    };
    let mut letters = Letters::new(SCALE);
    let mut film = RawFrame::solid(WIDTH, ROW * 3, [237, 241, 247]);
    let (mut layer, mut words, mut frame) =
        (Bitmap::default(), Bitmap::default(), Bitmap::default());
    let mut now = 0.0;
    scene.tell(Msg::Sent);
    scene.tell(Msg::Working(true));
    scene.tell(Msg::Step {
        id: "1".into(),
        label: "点击",
        rehearsal: false,
    });
    scene.tell(Msg::At([42.0, 37.0]));
    scene.tell(Msg::Press([42.0, 37.0]));
    for (row, ticks) in [30, 490, 60].into_iter().enumerate() {
        if row == 1 {
            scene.tell(Msg::StepResult {
                id: "1".into(),
                status: ActionStatus::Done,
            });
            scene.tell(Msg::Working(false));
        } else if row == 2 {
            scene.tell(Msg::Working(true));
            scene.tell(Msg::Step {
                id: "2".into(),
                label: "⌘ 空格",
                rehearsal: false,
            });
            scene.tell(Msg::StepResult {
                id: "2".into(),
                status: ActionStatus::Stale,
            });
            scene.tell(Msg::Working(false));
        }
        let mut tick = || {
            now += 1.0 / 60.0;
            scene.step(now, &world, &mut |b, w| letters.lay(b, w))
        };
        for _ in 1..ticks {
            tick();
        }
        let pic = tick().picture;
        assert!(pic.isle.stop.is_some());
        assert_eq!(pic.mark.is_some(), row == 0);
        frame.clear(WIDTH, ROW);
        frame.px.as_chunks_mut::<4>().0.fill(if row == 1 {
            [49, 37, 29, 255]
        } else {
            [247, 241, 237, 255]
        });
        letters.paint(&mut words, None);
        paint::isle(
            &mut layer,
            SCALE,
            [0, 0],
            [WIDTH, ROW],
            &pic.isle,
            (&words, scene.page_pixels(&world)),
            &letters.stop_label,
        );
        composite(&mut frame, &layer, [0, 0]);
        if let Some(mark) = pic.mark {
            paint::mark(&mut layer, SCALE, &mark);
            composite(
                &mut frame,
                &layer,
                mark.at.map(|v| (v * SCALE) as i32 - layer.w as i32 / 2),
            );
        }
        let tip = pic.tip.unwrap();
        let [x, y] = tip.at.map(|v| (v * SCALE) as i32);
        let [dx, dy] = paint::tip(&mut layer, SCALE, &tip);
        composite(&mut frame, &layer, [x - dx, y - dy]);
        for (dst, &[b, g, r, a]) in film.rgba[row * (WIDTH * ROW * 4) as usize..]
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(frame.px.as_chunks::<4>().0)
        {
            *dst = [r, g, b, a];
        }
    }
    if let Some(path) = std::env::var_os("KOTODAMA_STEP_PREVIEW") {
        std::fs::write(path, encode_jpeg(&film.to_rgb_scaled(film.size()), 97)).unwrap();
    }
}

/// Real font layout and paint, without opening a window or reading the screen.
#[test]
fn render_stop_sequence() {
    const WIDTH: u32 = 1080;
    const ROW: u32 = 136;
    let mut scene = Scene::with_density(Look::default(), SCALE);
    let mut world = World {
        size: [WIDTH as f32 / SCALE, ROW as f32 / SCALE],
        top: 14.0,
        mic: 0.0,
        voice: 0.0,
        sounding: false,
    };
    let mut letters = Letters::new(SCALE);
    let mut film = RawFrame::solid(WIDTH, ROW * 7, [227, 233, 243]);
    let (mut sheet, mut words) = (Bitmap::default(), Bitmap::default());
    let mut now = 0.0;
    for row in 0..7 {
        match row {
            0 => scene.tell(Msg::Sent),
            1 => scene.tell(Msg::Working(true)),
            2 => {
                world.sounding = true;
                world.voice = 0.6;
                scene.tell(Msg::Words {
                    mine: false,
                    text: "我会先核对表格中的金额和日期，再把确认无误的内容填入申请表。".into(),
                    done: false,
                });
            }
            3 => {
                world.sounding = false;
                world.voice = 0.0;
                scene.tell(Msg::Ask(Question {
                    id: "fill".into(),
                    text: "将核对后的金额填入申请表？".into(),
                    no: "取消".into(),
                    yes: "允许".into(),
                    at: None,
                }));
            }
            4 => {
                scene.tell(Msg::Settled("fill".into()));
                scene.tell(Msg::CaptionStyle {
                    text_color: Some([255, 221, 153]),
                    background: Some([20, 43, 72]),
                });
                scene.tell(Msg::Words {
                    mine: false,
                    text: "正在核对本月的报销明细。".into(),
                    done: false,
                });
            }
            5 => {
                scene.tell(Msg::Working(false));
                scene.tell(Msg::Done { cut: true });
            }
            _ => {}
        }
        let mut tick = || {
            now += 1.0 / 60.0;
            scene.step(now, &world, &mut |b, w| letters.lay(b, w))
        };
        for _ in 1..if row == 6 { 108 } else { 60 } {
            tick();
        }
        let shot = tick();
        let i = shot.picture.isle;
        assert!(shot.clickable);
        assert_eq!(i.stop.is_some(), matches!(row, 0..=2 | 4));
        letters.paint(&mut words, None);
        let at = scene.page_pixels(&world);
        paint::isle(
            &mut sheet,
            SCALE,
            [0, 0],
            [WIDTH, ROW],
            &i,
            (&words, at),
            &letters.stop_label,
        );
        if let Some(b) = i.stop {
            // The entire pill, including its square and shaped label, must
            // survive the voice glow and a custom subtitle colour.
            let pixel = |x: u32, y: u32| {
                let x = (b.x * SCALE) as u32 + x;
                let y = (b.y * SCALE) as u32 + y;
                let j = ((y * WIDTH + x) * 4) as usize;
                &sheet.px[j..j + 4]
            };
            assert_eq!(pixel(8, 22), [140, 149, 255, 255]);
            assert_eq!(pixel(28, 22), [15, 12, 11, 255]);
            assert!((12..32).any(|y| (46..96).any(|x| pixel(x, y)[2] < 100)));
            if row == 4 {
                let p = [b.x + b.w / 2.0, b.y + b.h / 2.0];
                scene.begin(p, &world);
                assert_eq!(scene.release(p, &world), Some(Reply::Stop));
            }
        }
        for (dst, &[b, g, r, a]) in film.rgba[(row * WIDTH * ROW * 4) as usize..]
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(sheet.px.as_chunks::<4>().0)
        {
            for (d, src) in dst.iter_mut().zip([r, g, b]) {
                *d = src.saturating_add((u16::from(*d) * u16::from(255 - a) / 255) as u8);
            }
        }
    }
    if let Some(path) = std::env::var_os("KOTODAMA_STOP_PREVIEW") {
        let jpeg = encode_jpeg(&film.to_rgb_scaled(film.size()), 97);
        std::fs::write(path, jpeg).unwrap();
    }
}

#[test]
fn render_fixture() {
    let mut scene = Scene::with_density(
        Look {
            calm: true,
            ..Look::default()
        },
        SCALE,
    );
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
        let origin = scene
            .annotations
            .paint(&mut sheet, &mut letters, [W, H], SCALE);
        assert_eq!(origin.is_some(), row != 2);
        if let Some(at) = origin {
            composite(&mut frame, &sheet, at);
        }
        assert!(letters.paint(&mut words, None));
        let at = scene.page_pixels(&world);
        paint::isle(
            &mut sheet,
            SCALE,
            [0, 0],
            [W, H],
            &isle,
            (&words, at),
            &letters.stop_label,
        );
        composite(&mut frame, &sheet, [0, 0]);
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
