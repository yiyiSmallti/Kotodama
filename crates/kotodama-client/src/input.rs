//! Mouse/keyboard drivers and key-combo parsing.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use kotodama_proto::{ActionSpeed, MacApp, MouseButton, Point};

use crate::executor::{FrameHint, Refused};
use crate::takeover::{InputTarget, Submission, Takeover, USER_INPUT};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dir {
    Press,
    Release,
    Click,
}

/// Canonical key names accepted in combos. Single characters are also accepted.
pub const NAMED_KEYS: &[&str] = &[
    "ctrl",
    "alt",
    "shift",
    "super",
    "return",
    "tab",
    "space",
    "backspace",
    "delete",
    "escape",
    "home",
    "end",
    "pageup",
    "pagedown",
    "up",
    "down",
    "left",
    "right",
    "capslock",
    "insert",
    "printscreen",
    "f1",
    "f2",
    "f3",
    "f4",
    "f5",
    "f6",
    "f7",
    "f8",
    "f9",
    "f10",
    "f11",
    "f12",
];

/// Parses `"ctrl+Shift+T"` into canonical names `["ctrl", "shift", "t"]`.
pub fn parse_combo(combo: &str) -> anyhow::Result<Vec<String>> {
    let mut out = Vec::new();
    // "ctrl++" means ctrl and plus
    let parts: Vec<&str> = if let Some(head) = combo.strip_suffix("++") {
        let mut v: Vec<&str> = head.split('+').collect();
        v.push("+");
        v
    } else if combo == "+" {
        vec!["+"]
    } else {
        combo.split('+').collect()
    };
    for raw in parts {
        let p = raw.trim();
        if p.is_empty() {
            anyhow::bail!("empty key in combo {combo:?}");
        }
        let lower = p.to_ascii_lowercase();
        let name = match lower.as_str() {
            "control" | "ctl" | "ctrl_l" | "control_l" => "ctrl",
            "cmd" | "command" | "meta" | "win" | "windows" | "super_l" => "super",
            "option" | "opt" | "alt_l" => "alt",
            "shift_l" => "shift",
            "enter" | "kp_enter" => "return",
            "esc" => "escape",
            "del" => "delete",
            "back_space" | "bksp" => "backspace",
            "page_up" | "prior" => "pageup",
            "page_down" | "next" => "pagedown",
            "arrowup" => "up",
            "arrowdown" => "down",
            "arrowleft" => "left",
            "arrowright" => "right",
            "print" | "prtsc" => "printscreen",
            "plus" => "+",
            "minus" => "-",
            other => other,
        };
        if NAMED_KEYS.contains(&name) || name.chars().count() == 1 {
            // Single characters keep their case-insensitive form; shift is explicit.
            out.push(name.to_string());
        } else {
            anyhow::bail!("unknown key {p:?} in combo {combo:?}");
        }
    }
    Ok(out)
}

pub fn is_modifier(k: &str) -> bool {
    matches!(k, "ctrl" | "alt" | "shift" | "super")
}

/// Timing and cancellation for one action, including any work a driver does
/// between calls from the executor. A standalone driver defaults to balanced.
#[derive(Clone, Default)]
pub struct ActionTiming {
    pub speed: ActionSpeed,
    pub(crate) epoch: Arc<AtomicU64>,
    pub(crate) my_epoch: u64,
    /// Set only for this job by the executor's navigation source check.
    pub(crate) authorized_app: Option<MacApp>,
    pub(crate) strict_frame: Option<(Arc<FrameHint>, u32)>,
    pub(crate) sharing: Option<Arc<Sharing>>,
}

/// One action's original destination, shared by the executor and the native
/// driver. A yield is permanent for this action, even after the hand rests.
pub(crate) struct Sharing {
    pub(crate) target: InputTarget,
    pub(crate) takeover: Arc<Takeover>,
    pub(crate) source_us: u64,
    pub(crate) clock: kotodama_media::SessionClock,
    pub(crate) yielded: AtomicBool,
    pub(crate) sent: AtomicBool,
}

