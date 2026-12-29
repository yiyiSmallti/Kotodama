//! Offscreen checks with the same text shaping, bitmap placement and pointer
//! coordinates as the native overlay.

use super::*;
use crate::letters::Letters;
use crate::paint::{self, Bitmap};

#[test]
fn transparent_corners_of_the_idle_island_cannot_open_the_microphone() {
    let world = World {
        size: [301., 200.],
        top: 5.,
        mic: 0.,
        voice: 0.,
        sounding: false,
    };
    for scale in [1., 1.25, 2.] {
        let mut scene = Scene::with_density(Look::default(), scale);
        scene.tell(Msg::Mic(true));
        scene.tell(Msg::Listening(false));
        let mut tick = |t| scene.step(t, &world, &mut |_, _| unreachable!());
        tick(0.);
        let i = tick(1.).picture.isle;
        let corner = [i.x, i.y].map(|v| (v * scale).floor() as i32 - 1);
        let size = [i.w, i.h].map(|v| (v * scale).ceil() as u32 + 3);
        let mut sheet = Bitmap::default();
        let empty = Bitmap::default();
        paint::isle(
            &mut sheet,
            scale,
            corner,
            size,
            &i,
            (&empty, [0; 2]),
            &empty,
        );
        for y in 0..sheet.h {
            for x in 0..sheet.w {
                let at = [0, 1].map(|n| (corner[n] as f32 + [x, y][n] as f32 + 0.5) / scale);
                let alpha = sheet.px[((y * sheet.w + x) * 4 + 3) as usize];
                // Skip antialiasing and the faint outer hairline.
                if !(40..=200).contains(&alpha) {
                    assert_eq!(
                        scene.target(at, &world),
                        (alpha > 200).then_some(Reply::Listen(true)),
                        "{scale}x at {at:?}, alpha {alpha}"
                    );
                }
            }
        }
        let corner = [i.x + 1., i.y + 1.];
        scene.begin(corner, &world);
        assert!(!scene.pressed());
        assert_eq!(scene.release(corner, &world), None);
        assert!(!scene.listening());
    }
}

#[test]
fn approval_hits_match_the_composited_pills_at_each_scale_and_dock() {
    let world = World {
        size: [375., 600.],
        top: 5.,
        mic: 0.,
        voice: 0.,
        sounding: false,
    };
    for scale in [1., 1.25, 2.] {
        let mut letters = Letters::new(scale);
        for dock in [Dock::Left, Dock::Center, Dock::Right] {
            for (text, approve) in [("继续？", false), ("请核对保存位置。\n继续执行？", true)]
            {
                let mut scene = Scene::with_density(Look::default(), scale);
                scene.dock = dock;
                scene.tell(Msg::Ask(Question {
                    id: "save".into(),
                    text: text.into(),
                    no: "否".into(),
                    yes: "允许".into(),
                    at: None,
                }));
                let mut tick = |t| scene.step(t, &world, &mut |body, w| letters.lay(body, w));
                for frame in 0..90 {
                    tick(frame as f64 / 60.);
                }
                let isle = tick(1.5).picture.isle;
                let [left, top] = scene.page_pixels(&world);
                let (mut words, mut sheet) = (Bitmap::default(), Bitmap::default());
                assert!(letters.paint(&mut words, None));
                paint::isle(
                    &mut sheet,
                    scale,
                    [0; 2],
                    [(world.size[0] * scale).ceil() as u32, 160],
                    &isle,
                    (&words, [left, top]),
                    &letters.stop_label,
                );
                let Page { no, yes, .. } = scene.page;
                assert!(yes.x - no.x - no.w >= 6.);
                for (r, answer) in [(no, false), (yes, true)] {
                    assert!(r.w >= 44. && r.h >= 24.);
                    // The unhovered No fill has alpha 0.14. Compare to half
                    // coverage, allowing one alpha level of quantization.
                    let threshold = if answer { 128u8 } else { 18u8 };
                    let mut hits = 0;
                    for y in ((r.y - 1.) * scale).floor() as u32
                        ..((r.y + r.h + 1.) * scale).ceil() as u32
                    {
                        for x in ((r.x - 2.) * scale).floor() as u32
                            ..((r.x + r.w + 2.) * scale).ceil() as u32
                        {
                            let (u, v) = (left as u32 + x, top as u32 + y);
                            let p = [u, v].map(|n| (n as f32 + 0.5) / scale);
                            let i = ((y * words.w + x) * 4) as usize;
                            let alpha = words.px[i + 3];
                            let hit = scene.button(p, &world);
                            if alpha.abs_diff(threshold) > 1 {
                                assert_eq!(
                                    hit,
                                    (alpha >= threshold).then_some(answer),
                                    "{dock:?} {scale}x at {p:?}, alpha {alpha}"
                                );
                            }
                            if hit.is_some() {
                                hits += 1;
                                let red = sheet.px[((v * sheet.w + u) * 4 + 2) as usize];
                                let base = u16::from(paint::INK[0]) * u16::from(255 - alpha) / 255;
                                assert!(red.abs_diff(words.px[i + 2] + base as u8) <= 1);
                            }
                        }
                    }
                    assert!(hits as f32 > 0.8 * r.w * r.h * scale * scale);
                }
                let r = if approve { yes } else { no };
                let p = [
                    left as f32 / scale + r.x + r.w / 2.,
                    top as f32 / scale + r.y + r.h / 2.,
                ];
                scene.begin(p, &world);
                assert_eq!(
                    scene.release(p, &world),
                    Some(Reply::Answer {
                        id: "save".into(),
                        yes: approve
                    })
                );
            }
        }
    }
}

#[test]
fn successive_actions_and_wait_times_keep_the_stop_target_stationary() {
    let world = World {
        size: [1920., 1080.],
        top: 30.,
        mic: 0.,
        voice: 0.,
        sounding: false,
    };
    for scale in [1., 1.25, 2.] {
        let mut letters = Letters::new(scale);
        for mic in [false, true] {
            let mut scene = Scene::with_density(Look::default(), scale);
            scene.tell(Msg::Mic(mic));
            scene.tell(Msg::Sent);
            let mut stops = Vec::new();
            for tick in 0..1440 {
                match tick {
                    360 | 840 | 1080 => {
                        scene.tell(Msg::Working(true));
                        scene.tell(Msg::Step {
                            id: tick.to_string(),
                            label: match tick {
                                360 => "打开应用",
                                840 => "点击",
                                _ => "⌘ L",
                            },
                            rehearsal: false,
                        });
                    }
                    396 | 876 | 1116 => {
                        scene.tell(Msg::StepResult {
                            id: (tick - 36).to_string(),
                            status: ActionStatus::Done,
                        });
                        scene.tell(Msg::Working(false));
                    }
                    _ => {}
                }
                let shot = scene.step(tick as f64 / 120., &world, &mut |body, w| {
                    letters.lay(body, w)
                });
                if tick >= 120 {
                    let isle = shot.picture.isle;
                    let b = isle.stop.unwrap();
                    assert!(shot.clickable);
                    assert_eq!(isle.mic.is_some(), mic);
                    stops.push(b.x as i32);
                }
            }
            let range = stops.iter().max().unwrap() - stops.iter().min().unwrap();
            let moves = stops.windows(2).filter(|p| p[0] != p[1]).count();
            eprintln!("{scale}x mic={mic}: stop moves {moves}, range {range} pt");
            assert_eq!(range, 0);
        }
    }
}
