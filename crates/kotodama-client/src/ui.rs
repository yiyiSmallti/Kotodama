//! What the client shows on the screen, and what the user does with it.

use std::sync::{Arc, Mutex};

use kotodama_proto::{Action, MouseButton, Point, Size, StreamGeometry};

use crate::capture::ScreenSource;
use crate::settings::Look;
use crate::watch::Watch;
use crate::UserInput;

/// The question that waits for an answer. The first one that comes counts, whether it was typed
/// or clicked.
#[derive(Default)]
pub struct Pending(Mutex<Option<String>>);

impl Pending {
    pub fn set(&self, id: Option<String>) -> Option<String> {
        std::mem::replace(&mut *self.0.lock().unwrap_or_else(|e| e.into_inner()), id)
    }

    pub fn current(&self) -> Option<String> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn take(&self) -> Option<String> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).take()
    }

    /// Whether this was the question; it is not any more.
    pub fn settle(&self, id: &str) -> bool {
        let mut p = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let hit = p.as_deref() == Some(id);
        if hit {
            *p = None;
        }
        hit
    }
}

/// More than this much text (in Chinese characters) is not shown in full.
const LONG: f32 = 150.0;

/// Asks for an action in few words: the question, no and yes.
pub fn question(a: &Action) -> (String, &'static str, &'static str) {
    match a {
        Action::Click { button, count, .. } => match (button, count) {
            (MouseButton::Left, 2) => ("双击这里？".into(), "不点", "双击"),
            (MouseButton::Left, _) => ("点击这里？".into(), "不点", "点击"),
            (MouseButton::Right, _) => ("右键点击这里？".into(), "不点", "点击"),
            (MouseButton::Middle, _) => ("中键点击这里？".into(), "不点", "点击"),
        },
        Action::Drag { .. } => ("从这里拖走？".into(), "不拖", "拖动"),
        Action::Scroll { .. } => ("滚动这里？".into(), "不滚", "滚动"),
        Action::TypeText { text } => (format!("输入「{}」？", shorten(text)), "不输", "输入"),
        Action::Key { combo, .. } | Action::HoldKey { combo, .. } => {
            (format!("按 {}？", keys(combo)), "不按", "按下")
        }
        _ => ("执行这一步？".into(), "不做", "执行"),
    }
}

/// `ctrl+s` as it stands on the keys.
fn keys(combo: &str) -> String {
    let part = |k: &str| {
        let mut c = k.trim().chars();
        c.next()
            .map(|f| f.to_uppercase().chain(c).collect::<String>())
            .unwrap_or_default()
    };
    combo.split('+').map(part).collect::<Vec<_>>().join("+")
}

fn shorten(text: &str) -> String {
    let (mut out, mut used) = (String::new(), 0.0);
    for c in text.chars() {
        used += if c.is_ascii() { 0.53 } else { 1.0 };
        if used > LONG {
            return format!("{out}…（共 {} 字）", text.chars().count());
        }
        // The keys it presses count as much as the letters.
        out.push(match c {
            '\n' => '⏎',
            '\t' => '⇥',
            c => c,
        });
    }
    out
}

/// A part of the desktop, in pixels.
#[derive(Clone, Copy, Debug)]
pub struct Monitor {
    pub origin: (i32, i32),
    pub size: Size,
}

/// The overlay, ready to be run on the main thread. Builds without one never have it.
#[cfg(feature = "overlay")]
pub use shown::Stage;

#[cfg(not(feature = "overlay"))]
pub enum Stage {}

#[cfg(not(feature = "overlay"))]
impl Stage {
    pub fn open(
        _: Monitor,
        _: &Look,
        _: bool,
    ) -> anyhow::Result<(Self, Option<Box<dyn ScreenSource>>)> {
        anyhow::bail!("this build has no overlay; rebuild with `--features overlay`")
    }
    pub fn start(&self) -> Point {
        match *self {}
    }
    pub fn watch(&self, _: StreamGeometry, _: bool, _: bool) -> Arc<dyn Watch> {
        match *self {}
    }
    pub fn run(self, _: impl FnMut(UserInput)) -> anyhow::Result<()> {
        match self {}
    }
}