impl Sharing {
    pub(crate) fn busy(&self) -> bool {
        self.takeover.disturbed(&self.target, self.clock.now_us())
    }

    pub(crate) fn check(&self) -> Result<(), Refused> {
        if self.yielded.load(Ordering::SeqCst)
            || self.takeover.disturbed(&self.target, self.source_us)
        {
            self.yielded.store(true, Ordering::SeqCst);
            return Err(Refused::stale(USER_INPUT));
        }
        Ok(())
    }
}

impl ActionTiming {
    pub(crate) fn yielded(&self) -> bool {
        self.sharing
            .as_ref()
            .is_some_and(|s| s.yielded.load(Ordering::SeqCst))
    }

    pub(crate) fn check_user(&self) -> Result<(), Refused> {
        let Some(s) = &self.sharing else {
            return Ok(());
        };
        // A named launch is a direct, locally verified command. The key
        // or click that submitted it may still be in the pause history.
        // Keep that history intact for every screen-targeted action.
        if matches!(
            self.authorized_app,
            Some(MacApp::Installed(_) | MacApp::DefaultBrowser)
        ) && !s.yielded.load(Ordering::SeqCst)
        {
            match s.takeover.submission() {
                Submission::Sent(submitted) if s.source_us < submitted => {
                    return Err(Refused::stale("capture predates text submission"));
                }
                Submission::Sent(_) => return Ok(()),
                Submission::Interrupted => {
                    s.yielded.store(true, Ordering::SeqCst);
                    return Err(Refused::stale(USER_INPUT));
                }
                Submission::None => {}
            }
        }
        s.check()
    }

    #[cfg(feature = "native")]
    pub(crate) fn guarded_key(&self) -> Result<(), Refused> {
        if let Some(s) = &self.sharing {
            if (s.target)(crate::takeover::Interaction::Keyboard) {
                // The guard can hear it a poll before the detector.
                s.takeover.guarded_key(s.clock.now_us());
                s.check()?;
            }
        }
        Ok(())
    }

    pub(crate) fn sent_input(&self) {
        if let Some(s) = &self.sharing {
            s.sent.store(true, Ordering::SeqCst);
        }
    }

    #[cfg(feature = "native")]
    pub(crate) fn user(&self) -> Option<User> {
        self.sharing
            .as_ref()
            .map(|s| s.takeover.user(s.clock.now_us()))
    }

    /// Recheck after driver-side waits, only before a press. Never gate a release.
    #[cfg(feature = "native")]
    pub(crate) fn check_strict_frame(&self) -> Result<(), crate::executor::Refused> {
        if let Some((hint, seq)) = &self.strict_frame {
            hint.check_frame(*seq, true)?;
        }
        Ok(())
    }

    /// Verify the exact job before releasing a virtual hand and again at
    /// the native dispatch boundary, after any driver-side waits.
    #[cfg(all(feature = "native", target_os = "macos"))]
    pub(crate) fn check_launch(&self, app: &MacApp) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.authorized_app.as_ref() == Some(app),
            "unauthorized app launch"
        );
        self.check_user()?;
        self.check_strict_frame()?;
        if self.cancelled() {
            return Err(crate::executor::interrupted("cancelled before app launch"));
        }
        Ok(())
    }

    pub fn cancelled(&self) -> bool {
        self.epoch.load(Ordering::SeqCst) != self.my_epoch
    }

    /// The executor wakes its worker on cancellation. Handle spurious wakes
    /// and a wake left over from a previous action. Releases must still run.
    pub fn pause(&self, duration: Duration) {
        let start = Instant::now();
        while !self.cancelled() {
            let left = duration.saturating_sub(start.elapsed());
            if left.is_zero() {
                break;
            }
            std::thread::park_timeout(left);
        }
    }
}

