//! What the client shows on the screen, and what the user does with it.

use std::sync::{Arc, Mutex};

use kotodama_proto::{Action, MouseButton, Point, Size, StreamGeometry};

use crate::capture::ScreenSource;
use crate::settings::Look;
use crate::watch::Watch;
use crate::UserInput;

#[cfg(any(test, feature = "overlay"))]
fn handoff_note(
    status: kotodama_proto::ActionStatus,
    reason: Option<&str>,
) -> Option<&'static str> {
    use crate::takeover::{PARTIAL_INPUT, USER_INPUT};
    use kotodama_proto::ActionStatus;
    match (status, reason) {
        (ActionStatus::Stale, Some(USER_INPUT)) => Some("已跳过原动作，正在重新看画面。"),
        (ActionStatus::Cancelled, Some(PARTIAL_INPUT)) => {
            Some("已停手，刚才的操作可能只完成了一部分，请先检查。")
        }
        _ => None,
    }
}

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

/// The gateway's fixed semantic reasons describe possible consequences.
/// Never interpolate a free-form reason or a sensitive key/text payload.
pub fn review_question(a: &Action, reason: &str) -> (String, &'static str, &'static str) {
    let reason = reason.trim();
    // A declarative text rule can take precedence over the semantic check.
    let sensitive = |s: &str| {
        let lower = s.to_ascii_lowercase();
        [
            "sensitive",
            "credentials",
            "password",
            "passwd",
            "验证码",
            "密码",
            "密钥",
            "api_key",
            "api key",
            "token=",
            "secret=",
            "bearer ",
            "private key-----",
        ]
        .iter()
        .any(|term| lower.contains(term))
    };
    if sensitive(reason)
        || matches!(a, Action::TypeText { text } | Action::EditDocument {text, ..} if sensitive(text))
    {
        return (
            "这一步可能会输入密码或其他敏感信息，是否允许？".into(),
            "取消",
            "允许",
        );
    }
    let effect = match reason {
        "verify local text target" => {
            return (
                "请核对识别到的文字位置，确定点击这里？".into(),
                "取消",
                "点击",
            )
        }
        "may send a message or email" => "发送消息或邮件",
        "may share or publish data" => "共享或公开数据",
        "may permanently delete data" => "永久删除数据",
        "may make a payment or place an order" => "付款或下单",
        "may submit a form" => "提交表单",
        _ => return question(a),
    };
    let (text, no, yes) = question(a);
    (format!("这一步可能会{effect}。{text}"), no, yes)
}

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
        Action::EditDocument { text, .. } => (
            format!("修改当前文稿，写入「{}」？", shorten(text)),
            "取消",
            "修改",
        ),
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
    pub fn watch(&self, _: StreamGeometry, _: bool, _: bool, _: bool) -> Arc<dyn Watch> {
        match *self {}
    }
    pub fn run(self, _: impl FnMut(UserInput)) -> anyhow::Result<()> {
        match self {}
    }
    pub fn run_with_dock(
        self,
        _: impl FnMut(UserInput),
        _: impl FnMut(&'static str),
    ) -> anyhow::Result<()> {
        match self {}
    }
    pub fn run_with_layout(
        self,
        _: impl FnMut(UserInput),
        _: impl FnMut(&'static str),
        _: impl FnMut(u32),
    ) -> anyhow::Result<()> {
        match self {}
    }
}

#[cfg(feature = "overlay")]
mod shown {
    use anyhow::{Context, Result};
    use kotodama_overlay::scene::{self, Msg, Question, Reply};
    use kotodama_overlay::{Handle, Options, Overlay, Place};
    use kotodama_proto::{Annotation, GatewayMsg};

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
        pub fn watch(
            &self,
            g: StreamGeometry,
            own_pointer: bool,
            hears: bool,
            live: bool,
        ) -> Arc<dyn Watch> {
            self.handle.tell(Msg::Mic(hears));
            Arc::new(Ui {
                handle: self.handle.clone(),
                geometry: g,
                own_pointer,
                live,
            })
        }

        /// Tells, for as long as anybody asks, where the island takes clicks: x, y, width and
        /// height in pixels.
        pub fn isle(&self) -> impl Fn() -> Option<[i32; 4]> + Send + use<> {
            let handle = self.handle.clone();
            move || handle.caught()
        }

        /// Runs on the main thread until the session has ended.
        pub fn run(self, act: impl FnMut(UserInput)) -> Result<()> {
            self.run_with_dock(act, |_| {})
        }

        /// As in `run`, with a separate notification for positioning quick entry.
        /// The island starts at "center". Reports "left", "center" or "right"
        /// only when a completed drag changes its dock.
        pub fn run_with_dock(
            self,
            act: impl FnMut(UserInput),
            on_dock: impl FnMut(&'static str),
        ) -> Result<()> {
            self.run_with_layout(act, on_dock, |_| {})
        }

        /// Reports the island's layout separately from user commands.
        pub fn run_with_layout(
            self,
            mut act: impl FnMut(UserInput),
            mut on_dock: impl FnMut(&'static str),
            height: impl FnMut(u32),
        ) -> Result<()> {
            self.overlay
                .run_with_height(|r| dispatch(r, &mut act, &mut on_dock), height)
                .context("the overlay is gone")
        }
    }

    fn dispatch(r: Reply, act: &mut dyn FnMut(UserInput), on_dock: &mut dyn FnMut(&'static str)) {
        match r {
            Reply::Answer { id, yes } => act(UserInput::Confirm {
                action_id: id,
                approved: yes,
            }),
            Reply::Stop => act(UserInput::Stop),
            Reply::Listen(on) => act(UserInput::Listen(on)),
            Reply::Dock(dock) => on_dock(dock.as_str()),
        }
    }

    #[test]
    fn island_stop_does_not_mute_or_reposition() {
        let mut inputs = Vec::new();
        dispatch(Reply::Stop, &mut |i| inputs.push(i), &mut |_| {
            panic!("unexpected dock")
        });
        assert_eq!(inputs, [UserInput::Stop]);
    }

    struct Ui {
        handle: Handle,
        geometry: StreamGeometry,
        own_pointer: bool,
        live: bool,
    }

    impl Ui {
        fn at(&self, p: Point) -> [f32; 2] {
            self.handle.logical([p.x, p.y])
        }
    }

    fn guidance(geometry: StreamGeometry, annotation: &Annotation) -> Option<Msg> {
        // Validate first. Clamping bad input to an edge would indicate a
        // different target. The drawing sheet itself uses physical pixels.
        annotation.validate(geometry.stream).ok()?;
        if geometry.screen.width == 0 || geometry.screen.height == 0 {
            return None;
        }
        let mut mark = annotation.clone();
        for point in &mut mark.points {
            *point = geometry.to_screen(*point);
        }
        Some(Msg::Annotation(mark))
    }

    impl Watch for Ui {
        fn acting(&self, id: &str, action: &Action) {
            self.handle.tell(Msg::Step {
                id: id.to_owned(),
                label: kotodama_proto::app::step_label(action),
                rehearsal: !self.live,
            });
        }

        fn yielding(&self) {
            self.handle
                .tell(Msg::Note("你先操作，停下来后我会重新看画面。".into()));
        }

        fn result(&self, r: &kotodama_proto::ActionResult) {
            self.handle.tell(Msg::StepResult {
                id: r.action_id.clone(),
                status: r.status,
            });
            if let Some(note) = super::handoff_note(r.status, r.error.as_deref()) {
                self.handle.tell(Msg::Note(note.into()));
            }
        }

        fn told(&self, m: &GatewayMsg) {
            let msg = match m {
                GatewayMsg::CaptionStyle {
                    text_color,
                    background,
                } => Msg::CaptionStyle {
                    text_color: *text_color,
                    background: *background,
                },
                GatewayMsg::BudgetNotice { tokens, percent } => Msg::BudgetNotice {
                    tokens: *tokens,
                    percent: *percent,
                },
                GatewayMsg::Usage { paused, .. } => Msg::BudgetPaused(*paused),
                GatewayMsg::Annotation { annotation } => {
                    if let Some(msg) = guidance(self.geometry, annotation) {
                        self.handle.tell(msg);
                    }
                    return;
                }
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
                    action_id,
                    action,
                    reason,
                } => {
                    let (text, no, yes) = super::review_question(action, reason);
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
                GatewayMsg::Error { message, .. } => Msg::Note(
                    kotodama_proto::direct_pause_summary(message)
                        .unwrap_or(message)
                        .to_owned(),
                ),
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
        fn microphone(&self, available: bool, on: bool) {
            self.handle.tell(Msg::Mic(available));
            if available && !on {
                self.listening(false);
            }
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

    #[test]
    fn annotations_use_stream_pixels_and_preserve_identity() {
        let g = StreamGeometry::new(Size::new(3000, 1800), Size::new(1200, 720));
        let mut a = Annotation {
            kind: kotodama_proto::AnnotationKind::Draw,
            points: vec![
                Point::new(0, 1),
                Point::new(499, 300),
                Point::new(1199, 719),
            ],
            id: "guide".into(),
            color: "#1aB7EF".into(),
            ttl_ms: 1357,
            ..Default::default()
        };
        let mut expected = a.clone();
        expected.points = vec![
            Point::new(0, 3),
            Point::new(1248, 750),
            Point::new(2998, 1798),
        ];
        assert_eq!(guidance(g, &a), Some(Msg::Annotation(expected)));
        a.points[1].x = 1200;
        assert_eq!(guidance(g, &a), None);
        let clear = Annotation {
            id: a.id,
            ..Default::default()
        };
        assert_eq!(guidance(g, &clear), Some(Msg::Annotation(clear)));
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
    fn only_local_handoffs_get_collaboration_notes() {
        use crate::takeover::{PARTIAL_INPUT, USER_INPUT};
        use kotodama_proto::ActionStatus::{Cancelled, Stale};
        assert!(handoff_note(Stale, Some(USER_INPUT))
            .unwrap()
            .contains("跳过"));
        assert!(handoff_note(Cancelled, Some(PARTIAL_INPUT))
            .unwrap()
            .contains("检查"));
        assert_eq!(handoff_note(Cancelled, Some(USER_INPUT)), None);
        assert_eq!(handoff_note(Stale, Some("screen changed")), None);
        assert_eq!(handoff_note(Cancelled, None), None);
    }

    #[test]
    fn review_names_the_effect_and_keeps_the_original_action() {
        let click = Action::Click {
            at: Some(Point::new(7, 8)),
            button: MouseButton::Left,
            count: 1,
            modifiers: vec![],
        };
        for (reason, effect) in [
            ("may send a message or email", "发送消息或邮件"),
            ("may share or publish data", "共享或公开数据"),
            ("may permanently delete data", "永久删除数据"),
            ("may make a payment or place an order", "付款或下单"),
            ("may submit a form", "提交表单"),
        ] {
            let (prompt, no, yes) = review_question(&click, reason);
            assert!(prompt.contains(effect) && prompt.ends_with("点击这里？"));
            assert!(!prompt.contains(reason));
            assert_eq!((no, yes), ("不点", "点击"));
        }
        let text = Action::TypeText { text: "字".into() };
        assert_eq!(review_question(&text, "先问"), question(&text));
    }

    #[test]
    fn sensitive_prompts_omit_text_and_individual_keys() {
        let reason = "may enter credentials or other sensitive data";
        for a in [
            Action::TypeText {
                text: "321892".into(),
            },
            Action::Key {
                combo: "7".into(),
                repeat: 1,
            },
            Action::HoldKey {
                combo: "9".into(),
                duration_ms: 20,
            },
        ] {
            let (prompt, _, _) = review_question(&a, reason);
            assert!(prompt.contains("敏感信息"));
            assert!(!prompt.chars().any(|c| c.is_ascii_digit()));
        }
        let a = Action::TypeText {
            text: "password=example".into(),
        };
        let (prompt, _, _) = review_question(&a, "text contains \"password\"");
        assert!(!prompt.contains("example") && !prompt.contains("password"));
    }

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