#[cfg(feature = "overlay")]
mod shown {
    use anyhow::{Context, Result};
    use kotodama_overlay::scene::{self, Msg, Question, Reply};
    use kotodama_overlay::{Handle, Options, Overlay, Place};
    use kotodama_proto::GatewayMsg;

    use super::*;

    pub struct Stage {
        overlay: Overlay,
        handle: Handle,
    }

    impl Stage {
        /// Opens the overlay over a monitor. Has to be called on the main thread. `force`: even if
        /// the model may then see the overlay instead of what is under it. Where the system does
        /// not leave the overlay out of pictures of the screen by itself, there is also something
        /// that takes them without it.
        pub fn open(
            m: Monitor,
            look: &Look,
            force: bool,
        ) -> Result<(Self, Option<Box<dyn ScreenSource>>)> {
            let place = Place {
                x: m.origin.0,
                y: m.origin.1,
                w: m.size.width,
                h: m.size.height,
            };
            let look = scene::Look {
                line: look.border.clamp(0.0, 3.0),
                calm: look.reduce_motion,
            };
            let (overlay, handle) = Overlay::open(Options {
                place,
                look,
                force,
                mark: crate::hand::OURS,
            })?;
            #[cfg(not(windows))]
            let eye = Some(Box::new(eye::Screen::open(place, &handle)?) as Box<dyn ScreenSource>);
            #[cfg(windows)]
            let eye = None;
            Ok((Self { overlay, handle }, eye))
        }

        /// Where the model's pointer comes from at first.
        pub fn start(&self) -> Point {
            let [x, y] = self.handle.start();
            Point::new(x, y)
        }

        /// What tells the overlay about everything. `own_pointer`: the model has one, which is to
        /// be drawn. `hears`: there is a microphone.
        pub fn watch(&self, g: StreamGeometry, own_pointer: bool, hears: bool) -> Arc<dyn Watch> {
            self.handle.tell(Msg::Mic(hears));
            Arc::new(Ui {
                handle: self.handle.clone(),
                geometry: g,
                own_pointer,
            })
        }

        /// Tells, for as long as anybody asks, where the island takes clicks: x, y, width and
        /// height in pixels.
        pub fn isle(&self) -> impl Fn() -> Option<[i32; 4]> + Send + use<> {
            let handle = self.handle.clone();
            move || handle.caught()
        }

        /// Runs on the main thread until the session has ended.
        pub fn run(self, mut act: impl FnMut(UserInput)) -> Result<()> {
            self.overlay
                .run(|r| {
                    act(match r {
                        Reply::Answer { id, yes } => UserInput::Confirm {
                            action_id: id,
                            approved: yes,
                        },
                        Reply::Listen(on) => UserInput::Listen(on),
                    })
                })
                .context("the overlay is gone")
        }
    }

    struct Ui {
        handle: Handle,
        geometry: StreamGeometry,
        own_pointer: bool,
    }

    impl Ui {
        fn at(&self, p: Point) -> [f32; 2] {
            self.handle.logical([p.x, p.y])
        }
    }

    impl Watch for Ui {
        fn told(&self, m: &GatewayMsg) {
            let msg = match m {
                GatewayMsg::Vad { speaking, .. } => Msg::Hearing(*speaking),
                GatewayMsg::UserTranscript { text, is_final } => Msg::Words {
                    mine: true,
                    text: text.clone(),
                    done: *is_final,
                },
                GatewayMsg::AssistantText { text, is_final } => Msg::Words {
                    mine: false,
                    text: text.clone(),
                    done: *is_final,
                },
                GatewayMsg::ConfirmAction {
                    action_id, action, ..
                } => {
                    let (text, no, yes) = super::question(action);
                    let at = action.points().first().copied();
                    Msg::Ask(Question {
                        id: action_id.clone(),
                        text,
                        no: no.into(),
                        yes: yes.into(),
                        at: at.map(|p| self.at(self.geometry.to_screen(p))),
                    })
                }
                GatewayMsg::TurnDone => Msg::Done { cut: false },
                GatewayMsg::Cancel { .. } => Msg::Done { cut: true },
                GatewayMsg::Escalate { reason, .. } => Msg::Note(reason.clone()),
                GatewayMsg::Error { message } => Msg::Note(message.clone()),
                _ => return,
            };
            self.handle.tell(msg);
        }