/// Low-level input operations, in physical screen pixels.
pub trait InputDriver {
    /// A live virtual hand can retain window identities for source images.
    /// No native queries are installed for simulations or shared pointers.
    fn watch_frames(&self, _hint: &FrameHint) {}

    /// For a virtual pointer, resolve the intended window(s) before waiting.
    /// Empty points mean keyboard input. Use only a local snapshot in the
    /// returned predicate. Resolving a target must never borrow focus.
    fn input_target(
        &mut self,
        _points: &[Point],
        _user: User,
        _frame: Option<u32>,
    ) -> anyhow::Result<Option<InputTarget>> {
        Ok(None)
    }
    /// Save the job's timing for multi-event injections. This must not inject input.
    fn start_action(&mut self, _timing: ActionTiming) {}
    /// Drivers that wait or send several events check again just before sending.
    fn protect(&mut self, _keep_off: crate::keep_off::KeepOff) {}
    /// Whether it does so before every single click, too. Two clicks are a double click only if
    /// they are quick, so whoever checks between them must not take long.
    fn checks_clicks(&self) -> bool {
        false
    }
    /// Only a live macOS driver can change application focus. There is no
    /// fallback to typing a name or pressing shortcuts.
    fn launch_app(&mut self, _app: MacApp) -> anyhow::Result<()> {
        anyhow::bail!("launch_app requires a native macOS desktop driver")
    }
    /// Only real desktop input drivers can touch the system clipboard.
    fn native_text(&self) -> bool {
        false
    }
    fn move_to(&mut self, p: Point) -> anyhow::Result<()>;
    /// One position on the way of a gliding pointer.
    fn pass(&mut self, p: Point) -> anyhow::Result<()> {
        self.move_to(p)
    }
    /// The units in which the OS tells where the cursor is.
    fn to_os(&self, p: Point) -> (i32, i32) {
        (p.x, p.y)
    }
    /// A successful press transfers responsibility for releasing this button
    /// to the executor. On error the driver must leave no new button held.
    fn button(&mut self, b: MouseButton, dir: Dir) -> anyhow::Result<()>;
    fn click(&mut self, b: MouseButton, count: u32) -> anyhow::Result<()> {
        (0..count).try_for_each(|_| self.button(b, Dir::Click))
    }
    /// From now on the mouse does everything as if these keys were held. `false`: the caller has
    /// to hold them.
    fn with(&mut self, _mods: &[String]) -> anyhow::Result<bool> {
        Ok(false)
    }
    /// Waits until the user has let go of the mouse. The model clicks next. `false`: the user
    /// goes on typing.
    fn free(&mut self) -> anyhow::Result<bool> {
        Ok(true)
    }
    /// What lies under the pointer should notice it for a while.
    fn hover(&mut self) -> anyhow::Result<()> {
        Ok(())
    }
    /// Positive `dy` scrolls down, positive `dx` scrolls right (wheel clicks).
    fn scroll(&mut self, dx: i32, dy: i32) -> anyhow::Result<()>;
    fn key(&mut self, key: &str, dir: Dir) -> anyhow::Result<()>;
    /// Taps `keys` with `mods` held down. `false`: the user wants to type first.
    fn chord(&mut self, mods: &[String], keys: &[String]) -> anyhow::Result<bool> {
        let mut held = Vec::new();
        let press = mods.iter().try_for_each(|k| {
            self.key(k, Dir::Press)?;
            held.push(k);
            Ok(())
        });
        let r = press.and_then(|()| keys.iter().try_for_each(|k| self.key(k, Dir::Click)));
        // Whatever happened, none stays down.
        let up = held.iter().rev().map(|k| self.key(k, Dir::Release));
        let up: Vec<_> = up.collect();
        up.into_iter().fold(r, |all, r| all.and(r)).map(|()| true)
    }
    /// Types a text, or as much of its beginning as goes at once. Returns how many characters
    /// that was; none if the user wants to type first.
    fn text(&mut self, s: &str) -> anyhow::Result<usize>;
    fn cursor(&mut self) -> anyhow::Result<Option<Point>> {
        Ok(None)
    }

    /// The user pauses, and the model is about to click or to type. `false`: they were quicker.
    fn begin(&mut self, _user: User) -> anyhow::Result<bool> {
        Ok(true)
    }
    /// It is about to type.
    fn face(&mut self) -> anyhow::Result<()> {
        Ok(())
    }
    /// It is done with that, or pauses.
    fn end(&mut self) {}
    /// There is nothing to do for a moment. Returns when to call again, if there is still
    /// something to look after.
    fn rest(&mut self, _user: User) -> Option<Duration> {
        None
    }
    /// Gives back what was borrowed from the user.
    fn leave(&mut self) {}
    /// The poller already stopped the model. Discard only a still-buffered
    /// stop key before the next idle pass can replay it to another window.
    fn discard_stop_key(&mut self) {}
    /// Whether the user has pressed Esc to stop the model since this was asked last. It keeps such
    /// a one from every program.
    fn stopped(&mut self) -> bool {
        false
    }
}

/// What the user is at, as far as the kill switch can tell.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct User {
    /// Since they last spoke to the model they went on with something of their own.
    pub busy: bool,
    /// They did something a few seconds ago, and no more than that,
    pub lately: bool,
    /// and may be in the middle of a word;
    pub word: bool,
    /// or just now they clicked something,
    pub clicks: bool,
    /// or pressed a key together with Ctrl, Alt or the like. That may lead to another window, too.
    pub switches: bool,
    /// Counts the times that they came back to the model after something of their own. Where the
    /// model worked before that means nothing any more.
    pub bout: u32,
    /// The model is at something that Esc stops.
    pub stops: bool,
}

/// Logs operations instead of performing them. Used by `--dry-run` and tests.
#[derive(Default)]
pub struct DryRunDriver {
    pub log: Vec<String>,
    /// Where the pointer would be.
    pub pos: Option<Point>,
    pub echo: bool,
}

impl DryRunDriver {
    pub fn new(echo: bool) -> Self {
        Self {
            log: Vec::new(),
            pos: None,
            echo,
        }
    }

    fn push(&mut self, s: String) {
        if self.echo {
            tracing::info!("[dry-run] {s}");
        }
        self.log.push(s);
    }
}

impl InputDriver for DryRunDriver {
    fn launch_app(&mut self, app: MacApp) -> anyhow::Result<()> {
        self.push(format!("launch_app {}", app.name()));
        Ok(())
    }
    fn move_to(&mut self, p: Point) -> anyhow::Result<()> {
        self.pos = Some(p);
        self.push(format!("move {} {}", p.x, p.y));
        Ok(())
    }
    fn pass(&mut self, p: Point) -> anyhow::Result<()> {
        self.pos = Some(p);
        Ok(())
    }
    fn button(&mut self, b: MouseButton, dir: Dir) -> anyhow::Result<()> {
        self.push(format!("button {b:?} {dir:?}").to_lowercase());
        Ok(())
    }
    fn scroll(&mut self, dx: i32, dy: i32) -> anyhow::Result<()> {
        self.push(format!("scroll {dx} {dy}"));
        Ok(())
    }
    fn key(&mut self, key: &str, dir: Dir) -> anyhow::Result<()> {
        self.push(format!("key {key} {dir:?}").to_lowercase());
        Ok(())
    }
    fn text(&mut self, s: &str) -> anyhow::Result<usize> {
        self.push(format!("text {s}"));
        Ok(s.chars().count())
    }
    fn cursor(&mut self) -> anyhow::Result<Option<Point>> {
        Ok(self.pos)
    }
}

#[cfg(feature = "native")]
pub use native::NativeDriver;

#[cfg(feature = "native")]
mod native {
    use super::*;
    use anyhow::Context;
    use std::time::{Duration, Instant};

    use enigo::{Axis, Button, Coordinate, Direction, Enigo, Key, Keyboard, Mouse, Settings};