        fn sent(&self) {
            self.handle.tell(Msg::Sent);
        }
        fn answered(&self, id: &str) {
            self.handle.tell(Msg::Settled(id.into()));
        }
        fn tripped(&self, _: crate::takeover::Trip) {
            self.handle.tell(Msg::Taken);
        }
        fn spared(&self) {
            self.handle
                .tell(Msg::Note("再按一次 Esc，它就停手。".into()));
        }
        fn ended(&self) {
            self.handle.tell(Msg::Quit);
        }
        fn listening(&self, on: bool) {
            self.handle.tell(Msg::Listening(on));
        }
        fn mic(&self, level: f32) {
            self.handle.mic(level);
        }
        fn voice(&self, level: f32, sounding: bool) {
            self.handle.voice(level, sounding);
        }
        fn working(&self, on: bool) {
            self.handle.tell(Msg::Working(on));
        }
        fn moved(&self, to: Point) {
            if self.own_pointer {
                self.handle.tell(Msg::At(self.at(to)));
            }
        }
        fn pressed(&self, at: Point) {
            self.handle.tell(Msg::Press(self.at(at)));
        }
        fn typed(&self) {
            self.handle.tell(Msg::Key);
        }
        fn make_way(&self, at: Point) -> bool {
            self.handle.make_way([at.x, at.y])
        }
        fn passed(&self) {
            self.handle.passed();
        }
    }

    #[cfg(not(windows))]
    mod eye {
        use kotodama_media::RawFrame;
        use kotodama_overlay::{Eye, Handle, Place};
        use kotodama_proto::Size;

        use super::ScreenSource;

        pub struct Screen {
            eye: Eye,
            size: Size,
        }

        impl Screen {
            pub fn open(place: Place, overlay: &Handle) -> anyhow::Result<Self> {
                Ok(Self {
                    eye: Eye::open(place, overlay.windows())?,
                    size: Size::new(place.w, place.h),
                })
            }
        }

        impl ScreenSource for Screen {
            fn size(&self) -> Size {
                self.size
            }
            fn capture(&mut self) -> anyhow::Result<RawFrame> {
                self.eye.look()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn questions_name_what_will_happen() {
        let ask = |a: Action| {
            let (text, no, yes) = question(&a);
            format!("{text} {no}/{yes}")
        };
        let text = |t: &str| Action::TypeText { text: t.into() };
        assert_eq!(ask(text("sudo ls\n")), "输入「sudo ls⏎」？ 不输/输入");
        assert_eq!(
            ask(Action::Key {
                combo: "ctrl+shift+q".into(),
                repeat: 1
            }),
            "按 Ctrl+Shift+Q？ 不按/按下"
        );
        assert_eq!(
            ask(Action::Click {
                at: Some(Point::new(1, 2)),
                button: MouseButton::Left,
                count: 2,
                modifiers: vec![],
            }),
            "双击这里？ 不点/双击"
        );
        // Whoever answers has to be able to read all of it, within reason.
        let t = "字".repeat(150);
        assert!(question(&text(&t)).0.contains(&t));
        let t = "字".repeat(151);
        let q = question(&text(&t)).0;
        assert!(q.ends_with("…（共 151 字）」？"), "{q}");
    }

    #[test]
    fn the_first_answer_counts() {
        let p = Pending::default();
        p.set(Some("a1".into()));
        assert!(!p.settle("a0"));
        assert!(p.settle("a1"));
        assert!(!p.settle("a1"));
        p.set(Some("a2".into()));
        assert_eq!(p.take(), Some("a2".into()));
        assert_eq!(p.take(), None);
    }
}