    /// Real input via enigo. Maps physical capture pixels to the OS input space
    /// (`origin` offset for multi-monitor, `/ scale` for macOS logical points).
    /// A move of the mouse takes no longer than this, unless the user moves it too.
    const ON_ITS_WAY: Duration = Duration::from_millis(100);

    pub struct NativeDriver {
        enigo: Enigo,
        timing: ActionTiming,
        keep_off: crate::keep_off::KeepOff,
        origin: (i32, i32),
        input_scale: f32,
    }

    impl NativeDriver {
        /// `input_scale`: physical pixels per input unit (2.0 on a Retina Mac, 1.0 elsewhere).
        pub fn new(origin: (i32, i32), input_scale: f32) -> anyhow::Result<Self> {
            let settings = Settings {
                windows_dw_extra_info: Some(crate::hand::OURS as usize),
                event_source_user_data: Some(crate::hand::OURS.into()),
                ..Settings::default()
            };
            let enigo =
                Enigo::new(&settings).context("initialising input (accessibility permission?)")?;
            Ok(Self {
                enigo,
                timing: ActionTiming::default(),
                keep_off: Default::default(),
                origin,
                input_scale: input_scale.max(0.1),
            })
        }

        fn dir(d: Dir) -> Direction {
            match d {
                Dir::Press => Direction::Press,
                Dir::Release => Direction::Release,
                Dir::Click => Direction::Click,
            }
        }

        fn map_key(k: &str) -> anyhow::Result<Key> {
            Ok(match k {
                "ctrl" => Key::Control,
                "alt" => Key::Alt,
                "shift" => Key::Shift,
                "super" => Key::Meta,
                "return" => Key::Return,
                "tab" => Key::Tab,
                "space" => Key::Space,
                "backspace" => Key::Backspace,
                "delete" => Key::Delete,
                "escape" => Key::Escape,
                "home" => Key::Home,
                "end" => Key::End,
                "pageup" => Key::PageUp,
                "pagedown" => Key::PageDown,
                "up" => Key::UpArrow,
                "down" => Key::DownArrow,
                "left" => Key::LeftArrow,
                "right" => Key::RightArrow,
                "capslock" => Key::CapsLock,
                #[cfg(any(target_os = "windows", all(unix, not(target_os = "macos"))))]
                "insert" => Key::Insert,
                #[cfg(any(target_os = "windows", all(unix, not(target_os = "macos"))))]
                "printscreen" => Key::PrintScr,
                "f1" => Key::F1,
                "f2" => Key::F2,
                "f3" => Key::F3,
                "f4" => Key::F4,
                "f5" => Key::F5,
                "f6" => Key::F6,
                "f7" => Key::F7,
                "f8" => Key::F8,
                "f9" => Key::F9,
                "f10" => Key::F10,
                "f11" => Key::F11,
                "f12" => Key::F12,
                other => {
                    let mut chars = other.chars();
                    match (chars.next(), chars.next()) {
                        (Some(c), None) => Key::Unicode(c),
                        _ => anyhow::bail!("key {other:?} not supported on this platform"),
                    }
                }
            })
        }
    }

    impl InputDriver for NativeDriver {
        #[cfg(target_os = "macos")]
        fn launch_app(&mut self, app: MacApp) -> anyhow::Result<()> {
            crate::hand::launch_app(&self.timing, app)
        }
        fn start_action(&mut self, timing: ActionTiming) {
            self.timing = timing;
        }
        fn protect(&mut self, keep_off: crate::keep_off::KeepOff) {
            self.keep_off = keep_off;
        }
        fn native_text(&self) -> bool {
            true
        }
        fn move_to(&mut self, p: Point) -> anyhow::Result<()> {
            let (x, y) = self.to_os(p);
            // Enigo maps absolute positions to the primary display on Windows.
            #[cfg(windows)]
            if self.keep_off.enabled() {
                return crate::hand::move_to((x, y));
            }
            self.enigo.move_mouse(x, y, Coordinate::Abs)?;
            // macOS goes on telling the old place for a moment, and the guard would look there.
            let start = Instant::now();
            while self.keep_off.enabled()
                && !self.timing.cancelled()
                && start.elapsed() < ON_ITS_WAY
            {
                let at = self.enigo.location()?;
                if at.0.abs_diff(x) <= 1 && at.1.abs_diff(y) <= 1 {
                    break;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            Ok(())
        }
        fn to_os(&self, p: Point) -> (i32, i32) {
            (
                (p.x as f32 / self.input_scale).round() as i32 + self.origin.0,
                (p.y as f32 / self.input_scale).round() as i32 + self.origin.1,
            )
        }
        fn button(&mut self, b: MouseButton, dir: Dir) -> anyhow::Result<()> {
            if dir != Dir::Release {
                anyhow::ensure!(!self.timing.cancelled(), "cancelled");
                self.timing.check_strict_frame()?;
            }
            let b = match b {
                MouseButton::Left => Button::Left,
                MouseButton::Right => Button::Right,
                MouseButton::Middle => Button::Middle,
            };
            Ok(self.enigo.button(b, Self::dir(dir))?)
        }
        fn scroll(&mut self, dx: i32, dy: i32) -> anyhow::Result<()> {
            if dy != 0 {
                self.enigo.scroll(dy, Axis::Vertical)?;
            }
            if dx != 0 {
                self.enigo.scroll(dx, Axis::Horizontal)?;
            }
            Ok(())
        }
        fn key(&mut self, key: &str, dir: Dir) -> anyhow::Result<()> {
            if dir != Dir::Release {
                self.keep_off.keyboard()?;
                anyhow::ensure!(!self.timing.cancelled(), "cancelled");
            }
            Ok(self.enigo.key(Self::map_key(key)?, Self::dir(dir))?)
        }
        fn text(&mut self, s: &str) -> anyhow::Result<usize> {
            self.enigo.text(s)?;
            // Enigo writes with key 0 and never lets go of it.
            #[cfg(target_os = "macos")]
            self.enigo.raw(0, Direction::Release)?;
            Ok(s.chars().count())
        }
        fn cursor(&mut self) -> anyhow::Result<Option<Point>> {
            let (x, y) = self.enigo.location()?;
            let px = ((x - self.origin.0) as f32 * self.input_scale).round() as i32;
            let py = ((y - self.origin.1) as f32 * self.input_scale).round() as i32;
            Ok(Some(Point::new(px, py)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launch_app_is_unsupported_by_default_and_never_falls_back_to_input() {
        struct Unsupported;
        impl InputDriver for Unsupported {
            fn move_to(&mut self, _: Point) -> anyhow::Result<()> {
                unreachable!()
            }
            fn button(&mut self, _: MouseButton, _: Dir) -> anyhow::Result<()> {
                unreachable!()
            }
            fn scroll(&mut self, _: i32, _: i32) -> anyhow::Result<()> {
                unreachable!()
            }
            fn key(&mut self, _: &str, _: Dir) -> anyhow::Result<()> {
                unreachable!()
            }
            fn text(&mut self, _: &str) -> anyhow::Result<usize> {
                unreachable!()
            }
        }
        let error = Unsupported.launch_app(MacApp::Calculator).unwrap_err();
        assert!(error.to_string().contains("native macOS"));
    }

    #[test]
    fn combos() {
        assert_eq!(
            parse_combo("Control+Shift+T").unwrap(),
            vec!["ctrl", "shift", "t"]
        );
        assert_eq!(parse_combo("cmd+Enter").unwrap(), vec!["super", "return"]);
        assert_eq!(parse_combo("ctrl++").unwrap(), vec!["ctrl", "+"]);
        assert_eq!(parse_combo("F5").unwrap(), vec!["f5"]);
        assert!(parse_combo("ctrl+bogus").is_err());
        assert!(parse_combo("ctrl+").is_err());
    }
}
