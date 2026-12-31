//! Action executor.
//!
//! Runs on its own OS thread (input APIs are blocking and some are not `Send`)
//! and executes actions strictly in order. Cancellation is epoch-based: a
//! cancel bumps the epoch, and every job queued under an older epoch is
//! reported as `cancelled` instead of being run. Long actions (`wait`,
//! `hold_key`, long `type_text`, a gliding pointer) check the epoch while they
//! run, and a mouse button that the model left pressed is let go.
//!
//! Stale-frame guard: every action carries the `frame_seq` the model decided
//! on. If the capture loop has since seen a large screen change (a dialog
//! popped up, the page navigated), the action is refused as `stale` instead of
//! clicking into whatever is there now. Strict actions also reject small
//! changes, including those observed while the driver activates a window.

use std::collections::VecDeque;
use std::f32::consts::PI;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use anyhow::Context;
use kotodama_media::SessionClock;
use kotodama_proto::{
    Action, ActionResult, ActionSpeed, ActionStatus, CropInfo, MacApp, MouseButton, Point,
    ScrollDirection, StreamGeometry,
};
use tokio::sync::oneshot;
use tracing::{debug, warn};

use crate::input::{is_modifier, parse_combo, ActionTiming, Dir, InputDriver, Sharing, User};
use crate::keep_off::KeepOff;
use crate::takeover::{Takeover, PARTIAL_INPUT, USER_INPUT};
use crate::watch::Watch;

/// Shared with the capture loop: lets the executor ask for a fresh frame right
/// after an action so the model sees the effect without waiting a frame period.
#[derive(Default)]
pub struct FrameHint {
    /// Sequence number the next sent frame will carry.
    pub next_seq: AtomicU32,
    pub force: AtomicBool,
    /// First acceptable capture start after a request to resume a task.
    /// This is separate from the action boundary used by crops and receipts.
    pub(crate) resume_min_us: AtomicU64,
    /// `seq + 1` of the first frame showing the latest large screen change
    /// (0 = none yet). Actions decided on an earlier frame are stale.
    pub change_mark: AtomicU64,
    // Even a single changed cell can invalidate a list selection.
    any_change: AtomicU64,
    // Serialize the action boundary with assigning frame numbers, never with
    // screen capture or JPEG encoding. Both timestamps use the session clock.
    pub(crate) finished_us: Mutex<Option<u64>>,
    // Capture *starts*, including unchanged images. Do not use receipt time
    // or the time JPEG encoding finished as evidence that a hand had rested.
    captures: Mutex<VecDeque<(u32, u64)>>,
    #[cfg(all(feature = "native", target_os = "macos"))]
    pub(crate) document: Mutex<Option<crate::hand::document::Stamp>>,
    pub(crate) observe_windows: OnceLock<Box<dyn Fn(u32) + Send + Sync>>,
}

impl FrameHint {
    pub(crate) fn forget_document(&self) {
        #[cfg(all(feature = "native", target_os = "macos"))]
        {
            self.document.lock().unwrap().take();
        }
    }
    pub(crate) fn reserve(&self, started_us: u64) -> u32 {
        let seq = self.next_seq.fetch_add(1, Ordering::SeqCst);
        let mut captures = self.captures.lock().unwrap();
        if captures.len() >= 512 {
            captures.pop_front();
        }
        captures.push_back((seq, started_us));
        seq
    }

    fn source_us(&self, job: &Job) -> u64 {
        let crop = job.crop.as_ref().map(|c| c.ts_us);
        let Some(seq) = job.frame_seq else {
            return crop.unwrap_or(0);
        };
        let frames = self.captures.lock().unwrap();
        let time = frames
            .iter()
            .rev()
            .find(|(n, _)| *n == seq)
            .map_or(0, |f| f.1);
        crop.map_or(time, |ts| ts.min(time))
    }

    fn finish(&self, clock: SessionClock, refresh: bool) -> (u64, u32) {
        let mut last = self.finished_us.lock().unwrap();
        let ts_us = clock.now_us();
        *last = Some(ts_us);
        if refresh {
            self.force.store(true, Ordering::SeqCst);
        }
        (ts_us, self.next_seq.load(Ordering::SeqCst))
    }

    // Mark the next sequence as the first usable one even if the pixels
    // stay identical. Serialize external invalidations with capture's
    // mark + sequence reservation so an older mark cannot overwrite one.
    pub(crate) fn invalidate_strict(&self) {
        let _boundary = self.finished_us.lock().unwrap();
        self.mark_any_change();
        self.force.store(true, Ordering::SeqCst);
    }

    pub(crate) fn mark_any_change(&self) {
        let seq = u64::from(self.next_seq.load(Ordering::SeqCst));
        self.any_change.store(seq + 1, Ordering::SeqCst);
    }

    pub(crate) fn check_frame(&self, seq: u32, strict: bool) -> Result<(), Refused> {
        if let Some(at) = self.changed_since(seq) {
            let why = format!(
                "screen changed substantially at frame {at}, after frame {seq} the action was planned on"
            );
            return Err(Refused::stale(why));
        }
        if strict {
            let mark = self.any_change.load(Ordering::SeqCst);
            if mark != 0 && (1..1 << 31).contains(&((mark - 1) as u32).wrapping_sub(seq)) {
                return Err(Refused::stale("screen changed before strict action"));
            }
        }
        Ok(())
    }

    /// Records that the frame about to get `next_seq` shows a large change.
    pub fn mark_large_change(&self) {
        let seq = self.next_seq.load(Ordering::SeqCst) as u64;
        self.change_mark.fetch_max(seq + 1, Ordering::SeqCst);
    }

    /// The frame that showed the last large change, if it is newer than `frame_seq`.
    pub fn changed_since(&self, frame_seq: u32) -> Option<u32> {
        match self.change_mark.load(Ordering::SeqCst) {
            0 => None,
            m => {
                let changed_at = (m - 1) as u32;
                (changed_at > frame_seq).then_some(changed_at)
            }
        }
    }
}

struct Job {
    id: String,
    action: Action,
    frame_seq: Option<u32>,
    strict_frame: bool,
    /// Points are in this crop's pixels.
    crop: Option<CropInfo>,
    epoch: u64,
}

fn map_point(geometry: StreamGeometry, crop: Option<&CropInfo>, p: Point) -> Point {
    let Some(crop) = crop else {
        return geometry.to_screen(p);
    };
    // Crop pixels map directly to the screen, bypassing the stream grid.
    let q = crop.to_screen(p);
    let s = geometry.screen;
    Point::new(
        q.x.clamp(0, s.width as i32 - 1),
        q.y.clamp(0, s.height as i32 - 1),
    )
}

enum Order {
    Run(Job),
    /// Release what the model still holds.
    LetGo {
        escape: bool,
    },
    /// End, and say when everything has been given back.
    Quit(oneshot::Sender<()>),
}

/// What the executor works with, besides the driver.
#[derive(Clone)]
pub struct Rig {
    pub geometry: StreamGeometry,
    pub clock: SessionClock,
    pub hint: Arc<FrameHint>,
    /// Is told when input is being injected (so the kill switch can tell our
    /// moves from the user's). While it holds, actions are refused.
    pub takeover: Arc<Takeover>,
    pub watch: Arc<dyn Watch>,
    /// The pointer glides to its target, for the user to follow, instead of
    /// being there at once.
    pub glide: bool,
    pub keep_off: KeepOff,
}

impl Rig {
    fn user(&self) -> User {
        self.takeover.user(self.clock.now_us())
    }

    fn occupied(&self) -> bool {
        self.takeover.occupied(self.clock.now_us())
    }
}

/// Why an action does not run (any more).
#[derive(Debug)]
pub(crate) struct Refused(ActionStatus, String);

impl Refused {
    pub(crate) fn stale(why: impl Into<String>) -> Self {
        Self(ActionStatus::Stale, why.into())
    }
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.1)
    }
}

impl std::error::Error for Refused {}

pub(crate) fn interrupted(why: impl Into<String>) -> anyhow::Error {
    Refused(ActionStatus::Cancelled, why.into()).into()
}

/// An action waits this long for the user to pause.
const PATIENCE_US: u64 = 12_000_000;
/// How often we look after the user in the meantime.
const LOOK: Duration = Duration::from_millis(5);

/// How many jobs are queued or running.
struct Load {
    jobs: Mutex<usize>,
    watch: Arc<dyn Watch>,
}

impl Load {
    fn jobs(&self) -> MutexGuard<'_, usize> {
        self.jobs.lock().unwrap_or_else(|e| e.into_inner())
    }
    // Whoever watches is told under the lock, so that the last word is right.
    fn add(&self) {
        let mut n = self.jobs();
        *n += 1;
        if *n == 1 {
            self.watch.working(true);
        }
    }
    fn done(&self) {
        let mut n = self.jobs();
        *n -= 1;
        if *n == 0 {
            self.watch.working(false);
        }
    }
}

#[derive(Clone)]
pub struct Executor {
    tx: mpsc::Sender<Order>,
    worker: std::thread::Thread,
    epoch: Arc<AtomicU64>,
    load: Arc<Load>,
}

/// A window that was clicked has the keyboard after this time at the latest.
const SETTLE: Duration = Duration::from_millis(500);
/// Time between two positions of a moving pointer.
const STEP: Duration = Duration::from_millis(8);

/// Only scale the model's gestures. Focus checks, user handoff, explicit waits
/// and the time a key is held all use real time.
struct Pace {
    motion: f32,
    before_action: Duration,
    text_chunk: usize,
    between_keys: Duration,
}

impl Pace {
    fn new(speed: ActionSpeed) -> Self {
        let (motion, before, text_chunk, between) = match speed {
            ActionSpeed::Deliberate => (2.0, 120, 1, 16),
            ActionSpeed::Balanced => (1.0, 0, 32, 0),
            ActionSpeed::Fast => (0.5, 0, 64, 0),
        };
        Self {
            motion,
            before_action: Duration::from_millis(before),
            text_chunk,
            between_keys: Duration::from_millis(between),
        }
    }

    fn drag_steps(&self, from: Point, to: Point, glide: bool) -> i32 {
        let steps = if glide {
            Glide::new(from, to).secs / STEP.as_secs_f32()
        } else {
            12.0
        };
        (steps * self.motion) as i32
    }
}

/// The way a hand moves the pointer: quickest in the middle, in a slight curve.
struct Glide {
    from: Point,
    to: Point,
    secs: f32,
    /// How far the middle of the way lies beside the straight line.
    bow: f32,
}

impl Glide {
    fn new(from: Point, to: Point) -> Self {
        let len = ((to.x - from.x) as f32).hypot((to.y - from.y) as f32);
        Self {
            from,
            to,
            secs: (0.1 + len / 4000.0).clamp(0.12, 0.42),
            bow: (0.1 * len).min(60.0),
        }
    }

    /// The position at `t`, 0 to 1.
    fn at(&self, t: f32) -> Point {
        let t = t.clamp(0.0, 1.0);
        let k = t * t * t * (10.0 - 15.0 * t + 6.0 * t * t);
        let (dx, dy) = (
            (self.to.x - self.from.x) as f32,
            (self.to.y - self.from.y) as f32,
        );
        let side = self.bow * (PI * k).sin() / dx.hypot(dy).max(1.0);
        // The curve is always above the straight line, like the arc of a wrist.
        let side = if dx < 0.0 { -side } else { side };
        Point::new(
            self.from.x + (dx * k + dy * side).round() as i32,
            self.from.y + (dy * k - dx * side).round() as i32,
        )
    }
}

struct HeldButton {
    button: MouseButton,
    from: Option<Point>,
    sharing: Option<Arc<Sharing>>,
}

fn target(driver: &mut dyn InputDriver, rig: &Rig) -> anyhow::Result<Point> {
    let p = driver
        .cursor()
        .context("cannot locate mouse target")?
        .context("unknown mouse position")?;
    rig.keep_off.mouse(driver.to_os(p))?;
    Ok(p)
}

/// A window may have come up under a held button, even during cancellation.
/// Try the press point first, then the corners. Never leave the button down.
fn let_go(driver: &mut dyn InputDriver, rig: &Rig, held: HeldButton) -> anyhow::Result<()> {
    let mut safe = Ok(());
    if let Some(from) = held.from {
        safe = target(driver, rig).map(|_| ());
        if safe.is_err() {
            let size = rig.geometry.screen;
            let (x, y) = (size.width as i32 - 1, size.height as i32 - 1);
            let places = [
                from,
                Point::new(0, 0),
                Point::new(x, 0),
                Point::new(0, y),
                Point::new(x, y),
            ];
            let mut found = false;
            for p in places {
                if rig.keep_off.mouse(driver.to_os(p)).is_ok()
                    && driver.move_to(p).is_ok()
                    && target(driver, rig).is_ok()
                {
                    found = true;
                    break;
                }
            }
            if !found {
                // If the window server stopped answering, retreat to where we pressed.
                let _ = driver.move_to(from);
            }
        }
    }
    driver.button(held.button, Dir::Release)?;
    safe
}

struct Ctx<'a> {
    driver: &'a mut dyn InputDriver,
    rig: &'a Rig,
    crop: Option<&'a CropInfo>,
    timing: &'a ActionTiming,
    pace: &'a Pace,
    /// The frame that the action was planned on, until it has begun.
    frame_seq: Option<u32>,
    /// Since when the user keeps it from getting on.
    since: Option<u64>,
    /// Where this job put the pointer.
    at: Option<Point>,
    /// The mouse button that the model pressed and has not let go.
    down: &'a mut Option<HeldButton>,
}

impl Ctx<'_> {
    fn cancelled(&self) -> bool {
        self.timing.cancelled()
    }

    /// Whether the action may go ahead.
    fn check(&self) -> Result<(), Refused> {
        let no = |why: &str| Err(Refused(ActionStatus::Cancelled, why.into()));
        if self.cancelled() {
            return no("cancelled before running");
        }
        // A poller trip may race submission even with a zero hold period.
        if self.rig.takeover.held(self.rig.clock.now_us()) || self.rig.takeover.awaiting_cancel() {
            return no("the user took over the mouse/keyboard");
        }
        self.timing.check_user()?;
        if let Some(seq) = self.frame_seq {
            self.rig
                .hint
                .check_frame(seq, self.timing.strict_frame.is_some())?;
        }
        Ok(())
    }

    /// What the user is at while the model works.
    fn user(&self) -> User {
        User {
            stops: true,
            ..self.rig.user()
        }
    }

    /// Lets the user finish the word, or the way of the mouse if there is only one. Then it is
    /// the model's turn to click or to type.
    fn my_turn(&mut self) -> anyhow::Result<()> {
        let since = *self.since.get_or_insert(self.rig.clock.now_us());
        let r = loop {
            if let Err(e) = self.check() {
                break Err(e.into());
            }
            if !self.rig.occupied() {
                match self.driver.begin(self.user()) {
                    Ok(false) => {}
                    r => break r.map(|_| ()),
                }
            }
            if self.rig.clock.now_us() > since + PATIENCE_US {
                let (occupied, user) = (self.rig.occupied(), self.user());
                debug!(occupied, ?user, "the user does not pause");
                break Err(anyhow::anyhow!("the user is busy at the desktop"));
            }
            self.rig.takeover.wait(Some(since));
            self.driver.rest(self.user());
            self.timing.pause(LOOK);
        };
        self.rig.takeover.wait(None);
        if r.is_ok() {
            self.check()?;
            self.rig.takeover.began(self.rig.clock.now_us());
        }
        r
    }

    fn wait(&mut self, d: Duration) -> Result<(), Refused> {
        let start = Instant::now();
        while start.elapsed() < d {
            self.check()?;
            self.driver.rest(self.user());
            self.timing
                .pause(LOOK.min(d.saturating_sub(start.elapsed())));
        }
        Ok(())
    }

    fn map(&self, p: Point) -> Point {
        map_point(self.rig.geometry, self.crop, p)
    }

    fn allowed(&self, p: Point) -> anyhow::Result<()> {
        if self.rig.keep_off.enabled() {
            self.rig.keep_off.mouse(self.driver.to_os(p))?;
        }
        Ok(())
    }

    fn pointer(&mut self) -> anyhow::Result<Option<Point>> {
        self.rig
            .keep_off
            .enabled()
            .then(|| target(self.driver, self.rig))
            .transpose()
    }

    /// Puts the pointer there.
    fn go(&mut self, to: Point) -> anyhow::Result<()> {
        self.allowed(to)?;
        if self.rig.glide {
            if let Some(from) = self.driver.cursor()?.filter(|p| *p != to) {
                let way = Glide::new(from, to);
                let start = Instant::now();
                loop {
                    let t = start.elapsed().as_secs_f32() / (way.secs * self.pace.motion);
                    if t >= 1.0 {
                        break;
                    }
                    self.check()?;
                    let p = way.at(t);
                    if self.down.is_some() {
                        self.allowed(p)?;
                        self.check()?;
                    }
                    self.driver.pass(p)?;
                    self.rig.watch.moved(p);
                    self.driver.rest(self.user());
                    self.timing.pause(STEP);
                }
                self.allowed(to)?;
            }
        }
        self.check()?;
        self.driver.move_to(to)?;
        self.at = Some(to);
        self.rig.watch.moved(to);
        Ok(())
    }

    /// Does something with the mouse, once nothing of ours is in its way. `f` hears where that is.
    fn clear<T>(
        &mut self,
        f: impl FnOnce(&mut Self, Option<Point>) -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        let at = match self.at {
            Some(p) => Some(p),
            None => self.driver.cursor()?,
        };
        let r = match at.is_none_or(|p| self.rig.watch.make_way(p)) {
            true => self.check().map_err(Into::into).and_then(|_| f(self, at)),
            false => Err(anyhow::anyhow!("the client's own window is in the way")),
        };
        self.rig.watch.passed();
        r
    }

    /// The user may write on, if they want to, before we do.
    fn share_keyboard(&mut self) -> anyhow::Result<()> {
        self.driver.end();
        self.keyboard()
    }

    fn keyboard(&mut self) -> anyhow::Result<()> {
        self.my_turn()?;
        // Taking focus and typing may themselves change the screen.
        self.frame_seq = None;
        self.driver.face()?;
        // After a click the keyboard may still be on its way from one window to the other. This
        // only waits: every key is checked again.
        let start = Instant::now();
        while self.rig.keep_off.keyboard().is_err() && start.elapsed() < SETTLE {
            self.check()?;
            self.wait(LOOK)?;
        }
        self.check()?;
        Ok(())
    }

    /// Waits until the user does not need the mouse.
    fn free(&mut self) -> anyhow::Result<()> {
        while !self.driver.free()? {
            self.driver.end();
            self.my_turn()?;
        }
        self.check()?;
        Ok(())
    }

    fn click(&mut self, b: MouseButton, count: u32) -> anyhow::Result<()> {
        self.free()?;
        self.clear(|c, at| {
            if !c.rig.keep_off.enabled() || c.driver.checks_clicks() {
                c.pointer()?;
                c.check()?;
                c.driver.click(b, count)?;
            } else {
                for _ in 0..count {
                    c.check()?;
                    c.pointer()?;
                    c.check()?;
                    c.driver.click(b, 1)?;
                    c.timing.sent_input();
                    c.frame_seq = None;
                }
            }
            if let Some(p) = at {
                c.rig.watch.pressed(p);
            }
            Ok(())
        })
    }

    fn press(&mut self, b: MouseButton) -> anyhow::Result<()> {
        self.free()?;
        self.clear(|c, at| {
            let from = c.pointer()?;
            anyhow::ensure!(
                from.is_none() || c.down.is_none(),
                "already holding a mouse button"
            );
            c.check()?;
            // A driver can still refuse while waiting for the user's mouse.
            // A failed press gives us no button to release on cancellation.
            c.driver.button(b, Dir::Press)?;
            c.timing.sent_input();
            // The drag itself may change the screen. Always allow its cleanup.
            c.frame_seq = None;
            *c.down = Some(HeldButton {
                button: b,
                from,
                sharing: c.timing.sharing.clone(),
            });
            if let Some(p) = at {
                c.rig.watch.pressed(p);
            }
            Ok(())
        })
    }

    fn release(&mut self, b: MouseButton) -> anyhow::Result<()> {
        // Whatever happens, the button must not stay down. The way is clear for long enough.
        let way = self.clear(|_, _| Ok(()));
        if let Some(held) = self.down.take_if(|h| h.button == b) {
            let_go(self.driver, self.rig, held)?;
        } else {
            // A stray mouse_up is an action, not cleanup.
            way?;
            self.pointer()?;
            self.check()?;
            return self.driver.button(b, Dir::Release);
        }
        way
    }

    fn with_keys<T>(
        &mut self,
        keys: &[String],
        f: impl FnOnce(&mut Self) -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        let mut pressed = Vec::new();
        let mut res = Ok(());
        for k in keys {
            match self
                .rig
                .keep_off
                .keyboard()
                .and_then(|_| self.check().map_err(Into::into))
                .and_then(|_| self.driver.key(k, Dir::Press))
            {
                Ok(()) => {
                    self.timing.sent_input();
                    pressed.push(k.clone());
                }
                Err(e) => {
                    res = Err(e);
                    break;
                }
            }
        }
        let out = match res {
            Ok(()) => f(self),
            Err(e) => Err(e),
        };
        // Always release what we pressed, in reverse order, even on error.
        for k in pressed.iter().rev() {
            if let Err(e) = self.driver.key(k, Dir::Release) {
                warn!("failed to release {k}: {e}");
            }
        }
        out
    }

    /// Uses the mouse with some keys held.
    fn with_mods(
        &mut self,
        mods: &[String],
        f: impl FnOnce(&mut Self) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        if !mods.is_empty() {
            self.pointer()?;
        }
        if !self.driver.with(mods)? {
            return self.with_keys(mods, f);
        }
        let r = f(self);
        r.and(self.driver.with(&[]).map(|_| ()))
    }

    fn mods(list: &[String]) -> anyhow::Result<Vec<String>> {
        let mut out = Vec::new();
        for m in list {
            for k in parse_combo(m)? {
                if !is_modifier(&k) {
                    anyhow::bail!("{k:?} is not a modifier");
                }
                out.push(k);
            }
        }
        Ok(out)
    }

    /// Drags what is under the pointer from `a` to `b`, with stops on the way
    /// so that drag-and-drop targets register the motion.
    fn drag(&mut self, a: Point, b: Point) -> anyhow::Result<()> {
        self.press(MouseButton::Left)?;
        let steps = self.pace.drag_steps(a, b, self.rig.glide);
        let res = (1..=steps).try_for_each(|i| -> anyhow::Result<()> {
            self.check()?;
            let p = Point::new(a.x + (b.x - a.x) * i / steps, a.y + (b.y - a.y) * i / steps);
            self.allowed(p)?;
            self.check()?;
            self.driver.move_to(p)?;
            self.at = Some(p);
            self.rig.watch.moved(p);
            self.timing.pause(STEP);
            Ok(())
        });
        let up = self.release(MouseButton::Left);
        res.and(up)
    }

    fn run(&mut self, action: &Action) -> anyhow::Result<()> {
        match action {
            Action::Click {
                at,
                button,
                count,
                modifiers,
            } => {
                if let Some(p) = at {
                    self.go(self.map(*p))?;
                }
                let mods = Self::mods(modifiers)?;
                let (button, count) = (*button, (*count).clamp(1, 3));
                self.my_turn()?;
                self.with_mods(&mods, |c| c.click(button, count))
            }
            Action::MouseMove { to } => {
                self.go(self.map(*to))?;
                self.my_turn()?;
                self.driver.hover()
            }
            Action::MouseDown { button } => {
                self.my_turn()?;
                self.press(*button)
            }
            Action::MouseUp { button } => self.release(*button),
            Action::Drag {
                from,
                to,
                modifiers,
            } => {
                let (a, b) = (self.map(*from), self.map(*to));
                let mods = Self::mods(modifiers)?;
                self.allowed(b)?;
                self.go(a)?;
                self.my_turn()?;
                self.with_mods(&mods, |c| c.drag(a, b))
            }
            Action::Scroll {
                at,
                direction,
                amount,
            } => {
                if let Some(p) = at {
                    self.go(self.map(*p))?;
                }
                let n = (*amount).min(50) as i32;
                let (dx, dy) = match direction {
                    ScrollDirection::Up => (0, -n),
                    ScrollDirection::Down => (0, n),
                    ScrollDirection::Left => (-n, 0),
                    ScrollDirection::Right => (n, 0),
                };
                self.my_turn()?;
                self.free()?;
                self.clear(|c, _| {
                    if !c.rig.keep_off.enabled() {
                        return c.driver.scroll(dx, dy);
                    }
                    for _ in 0..n {
                        c.check()?;
                        c.pointer()?;
                        c.check()?;
                        c.driver.scroll(dx.signum(), dy.signum())?;
                        c.timing.sent_input();
                        c.frame_seq = None;
                    }
                    Ok(())
                })
            }
            Action::EditDocument {
                operation,
                anchor,
                text,
            } => {
                #[cfg(all(feature = "native", target_os = "macos"))]
                {
                    self.my_turn()?;
                    self.rig.keep_off.keyboard()?;
                    self.check()?;
                    self.rig.watch.typed();
                    crate::hand::document::edit(
                        &self.rig.hint,
                        *operation,
                        anchor,
                        text,
                        self.timing,
                        &self.rig.keep_off,
                    )
                }
                #[cfg(not(all(feature = "native", target_os = "macos")))]
                {
                    let _ = (operation, anchor, text);
                    anyhow::bail!("native document unavailable")
                }
            }
            Action::TypeText { text } => {
                self.keyboard()?;
                #[cfg(all(feature = "native", target_os = "linux"))]
                if self.driver.native_text() {
                    self.rig.keep_off.keyboard()?;
                    self.check()?;
                    if let Some(mods) = crate::clipboard::stage(text)? {
                        self.check()?;
                        self.rig.watch.typed();
                        self.rig.keep_off.keyboard()?;
                        self.check()?;
                        anyhow::ensure!(
                            self.driver.chord(&mods, &["v".into()])?,
                            "keyboard taken over before paste"
                        );
                        return Ok(());
                    }
                }
                let chars: Vec<char> = text.chars().collect();
                let mut done = 0;
                while done < chars.len() {
                    self.check()?;
                    self.rig.watch.typed();
                    let chunk = if self.rig.keep_off.enabled() {
                        1
                    } else {
                        self.pace.text_chunk
                    };
                    let next: String = chars[done..].iter().take(chunk).collect();
                    self.rig.keep_off.keyboard()?;
                    self.check()?;
                    match self.driver.text(&next)? {
                        0 => self.share_keyboard()?,
                        n => {
                            self.timing.sent_input();
                            (done, self.since) = (done + n, None);
                            if done < chars.len() {
                                self.timing.pause(self.pace.between_keys);
                            }
                        }
                    }
                }
                Ok(())
            }
            Action::Key { combo, repeat } => {
                let (mods, rest): (Vec<String>, Vec<String>) = parse_combo(combo)?
                    .into_iter()
                    .partition(|k| is_modifier(k));
                self.keyboard()?;
                let mut left = (*repeat).clamp(1, 100);
                while left > 0 {
                    self.check()?;
                    self.rig.watch.typed();
                    self.rig.keep_off.keyboard()?;
                    self.check()?;
                    if self.driver.chord(&mods, &rest)? {
                        self.timing.sent_input();
                        (left, self.since) = (left - 1, None);
                        if left > 0 {
                            self.timing.pause(self.pace.between_keys);
                        }
                    } else {
                        self.share_keyboard()?;
                    }
                }
                Ok(())
            }
            Action::HoldKey { combo, duration_ms } => {
                let keys = parse_combo(combo)?;
                let d = Duration::from_millis(*duration_ms);
                self.keyboard()?;
                let begun = self.rig.clock.now_us();
                self.rig.watch.typed();
                self.with_keys(&keys, |c| {
                    let start = Instant::now();
                    loop {
                        c.check()?;
                        if c.rig.takeover.stirred(begun) {
                            return Err(interrupted(format!(
                                "user interrupted key hold after {} ms",
                                start.elapsed().as_millis()
                            )));
                        }
                        if start.elapsed() >= d {
                            return Ok(());
                        }
                        c.rig.keep_off.keyboard()?;
                        // Recheck the target and propagate repeat errors before
                        // returning the held keys, even without a kill switch.
                        c.driver.face()?;
                        c.driver.rest(c.user());
                        c.timing.pause(LOOK.min(d.saturating_sub(start.elapsed())));
                    }
                })
            }
            Action::LaunchApp { app } => {
                // A launch takes global focus even with a virtual pointer.
                // Never call keyboard(): that would reactivate the old window.
                if self.rig.takeover.apart() {
                    self.my_turn()?;
                }
                self.check()?;
                self.driver.launch_app(app.clone())?;
                self.timing.sent_input();
                Ok(())
            }
            Action::Wait { duration_ms } => {
                self.wait(Duration::from_millis(*duration_ms))?;
                Ok(())
            }
        }
    }
}

/// Marks every injected input on the kill switch's [`Takeover`], so the
/// cursor moves and key presses we cause are not taken for the user. Waits
/// are not marked: input during them is the user's.
struct Marked {
    inner: Box<dyn InputDriver>,
    takeover: Arc<Takeover>,
    clock: SessionClock,
    /// How many keys we hold.
    keys: usize,
}

impl Marked {
    fn mark<T>(&mut self, f: impl FnOnce(&mut dyn InputDriver) -> T) -> T {
        self.takeover.begin_inject();
        let r = self.heed(f);
        self.takeover.end_inject(self.clock.now_us());
        r
    }

    /// Whatever it does, it may come across an Esc that is for the model.
    fn heed<T>(&mut self, f: impl FnOnce(&mut dyn InputDriver) -> T) -> T {
        let r = f(self.inner.as_mut());
        if self.inner.stopped() {
            self.takeover.stop();
        }
        r
    }

    fn type_with<T>(&mut self, f: impl FnOnce(&mut dyn InputDriver) -> T) -> T {
        self.takeover.own_keys(None);
        let r = self.mark(f);
        self.takeover.own_keys(Some(self.clock.now_us()));
        r
    }
}

impl InputDriver for Marked {
    fn launch_app(&mut self, app: MacApp) -> anyhow::Result<()> {
        self.heed(|d| d.launch_app(app))
    }
    fn checks_clicks(&self) -> bool {
        self.inner.checks_clicks()
    }
    fn native_text(&self) -> bool {
        self.inner.native_text()
    }
    fn move_to(&mut self, p: Point) -> anyhow::Result<()> {
        self.takeover.expect(self.inner.to_os(p));
        self.mark(|d| d.move_to(p))
    }
    fn pass(&mut self, p: Point) -> anyhow::Result<()> {
        self.takeover.expect(self.inner.to_os(p));
        self.mark(|d| d.pass(p))
    }
    fn to_os(&self, p: Point) -> (i32, i32) {
        self.inner.to_os(p)
    }
    fn button(&mut self, b: MouseButton, dir: Dir) -> anyhow::Result<()> {
        self.mark(|d| d.button(b, dir))
    }
    fn click(&mut self, b: MouseButton, count: u32) -> anyhow::Result<()> {
        self.mark(|d| d.click(b, count))
    }
    fn scroll(&mut self, dx: i32, dy: i32) -> anyhow::Result<()> {
        self.mark(|d| d.scroll(dx, dy))
    }
    fn key(&mut self, key: &str, dir: Dir) -> anyhow::Result<()> {
        let esc = key == "escape";
        if esc {
            self.takeover.own_escape(None);
        }
        self.takeover.own_keys(None);
        let r = self.mark(|d| d.key(key, dir));
        match dir {
            Dir::Press if r.is_ok() => self.keys += 1,
            Dir::Release => self.keys = self.keys.saturating_sub(1),
            _ => {}
        }
        let now = self.clock.now_us();
        if esc && dir != Dir::Press {
            self.takeover.own_escape(Some(now));
        }
        if self.keys == 0 {
            self.takeover.own_keys(Some(now));
        }
        r
    }
    fn chord(&mut self, mods: &[String], keys: &[String]) -> anyhow::Result<bool> {
        let esc = keys.iter().any(|k| k == "escape");
        if esc {
            self.takeover.own_escape(None);
        }
        let r = self.type_with(|d| d.chord(mods, keys));
        if esc {
            self.takeover.own_escape(Some(self.clock.now_us()));
        }
        r
    }
    fn text(&mut self, s: &str) -> anyhow::Result<usize> {
        self.type_with(|d| d.text(s))
    }
    fn cursor(&mut self) -> anyhow::Result<Option<Point>> {
        self.inner.cursor()
    }
    // None of these presses anything.
    fn with(&mut self, mods: &[String]) -> anyhow::Result<bool> {
        self.inner.with(mods)
    }
    fn free(&mut self) -> anyhow::Result<bool> {
        self.heed(|d| d.free())
    }
    fn hover(&mut self) -> anyhow::Result<()> {
        self.heed(|d| d.hover())
    }
    fn begin(&mut self, user: User) -> anyhow::Result<bool> {
        self.heed(|d| d.begin(user))
    }
    fn face(&mut self) -> anyhow::Result<()> {
        self.heed(|d| d.face())
    }
    fn end(&mut self) {
        self.heed(|d| d.end())
    }
    fn rest(&mut self, user: User) -> Option<Duration> {
        self.heed(|d| d.rest(user))
    }
    fn leave(&mut self) {
        self.inner.leave()
    }
}

/// The executor's thread.
struct Hands {
    driver: Marked,
    rig: Rig,
    timing: ActionTiming,
    pace: Pace,
    down: Option<HeldButton>,
}

impl Hands {
    fn plan(&mut self, job: &Job) -> anyhow::Result<()> {
        if matches!(job.action, Action::EditDocument { .. }) || job.id.starts_with("direct-doc-") {
            let prefix = match &job.action {
                Action::EditDocument { .. } => "direct-doc-edit-",
                Action::Key { combo, repeat: 1 } if combo == "cmd+s" => "direct-doc-save-",
                _ => {
                    return Err(
                        Refused(ActionStatus::Blocked, "invalid document action".into()).into(),
                    )
                }
            };
            if self.down.is_some()
                || job.frame_seq.is_none()
                || job.crop.is_some()
                || !job
                    .id
                    .strip_prefix(prefix)
                    .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
            {
                return Err(Refused(
                    ActionStatus::Blocked,
                    "document action requires a local binding".into(),
                )
                .into());
            }
        }
        if let Action::LaunchApp { app } = &job.action {
            // The gateway verifies the named request. This client only
            // accepts its dedicated route, never an ordinary model action.
            let route = match app {
                MacApp::Installed(_) | MacApp::DefaultBrowser => "direct-check-open-",
                _ => "direct-check-nav-",
            };
            if !job.strict_frame
                || job.frame_seq.is_none()
                || job.crop.is_some()
                || !job
                    .id
                    .strip_prefix(route)
                    .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
            {
                return Err(Refused(
                    ActionStatus::Blocked,
                    "launch_app requires direct navigation".into(),
                )
                .into());
            }
            if self.down.is_some() {
                return Err(Refused(
                    ActionStatus::Blocked,
                    "cannot launch an app during a drag".into(),
                )
                .into());
            }
            self.timing.authorized_app = Some(app.clone());
        }
        if !self.rig.takeover.apart()
            || matches!(job.action, Action::Wait { .. } | Action::MouseUp { .. })
        {
            return Ok(());
        }
        let mut points: Vec<_> = job
            .action
            .points()
            .into_iter()
            .map(|p| map_point(self.rig.geometry, job.crop.as_ref(), p))
            .collect();
        if matches!(
            job.action,
            Action::Click { at: None, .. }
                | Action::Scroll { at: None, .. }
                | Action::MouseDown { .. }
        ) {
            points.extend(self.driver.cursor()?);
        }
        let frame = job
            .crop
            .as_ref()
            .and_then(|c| c.frame_seq)
            .or(job.frame_seq);
        let target = if self.timing.authorized_app.is_some() {
            // Switching apps can disrupt the user in any window.
            Some(Box::new(|_| true) as crate::takeover::InputTarget)
        } else {
            self.driver
                .inner
                .input_target(&points, self.rig.user(), frame)?
        };
        if let Some(mut target) = target {
            let mut source_us = self.rig.hint.source_us(job);
            let prior = self.timing.sharing.take();
            let holding = prior.is_some();
            if let Some(down) = prior {
                source_us = source_us.min(down.source_us);
                target = Box::new(move |input| (down.target)(input) || target(input));
            }
            self.timing.sharing = Some(Arc::new(Sharing {
                target,
                takeover: self.rig.takeover.clone(),
                clock: self.rig.clock,
                source_us,
                yielded: AtomicBool::new(false),
                sent: AtomicBool::new(holding),
            }));
        }
        Ok(())
    }

    /// The action has already been discarded and all loans released. Delay
    /// only its stale receipt so that one long drag does not spend the
    /// gateway's retry budget. Never retry the command locally.
    fn yield_to_user(&mut self) -> (ActionStatus, Option<String>) {
        let sharing = self.timing.sharing.as_ref().unwrap();
        let partial = sharing.sent.load(Ordering::SeqCst);
        let stopped = || {
            self.timing.cancelled()
                || self.rig.takeover.awaiting_cancel()
                || self.rig.takeover.held(self.rig.clock.now_us())
        };
        if !partial && sharing.busy() && !stopped() {
            self.rig.watch.yielding();
            let since = self.rig.clock.now_us();
            while !stopped()
                && self.rig.clock.now_us().saturating_sub(since) < PATIENCE_US
                && sharing.busy()
            {
                self.driver.rest(self.rig.user());
                self.timing.pause(LOOK);
            }
        }
        if stopped() {
            return (
                ActionStatus::Cancelled,
                Some("cancelled during handoff".into()),
            );
        }
        if partial {
            // Stale means no input was sent. Never invite a replay of a
            // click, a prefix of a string, or a drag already in progress.
            return (ActionStatus::Cancelled, Some(PARTIAL_INPUT.into()));
        }
        (ActionStatus::Stale, Some(USER_INPUT.into()))
    }

    fn let_go(&mut self) {
        if let Some(held) = self.down.take() {
            if let Err(e) = let_go(&mut self.driver, &self.rig, held) {
                warn!("releasing the mouse button: {e}");
            }
        }
        self.driver.leave();
    }

    fn rest(&mut self) -> Option<Duration> {
        // MouseDown and MouseUp can be separate jobs. Continue observing
        // the press window even with an empty queue or an idle driver.
        if let Some(share) = self.down.as_ref().and_then(|b| b.sharing.clone()) {
            if share.check().is_err() {
                self.let_go();
                self.driver.end();
                self.rig.hint.finish(self.rig.clock, true);
            } else {
                self.driver.rest(self.rig.user());
                return Some(LOOK);
            }
        }
        self.driver.rest(self.rig.user())
    }

    fn run(&mut self, job: &Job) -> (ActionStatus, Option<String>) {
        let idle = matches!(job.action, Action::Wait { .. });
        // A final, exact application lookup has no screen coordinates.
        // Keep the frame, takeover, dispatch and substantial change checks,
        // but allow a blinking caret. Provisional launches remain pixel strict.
        let by_name = matches!(
            &job.action,
            Action::LaunchApp {
                app: MacApp::Installed(_) | MacApp::DefaultBrowser
            }
        ) && job.id.starts_with("direct-check-open-");
        let strict =
            job.strict_frame && !idle && !by_name && !matches!(job.action, Action::MouseUp { .. });
        self.timing.my_epoch = job.epoch;
        self.timing.authorized_app = None;
        self.timing.sharing = self.down.as_ref().and_then(|b| b.sharing.clone());
        self.timing.strict_frame = job
            .frame_seq
            .filter(|_| strict)
            .map(|seq| (self.rig.hint.clone(), seq));
        let planned = if self.timing.cancelled() {
            Ok(())
        } else {
            self.rig.watch.acting(&job.id, &job.action);
            self.plan(job)
        };
        self.driver.inner.start_action(self.timing.clone());
        let mut ctx = Ctx {
            driver: &mut self.driver,
            rig: &self.rig,
            crop: job.crop.as_ref(),
            timing: &self.timing,
            pace: &self.pace,
            frame_seq: job.frame_seq.filter(|_| !idle),
            since: None,
            at: None,
            down: &mut self.down,
        };
        let res = (|| -> anyhow::Result<()> {
            ctx.check()?;
            planned?;
            if strict && job.frame_seq.is_none() {
                return Err(Refused::stale("strict action requires frame_seq").into());
            }
            // Give the user a chance to stop each action in a batch before
            // borrowing input or changing focus. Never delay a release.
            if !idle && ctx.down.is_none() && !matches!(job.action, Action::MouseUp { .. }) {
                ctx.wait(self.pace.before_action)?;
                ctx.check()?;
            }
            // If there is only one pointer, the user has to be done with it before it moves.
            if !idle && !self.rig.takeover.apart() {
                ctx.my_turn()?;
            }
            #[cfg(all(feature = "native", target_os = "macos"))]
            if job.id.starts_with("direct-doc-save-") {
                let proof = crate::hand::document::before_save(&ctx.rig.hint)?;
                ctx.keyboard()?;
                ctx.rig.keep_off.keyboard()?;
                ctx.check()?;
                proof.check()?;
                ctx.rig.watch.typed();
                anyhow::ensure!(
                    ctx.driver.chord(&["super".into()], &["s".into()])?,
                    "document save interrupted"
                );
                return proof.saved(ctx.timing);
            }
            ctx.run(&job.action)
        })();
        let cancelled = ctx.cancelled();
        // If a later press of a multiple click was refused, the first one
        // already reached the application. Give back focus and do not tell
        // the model that nothing ran.
        if let Some(share) = &self.timing.sharing {
            if share.sent.load(Ordering::SeqCst)
                && matches!(
                    res.as_ref().err().and_then(|e| e.downcast_ref::<Refused>()),
                    Some(Refused(ActionStatus::Stale, _))
                )
            {
                share.yielded.store(true, Ordering::SeqCst);
            }
        }
        // Even a stale MouseUp must release our own button. A rejected
        // MouseDown never transferred ownership, so there is nothing to undo.
        if (res.is_err() || cancelled) && self.down.is_some() {
            self.let_go();
        }
        if !idle || self.timing.yielded() {
            self.driver.end();
        }
        if res.is_err() && self.timing.yielded() {
            self.driver.leave();
            return self.yield_to_user();
        }
        let e = match res {
            Ok(()) if cancelled => {
                let why = "cancelled while running".into();
                return (ActionStatus::Cancelled, Some(why));
            }
            Ok(()) => return (ActionStatus::Done, None),
            Err(e) => e,
        };
        match e.downcast::<Refused>() {
            Ok(Refused(status, why)) => (status, Some(why)),
            Err(e) if cancelled => (ActionStatus::Cancelled, Some(format!("{e:#}"))),
            Err(e) => (ActionStatus::Failed, Some(format!("{e:#}"))),
        }
    }
}

impl Executor {
    /// Starts the executor thread. `make_driver` runs on that thread.
    pub fn spawn<F>(
        make_driver: F,
        rig: Rig,
        results: tokio::sync::mpsc::UnboundedSender<ActionResult>,
    ) -> anyhow::Result<Self>
    where
        F: FnOnce() -> anyhow::Result<Box<dyn InputDriver>> + Send + 'static,
    {
        Self::spawn_with_speed(make_driver, rig, results, ActionSpeed::Balanced)
    }

    /// Like [`Self::spawn`], with one speed for the executor and its live driver.
    pub fn spawn_with_speed<F>(
        make_driver: F,
        rig: Rig,
        results: tokio::sync::mpsc::UnboundedSender<ActionResult>,
        speed: ActionSpeed,
    ) -> anyhow::Result<Self>
    where
        F: FnOnce() -> anyhow::Result<Box<dyn InputDriver>> + Send + 'static,
    {
        let (tx, rx) = mpsc::channel::<Order>();
        let epoch = Arc::new(AtomicU64::new(0));
        let load = Arc::new(Load {
            jobs: Mutex::new(0),
            watch: rig.watch.clone(),
        });
        let (ep, ld) = (epoch.clone(), load.clone());
        let (ready_tx, ready_rx) = mpsc::channel();
        let worker = std::thread::Builder::new()
            .name("executor".into())
            .spawn(move || {
                let mut hands = match make_driver() {
                    Ok(mut inner) => {
                        if rig.takeover.apart() {
                            inner.watch_frames(&rig.hint);
                        }
                        if rig.keep_off.enabled() {
                            inner.protect(rig.keep_off.clone());
                        }
                        let _ = ready_tx.send(Ok(()));
                        Hands {
                            driver: Marked {
                                inner,
                                takeover: rig.takeover.clone(),
                                clock: rig.clock,
                                keys: 0,
                            },
                            rig,
                            timing: ActionTiming {
                                speed,
                                epoch: ep,
                                ..Default::default()
                            },
                            pace: Pace::new(speed),
                            down: None,
                        }
                    }
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        return;
                    }
                };
                let mut nap = None;
                let mut gone = None;
                loop {
                    let order = match nap {
                        None => rx.recv().ok(),
                        Some(t) => match rx.recv_timeout(t) {
                            Err(mpsc::RecvTimeoutError::Timeout) => {
                                nap = hands.rest();
                                continue;
                            }
                            order => order.ok(),
                        },
                    };
                    nap = Some(LOOK);
                    let job = match order {
                        Some(Order::Run(job)) => job,
                        Some(Order::LetGo { escape }) => {
                            if escape {
                                hands.driver.inner.discard_stop_key();
                            }
                            hands.let_go();
                            continue;
                        }
                        Some(Order::Quit(tell)) => {
                            gone = Some(tell);
                            break;
                        }
                        None => break,
                    };
                    let (status, error) = hands.run(&job);
                    debug!(id = %job.id, kind = job.action.kind(), ?status, "action finished");
                    let hint = &hands.rig.hint;
                    let refresh = matches!(status, ActionStatus::Done | ActionStatus::Stale)
                        || error.as_deref() == Some(PARTIAL_INPUT);
                    let (ts_us, after) = hint.finish(hands.rig.clock, refresh);
                    let r = ActionResult {
                        action_id: job.id,
                        status,
                        error,
                        ts_us,
                        after_frame_seq: Some(after),
                    };
                    // The network loop may already be shutting down.
                    hands.rig.watch.result(&r);
                    let sent = results.send(r).is_ok();
                    ld.done();
                    if !sent {
                        break;
                    }
                }
                hands.let_go();
                drop(hands);
                if let Some(tell) = gone {
                    let _ = tell.send(());
                }
            })?
            .thread()
            .clone();
        ready_rx
            .recv()
            .map_err(|_| anyhow::anyhow!("executor thread died"))??;
        Ok(Self {
            tx,
            worker,
            epoch,
            load,
        })
    }

    /// Queues an action. `frame_seq` is the frame the model decided on (enables
    /// the stale-frame guard).
    pub fn submit(&self, id: String, action: Action, frame_seq: Option<u32>) {
        self.submit_job(id, action, frame_seq, None, false);
    }

    /// Require the source frame and reject even a single changed cell before input.
    pub(crate) fn submit_strict(&self, id: String, action: Action, frame_seq: Option<u32>) {
        self.submit_job(id, action, frame_seq, None, true);
    }

    /// Queues an action whose points are pixels of `crop`.
    pub fn submit_in_crop(
        &self,
        id: String,
        action: Action,
        frame_seq: Option<u32>,
        crop: CropInfo,
    ) {
        self.submit_job(id, action, frame_seq, Some(crop), false);
    }

    fn submit_job(
        &self,
        id: String,
        action: Action,
        frame_seq: Option<u32>,
        crop: Option<CropInfo>,
        strict_frame: bool,
    ) {
        let epoch = self.epoch.load(Ordering::SeqCst);
        self.load.add();
        let job = Job {
            id,
            action,
            frame_seq,
            strict_frame,
            crop,
            epoch,
        };
        if self.tx.send(Order::Run(job)).is_err() {
            self.load.done();
        }
    }

    /// Cancels everything queued or running.
    pub fn cancel_all(&self) {
        self.cancel_input(false);
    }

    pub(crate) fn cancel_input(&self, escape: bool) {
        self.epoch.fetch_add(1, Ordering::SeqCst);
        self.worker.unpark();
        let _ = self.tx.send(Order::LetGo { escape });
    }

    /// Ends the thread. Afterwards no key or button is down any more, and the user has their
    /// cursor and their keyboard. The process should not end before that.
    pub async fn quit(&self) {
        self.cancel_all();
        let (tell, gone) = oneshot::channel();
        if self.tx.send(Order::Quit(tell)).is_ok() {
            let _ = gone.await;
        }
    }

    /// Whether anything is queued or running.
    pub fn busy(&self) -> bool {
        *self.load.jobs() > 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::DryRunDriver;
    use crate::takeover::{spawn_poller, InputProbe, InputSample, Trip};
    use crate::watch::Unwatched;
    use kotodama_proto::Size;
    use std::sync::Mutex;

    /// Driver that shares its log with the test.
    struct Shared(Arc<Mutex<DryRunDriver>>);
    impl InputDriver for Shared {
        fn launch_app(&mut self, app: MacApp) -> anyhow::Result<()> {
            self.0.lock().unwrap().launch_app(app)
        }
        fn input_target(
            &mut self,
            points: &[Point],
            _: User,
            _: Option<u32>,
        ) -> anyhow::Result<Option<crate::takeover::InputTarget>> {
            // A Retina display with its origin left of the primary. Two windows
            // meet at desktop x=400. The keyboard belongs to the left window.
            let left = points.is_empty() || points.iter().any(|&p| self.to_os(p).0 < 400);
            let right = points.iter().any(|&p| self.to_os(p).0 >= 400);
            let keys = points.is_empty();
            Ok(Some(Box::new(move |input| match input {
                crate::takeover::Interaction::Keyboard => left,
                crate::takeover::Interaction::Pointer { at: (x, _), .. } => {
                    !keys && if x < 400 { left } else { right }
                }
            })))
        }

        fn to_os(&self, p: Point) -> (i32, i32) {
            (p.x / 2 - 100, p.y / 2 + 40)
        }
        fn move_to(&mut self, p: Point) -> anyhow::Result<()> {
            self.0.lock().unwrap().move_to(p)
        }
        fn button(&mut self, b: MouseButton, d: Dir) -> anyhow::Result<()> {
            self.0.lock().unwrap().button(b, d)
        }
        fn scroll(&mut self, dx: i32, dy: i32) -> anyhow::Result<()> {
            self.0.lock().unwrap().scroll(dx, dy)
        }
        fn key(&mut self, k: &str, d: Dir) -> anyhow::Result<()> {
            self.0.lock().unwrap().key(k, d)
        }
        fn text(&mut self, s: &str) -> anyhow::Result<usize> {
            self.0.lock().unwrap().text(s)
        }
        fn pass(&mut self, p: Point) -> anyhow::Result<()> {
            self.0.lock().unwrap().pass(p)
        }
        fn cursor(&mut self) -> anyhow::Result<Option<Point>> {
            self.0.lock().unwrap().cursor()
        }
        // As if the user pressed Esc just then.
        fn stopped(&mut self) -> bool {
            let log = &self.0.lock().unwrap().log;
            log.last().is_some_and(|l| l == "text stop me")
        }
    }

    type Setup = (
        Executor,
        Arc<Mutex<DryRunDriver>>,
        tokio::sync::mpsc::UnboundedReceiver<ActionResult>,
        Arc<FrameHint>,
    );

    fn setup() -> Setup {
        setup_with(|_, _| {})
    }

    fn setup_with(init: impl FnOnce(&mut Rig, &Arc<Mutex<DryRunDriver>>)) -> Setup {
        setup_at(ActionSpeed::Balanced, init)
    }

    fn setup_at(
        speed: ActionSpeed,
        init: impl FnOnce(&mut Rig, &Arc<Mutex<DryRunDriver>>),
    ) -> Setup {
        let log = Arc::new(Mutex::new(DryRunDriver::new(false)));
        let l2 = log.clone();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let hint = Arc::new(FrameHint::default());
        let mut rig = rig(hint.clone(), Arc::new(Unwatched), false);
        init(&mut rig, &log);
        let ex = Executor::spawn_with_speed(
            move || Ok(Box::new(Shared(l2)) as Box<dyn InputDriver>),
            rig,
            tx,
            speed,
        )
        .unwrap();
        (ex, log, rx, hint)
    }

    fn rig(hint: Arc<FrameHint>, watch: Arc<dyn Watch>, glide: bool) -> Rig {
        Rig {
            geometry: StreamGeometry::new(Size::new(2000, 1000), Size::new(1000, 500)),
            clock: SessionClock::start(),
            hint,
            takeover: Arc::new(Takeover::default()),
            watch,
            glide,
            keep_off: Default::default(),
        }
    }

    fn virtual_click(x: i32) -> Action {
        Action::Click {
            at: Some(Point::new(x, 30)),
            button: MouseButton::Left,
            count: 1,
            modifiers: vec![],
        }
    }

    #[tokio::test]
    async fn launch_app_accepts_only_direct_navigation_and_dry_run_only_logs() {
        let (ex, log, mut rx, hint) = setup();
        let launch = Action::LaunchApp {
            app: MacApp::TextEdit,
        };
        for id in [
            "ordinary",
            "direct-check-read-scroll-1",
            "direct-check-nav",
            "model-direct-check-nav-1",
            "DIRECT-CHECK-NAV-2",
        ] {
            ex.submit(id.into(), launch.clone(), None);
            let r = rx.recv().await.unwrap();
            assert_eq!(
                (r.action_id.as_str(), r.status),
                (id, ActionStatus::Blocked)
            );
        }
        ex.submit_in_crop(
            "direct-check-nav-5".into(),
            launch.clone(),
            None,
            test_crop(),
        );
        assert_eq!(rx.recv().await.unwrap().status, ActionStatus::Blocked);
        assert!(log.lock().unwrap().log.is_empty());
        ex.submit_strict("direct-check-nav-6".into(), launch, Some(hint.reserve(1)));
        ex.submit(
            "ordinary".into(),
            Action::TypeText { text: "ok".into() },
            None,
        );
        ex.submit(
            "direct-check-read-scroll-7".into(),
            Action::Scroll {
                at: None,
                direction: ScrollDirection::Down,
                amount: 1,
            },
            None,
        );
        for _ in 0..3 {
            assert_eq!(rx.recv().await.unwrap().status, ActionStatus::Done);
        }
        assert_eq!(
            log.lock().unwrap().log,
            ["launch_app TextEdit", "text ok", "scroll 0 1"]
        );
        assert!(hint.force.load(Ordering::SeqCst));
        ex.quit().await;
    }

    #[tokio::test]
    async fn installed_apps_require_the_separate_strict_final_command_route() {
        let (ex, log, mut rx, hint) = setup();
        for app in [
            MacApp::Installed("Test Editor".into()),
            MacApp::DefaultBrowser,
        ] {
            let launch = Action::LaunchApp { app };
            for id in [
                "direct-check-nav-1",
                "direct-check-open-",
                "direct-check-open-1a",
                "direct-1",
            ] {
                ex.submit_strict(id.into(), launch.clone(), Some(hint.reserve(1)));
                assert_eq!(rx.recv().await.unwrap().status, ActionStatus::Blocked);
            }
            ex.submit(
                "direct-check-open-1".into(),
                launch.clone(),
                Some(hint.reserve(1)),
            );
            assert_eq!(rx.recv().await.unwrap().status, ActionStatus::Blocked);
            ex.submit_strict("direct-check-open-2".into(), launch, Some(hint.reserve(1)));
            assert_eq!(rx.recv().await.unwrap().status, ActionStatus::Done);
        }
        assert_eq!(
            log.lock().unwrap().log,
            ["launch_app Test Editor", "launch_app 默认浏览器"]
        );
        ex.quit().await;
    }

    #[tokio::test]
    async fn launch_app_respects_frame_and_cancel_boundaries() {
        let (ex, log, mut rx, hint) = setup();
        let launch = Action::LaunchApp { app: MacApp::Notes };
        let seq = hint.reserve(1);
        hint.mark_any_change();
        ex.submit_strict("direct-check-nav-1".into(), launch.clone(), Some(seq));
        assert_eq!(rx.recv().await.unwrap().status, ActionStatus::Stale);
        ex.submit("wait".into(), Action::Wait { duration_ms: 5000 }, None);
        ex.submit("direct-check-nav-2".into(), launch.clone(), None);
        ex.cancel_all();
        for _ in 0..2 {
            assert_eq!(rx.recv().await.unwrap().status, ActionStatus::Cancelled);
        }
        assert!(log.lock().unwrap().log.is_empty());
        ex.submit(
            "direct-check-nav-3".into(),
            launch.clone(),
            Some(hint.reserve(2)),
        );
        assert_eq!(rx.recv().await.unwrap().status, ActionStatus::Blocked);
        ex.submit_strict("direct-check-nav-4".into(), launch.clone(), None);
        assert_eq!(rx.recv().await.unwrap().status, ActionStatus::Blocked);
        ex.submit_strict(
            "direct-check-nav-u".into(),
            launch.clone(),
            Some(hint.reserve(3)),
        );
        assert_eq!(rx.recv().await.unwrap().status, ActionStatus::Blocked);
        ex.submit_strict("direct-check-nav-5".into(), launch, Some(hint.reserve(4)));
        assert_eq!(rx.recv().await.unwrap().status, ActionStatus::Done);
        assert_eq!(log.lock().unwrap().log, ["launch_app Notes"]);
        ex.quit().await;
    }

    #[tokio::test]
    async fn a_fresh_final_launch_distinguishes_send_from_an_intervention() {
        use crate::takeover::{Detector, Held, InputSample, TakeoverConfig};
        let hand = Arc::new(Takeover::connected(true));
        let (ex, log, mut rx, hint) = setup_with(|r, _| r.takeover = hand.clone());
        let mut detector = Detector::default();
        let mut poll = |at, held| {
            detector.poll(
                InputSample {
                    theirs: held,
                    ..Default::default()
                },
                at,
                &hand,
                false,
                &TakeoverConfig::default(),
            );
        };
        let launch = Action::LaunchApp {
            app: MacApp::Installed("Reader".into()),
        };
        for (i, input) in [
            Held {
                key: true,
                end: true,
                ..Held::default()
            },
            Held {
                button: true,
                ..Held::default()
            },
        ]
        .into_iter()
        .enumerate()
        {
            let now = (i as u64 + 1) * 100;
            poll(now, input);
            hand.submitted(now + 1);
            poll(now + 2, Held::default());
            // The send gesture still protects other, pixel-based decisions.
            let any: crate::takeover::InputTarget = Box::new(|_| true);
            assert!(hand.disturbed(&any, now + 3));
            ex.submit_strict(
                format!("direct-check-open-{i}"),
                launch.clone(),
                Some(hint.reserve(now + 3)),
            );
            assert_eq!(rx.recv().await.unwrap().status, ActionStatus::Done);
        }
        ex.submit_strict(
            "direct-check-open-3".into(),
            launch.clone(),
            Some(hint.reserve(200)),
        );
        assert_eq!(rx.recv().await.unwrap().status, ActionStatus::Stale);
        hand.pointer_input((700, 95), None, 205);
        ex.submit_strict(
            "direct-check-open-4".into(),
            launch,
            Some(hint.reserve(204)),
        );
        let r = rx.recv().await.unwrap();
        assert_eq!(r.status, ActionStatus::Stale);
        assert_eq!(r.error.as_deref(), Some(USER_INPUT));
        // A fresh desktop long after the hand went quiet does not
        // authorize a delayed tool call from the interrupted request.
        ex.submit_strict(
            "direct-check-open-5".into(),
            Action::LaunchApp {
                app: MacApp::Installed("Reader".into()),
            },
            Some(hint.reserve(20_000_000)),
        );
        let delayed = rx.recv().await.unwrap();
        assert_eq!(delayed.status, ActionStatus::Stale);
        assert_eq!(delayed.error.as_deref(), Some(USER_INPUT));
        assert_eq!(
            log.lock().unwrap().log,
            ["launch_app Reader", "launch_app Reader"]
        );
        ex.quit().await;
    }

    #[tokio::test]
    async fn launch_app_yields_even_to_input_in_another_window() {
        let model = Arc::new(Takeover::connected(true));
        let clock = SessionClock::start();
        let (ex, log, mut rx, hint) = setup_with(|r, _| {
            r.takeover = model.clone();
            r.clock = clock;
        });
        let seq = hint.reserve(clock.now_us());
        model.pointer_input((900, 200), None, clock.now_us());
        let launch = Action::LaunchApp {
            app: MacApp::Finder,
        };
        ex.submit_strict("direct-check-nav-1".into(), launch.clone(), Some(seq));
        let r = rx.recv().await.unwrap();
        assert_eq!(r.status, ActionStatus::Stale);
        assert_eq!(r.error.as_deref(), Some(USER_INPUT));
        assert!(log.lock().unwrap().log.is_empty());
        ex.submit_strict(
            "direct-check-nav-2".into(),
            launch,
            Some(hint.reserve(clock.now_us())),
        );
        assert_eq!(rx.recv().await.unwrap().status, ActionStatus::Done);
        assert_eq!(log.lock().unwrap().log, ["launch_app Finder"]);
        ex.quit().await;
    }

    #[tokio::test]
    async fn launch_app_never_switches_focus_mid_drag() {
        let (ex, log, mut rx, hint) = setup();
        ex.submit(
            "down".into(),
            Action::MouseDown {
                button: MouseButton::Left,
            },
            None,
        );
        ex.submit_strict(
            "direct-check-nav-1".into(),
            Action::LaunchApp {
                app: MacApp::Safari,
            },
            Some(hint.reserve(1)),
        );
        assert_eq!(rx.recv().await.unwrap().status, ActionStatus::Done);
        assert_eq!(rx.recv().await.unwrap().status, ActionStatus::Blocked);
        assert_eq!(
            log.lock().unwrap().log,
            ["button left press", "button left release"]
        );
        ex.quit().await;
    }

    #[tokio::test]
    async fn same_window_yields_once_then_only_a_new_image_can_click() {
        struct Cover {
            model: Arc<Takeover>,
            clock: SessionClock,
            once: AtomicBool,
            yielded: AtomicU32,
            pressed: AtomicU32,
        }
        impl Watch for Cover {
            fn make_way(&self, _: Point) -> bool {
                if !self.once.swap(true, Ordering::SeqCst) {
                    self.model
                        .pointer_input((-80, 200), None, self.clock.now_us());
                }
                true
            }
            fn yielding(&self) {
                self.yielded.fetch_add(1, Ordering::SeqCst);
            }
            fn pressed(&self, _: Point) {
                self.pressed.fetch_add(1, Ordering::SeqCst);
            }
        }
        let clock = SessionClock::start();
        let model = Arc::new(Takeover::connected(true));
        let watch = Arc::new(Cover {
            model: model.clone(),
            clock,
            once: AtomicBool::new(false),
            yielded: AtomicU32::new(0),
            pressed: AtomicU32::new(0),
        });
        let (ex, log, mut rx, hint) = setup_with(|r, _| {
            r.takeover = model.clone();
            r.clock = clock;
            r.watch = watch.clone();
        });
        let old = hint.reserve(clock.now_us());
        ex.submit("first".into(), virtual_click(130), Some(old));
        ex.submit_strict("queued".into(), virtual_click(140), Some(old));
        ex.submit("other".into(), virtual_click(810), Some(old));
        for id in ["first", "queued"] {
            let r = rx.recv().await.unwrap();
            assert_eq!((r.action_id.as_str(), r.status), (id, ActionStatus::Stale));
            assert_eq!(r.error.as_deref(), Some(USER_INPUT));
            assert_eq!(r.after_frame_seq, Some(old + 1));
            assert!(r.ts_us >= 250_000, "no resampling during the gesture");
        }
        assert_eq!(watch.yielded.load(Ordering::SeqCst), 1);
        assert_eq!(rx.recv().await.unwrap().status, ActionStatus::Done);
        assert_eq!(watch.pressed.load(Ordering::SeqCst), 1);
        assert_eq!(
            log.lock().unwrap().log,
            ["move 260 60", "move 1620 60", "button left click"]
        );
        assert!(hint.force.load(Ordering::SeqCst));
        assert!(!model.held(clock.now_us()) && !model.awaiting_cancel());
        assert_eq!(ex.epoch.load(Ordering::SeqCst), 0);
        // Encoding finished late. A different frame number is not evidence
        // that capture *started* after the user's pause.
        let during = hint.reserve(10);
        let fresh = hint.reserve(clock.now_us());
        ex.submit("late".into(), virtual_click(155), Some(during));
        ex.submit_in_crop(
            "old-crop".into(),
            virtual_click(4),
            Some(fresh),
            test_crop(),
        );
        ex.submit("missing".into(), virtual_click(170), None);
        ex.submit_strict("fresh".into(), virtual_click(201), Some(fresh));
        for _ in 0..3 {
            assert_eq!(rx.recv().await.unwrap().status, ActionStatus::Stale);
        }
        assert_eq!(rx.recv().await.unwrap().status, ActionStatus::Done);
        assert_eq!(watch.pressed.load(Ordering::SeqCst), 2);
        assert_eq!(
            &log.lock().unwrap().log[3..],
            ["move 402 60", "button left click"]
        );
        ex.quit().await;
    }

    #[tokio::test]
    async fn an_interrupted_drag_releases_only_the_model_button_and_stops_moving() {
        struct Grab(Arc<Takeover>, SessionClock, AtomicU32);
        impl Watch for Grab {
            fn moved(&self, _: Point) {
                if self.2.fetch_add(1, Ordering::SeqCst) == 1 {
                    self.0.pointer_input((750, 20), None, self.1.now_us());
                }
            }
        }
        let model = Arc::new(Takeover::new(true));
        let (ex, log, mut rx, hint) = setup_with(|r, _| {
            r.takeover = model.clone();
            r.watch = Arc::new(Grab(model.clone(), r.clock, AtomicU32::new(0)));
        });
        ex.submit(
            "drag".into(),
            Action::Drag {
                from: Point::new(10, 0),
                to: Point::new(850, 0),
                modifiers: vec!["shift".into()],
            },
            Some(hint.reserve(0)),
        );
        let r = rx.recv().await.unwrap();
        assert_eq!(r.status, ActionStatus::Cancelled);
        assert_eq!(r.error.as_deref(), Some(PARTIAL_INPUT));
        assert_eq!(
            log.lock().unwrap().log,
            [
                "move 20 0",
                "key shift press",
                "button left press",
                "move 160 0",
                "button left release",
                "key shift release",
            ]
        );
        ex.quit().await;
    }

    #[tokio::test]
    async fn manual_input_releases_a_loan_even_between_jobs() {
        let model = Arc::new(Takeover::new(true));
        let clock = SessionClock::start();
        let (ex, log, mut rx, hint) = setup_with(|r, log| {
            r.takeover = model.clone();
            r.clock = clock;
            log.lock().unwrap().pos = Some(Point::new(30, 30));
        });
        ex.submit(
            "down".into(),
            Action::MouseDown {
                button: MouseButton::Left,
            },
            Some(hint.reserve(0)),
        );
        assert_eq!(rx.recv().await.unwrap().status, ActionStatus::Done);
        model.pointer_input((60, 60), None, clock.now_us());
        tokio::time::timeout(Duration::from_secs(1), async {
            while log.lock().unwrap().log.len() < 2 {
                tokio::time::sleep(LOOK).await;
            }
        })
        .await
        .unwrap();
        ex.quit().await;
        assert_eq!(
            log.lock().unwrap().log,
            ["button left press", "button left release"]
        );
    }

    #[tokio::test]
    async fn stop_during_a_local_handoff_never_schedules_an_auto_resume() {
        struct Notice(tokio::sync::mpsc::UnboundedSender<()>);
        impl Watch for Notice {
            fn yielding(&self) {
                self.0.send(()).unwrap();
            }
        }
        let (tx, mut notice) = tokio::sync::mpsc::unbounded_channel();
        let model = Arc::new(Takeover::connected(true));
        let (ex, log, mut rx, hint) = setup_with(|r, _| {
            r.takeover = model.clone();
            r.watch = Arc::new(Notice(tx));
        });
        model.pointer_input((-50, 30), None, 500_000);
        ex.submit("held".into(), virtual_click(10), Some(hint.reserve(1)));
        tokio::time::timeout(Duration::from_secs(2), notice.recv())
            .await
            .unwrap()
            .unwrap();
        model.stopping("user_stop");
        ex.cancel_all();
        assert_eq!(rx.recv().await.unwrap().status, ActionStatus::Cancelled);
        assert!(!hint.force.load(Ordering::SeqCst));
        assert!(model.awaiting_cancel());
        assert!(model.acknowledged("user_stop"));
        ex.quit().await;
        assert!(log.lock().unwrap().log.is_empty());
    }

    #[tokio::test]
    async fn typing_intervention_drops_the_suffix_without_inviting_a_replay() {
        struct Typed(Arc<Takeover>, SessionClock, AtomicU32);
        impl Watch for Typed {
            fn typed(&self) {
                if self.2.fetch_add(1, Ordering::SeqCst) == 1 {
                    let mut s = InputSample::default();
                    s.theirs.key = true;
                    s.theirs.letter = true;
                    crate::takeover::Detector::default().poll(
                        s,
                        self.1.now_us(),
                        &self.0,
                        true,
                        &Default::default(),
                    );
                }
            }
        }
        let (ex, log, mut rx, hint) = setup_with(|r, _| {
            r.takeover = Arc::new(Takeover::new(true));
            r.watch = Arc::new(Typed(r.takeover.clone(), r.clock, AtomicU32::new(0)));
        });
        let prefix = "甲".repeat(32);
        ex.submit(
            "type".into(),
            Action::TypeText {
                text: format!("{prefix}乙"),
            },
            Some(hint.reserve(0)),
        );
        let r = rx.recv().await.unwrap();
        assert_eq!(r.status, ActionStatus::Cancelled);
        assert_eq!(r.error.as_deref(), Some(PARTIAL_INPUT));
        assert!(hint.force.load(Ordering::SeqCst));
        ex.quit().await;
        assert_eq!(log.lock().unwrap().log, [format!("text {prefix}")]);
    }

    #[tokio::test]
    async fn speeds_keep_unicode_shortcuts_and_drag_endpoints() {
        let text = "你🙂e\u{301}".repeat(9);
        for (speed, chunks, steps) in [
            (ActionSpeed::Deliberate, 36, 24),
            (ActionSpeed::Balanced, 2, 12),
            (ActionSpeed::Fast, 1, 6),
        ] {
            let (ex, log, mut rx, _) = setup_at(speed, |_, _| {});
            let start = Instant::now();
            ex.submit("text".into(), Action::TypeText { text: text.clone() }, None);
            ex.submit(
                "keys".into(),
                Action::Key {
                    combo: "ctrl+s".into(),
                    repeat: 2,
                },
                None,
            );
            ex.submit(
                "drag".into(),
                Action::Drag {
                    from: Point::new(0, 0),
                    to: Point::new(120, 60),
                    modifiers: vec![],
                },
                None,
            );
            for id in ["text", "keys", "drag"] {
                let r = rx.recv().await.unwrap();
                assert_eq!((r.action_id.as_str(), r.status), (id, ActionStatus::Done));
            }
            if speed == ActionSpeed::Deliberate {
                assert!(start.elapsed() >= Duration::from_millis(3 * 120 + 36 * 16));
            }
            let d = log.lock().unwrap();
            let typed: String = d.log[..chunks]
                .iter()
                .map(|l| l.strip_prefix("text ").unwrap())
                .collect();
            assert_eq!(typed, text);
            assert_eq!(
                d.log[chunks..chunks + 6],
                ["key ctrl press", "key s click", "key ctrl release"].repeat(2)
            );
            let drag = &d.log[chunks + 6..];
            assert_eq!(drag.len(), steps + 3);
            assert_eq!(drag[..2], ["move 0 0", "button left press"]);
            assert_eq!(drag[steps + 1..], ["move 240 120", "button left release"]);
        }
    }

    #[tokio::test]
    async fn stopping_a_slow_batch_prevents_the_next_click_and_text() {
        let (ex, log, mut rx, _) = setup_at(ActionSpeed::Deliberate, |_, _| {});
        ex.submit(
            "click".into(),
            Action::Click {
                at: Some(Point::new(2, 3)),
                button: MouseButton::Left,
                count: 2,
                modifiers: vec!["shift".into()],
            },
            None,
        );
        ex.submit(
            "text".into(),
            Action::TypeText {
                text: "never".into(),
            },
            None,
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
        ex.cancel_all();
        for _ in 0..2 {
            assert_eq!(rx.recv().await.unwrap().status, ActionStatus::Cancelled);
        }
        assert!(log.lock().unwrap().log.is_empty());
        ex.submit("next".into(), Action::TypeText { text: "好".into() }, None);
        assert_eq!(rx.recv().await.unwrap().status, ActionStatus::Done);
        assert_eq!(log.lock().unwrap().log, ["text 好"]);
    }

    #[tokio::test]
    async fn a_driver_cancelled_before_down_never_releases_the_users_mouse() {
        struct Interrupted {
            stop: Arc<Mutex<Option<Executor>>>,
            released: Arc<AtomicBool>,
        }
        impl InputDriver for Interrupted {
            fn button(&mut self, _: MouseButton, dir: Dir) -> anyhow::Result<()> {
                if dir == Dir::Press {
                    self.stop.lock().unwrap().take().unwrap().cancel_all();
                    anyhow::bail!("cancelled while waiting for the user's mouse");
                }
                self.released.store(true, Ordering::SeqCst);
                Ok(())
            }
            fn move_to(&mut self, _: Point) -> anyhow::Result<()> {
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
        let stop = Arc::new(Mutex::new(None));
        let released = Arc::new(AtomicBool::new(false));
        let driver = Interrupted {
            stop: stop.clone(),
            released: released.clone(),
        };
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let ex = Executor::spawn(
            move || Ok(Box::new(driver)),
            rig(Default::default(), Arc::new(Unwatched), false),
            tx,
        )
        .unwrap();
        *stop.lock().unwrap() = Some(ex.clone());
        ex.submit(
            "down".into(),
            Action::MouseDown {
                button: MouseButton::Left,
            },
            None,
        );
        assert_eq!(rx.recv().await.unwrap().status, ActionStatus::Cancelled);
        ex.quit().await;
        assert!(!released.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn cancel_during_unprotected_drag_releases_button_and_modifier_immediately() {
        #[derive(Default)]
        struct Stop(Mutex<Option<Executor>>);
        impl Watch for Stop {
            fn moved(&self, p: Point) {
                if p.x > 0 {
                    self.0.lock().unwrap().take().unwrap().cancel_all();
                }
            }
        }
        let stop = Arc::new(Stop::default());
        let (ex, log, mut rx, _) = setup_at(ActionSpeed::Deliberate, |r, _| r.watch = stop.clone());
        *stop.0.lock().unwrap() = Some(ex.clone());
        ex.submit(
            "drag".into(),
            Action::Drag {
                from: Point::new(0, 0),
                to: Point::new(120, 60),
                modifiers: vec!["shift".into()],
            },
            None,
        );
        assert_eq!(rx.recv().await.unwrap().status, ActionStatus::Cancelled);
        assert_eq!(
            log.lock().unwrap().log,
            [
                "move 0 0",
                "key shift press",
                "button left press",
                "move 10 5",
                "button left release",
                "key shift release",
            ]
        );
    }

    mod keep_off {
        use super::*;
        use crate::keep_off::Windows;

        type At = Option<(i32, i32)>;
        struct Fake<F>(Arc<Mutex<DryRunDriver>>, F);
        impl<F> Windows for Fake<F>
        where
            F: Fn(&DryRunDriver, At) -> anyhow::Result<Vec<u32>> + Send + Sync,
        {
            fn at(&self, at: (i32, i32)) -> anyhow::Result<Vec<u32>> {
                (self.1)(&self.0.lock().unwrap(), Some(at))
            }
            fn focused(&self) -> anyhow::Result<Vec<u32>> {
                (self.1)(&self.0.lock().unwrap(), None)
            }
        }

        fn desk(
            pids: &[u32],
            glide: bool,
            who: impl Fn(&DryRunDriver, At) -> anyhow::Result<Vec<u32>> + Send + Sync + 'static,
        ) -> Setup {
            setup_with(|rig, log| {
                log.lock().unwrap().pos = Some(Point::new(10, 20));
                rig.keep_off = KeepOff::fake(pids, Fake(log.clone(), who));
                rig.glide = glide;
            })
        }

        fn click(at: Option<Point>) -> Action {
            Action::Click {
                at,
                button: MouseButton::Left,
                count: 2,
                modifiers: vec![],
            }
        }

        fn drag() -> Action {
            Action::Drag {
                from: Point::new(10, 20),
                to: Point::new(130, 20),
                modifiers: vec![],
            }
        }

        fn scroll() -> Action {
            Action::Scroll {
                at: None,
                direction: ScrollDirection::Up,
                amount: 3,
            }
        }

        fn key() -> Action {
            Action::Key {
                combo: "return".into(),
                repeat: 3,
            }
        }

        fn hold() -> Action {
            Action::HoldKey {
                combo: "shift+a".into(),
                duration_ms: 10,
            }
        }

        #[tokio::test]
        async fn nothing_goes_to_a_protected_or_unknown_window() {
            let button = MouseButton::Left;
            let to = Point::new(10, 20);
            for unknown in [false, true] {
                let (ex, log, mut rx, _) = desk(&[7, 8], false, move |_, at| {
                    if unknown {
                        anyhow::bail!("no API")
                    }
                    Ok(if at.is_some() { vec![8] } else { vec![1, 7] })
                });
                for a in [
                    click(Some(to)),
                    click(None),
                    Action::MouseMove { to },
                    Action::MouseDown { button },
                    Action::MouseUp { button },
                    drag(),
                    scroll(),
                    Action::TypeText { text: "x".into() },
                    key(),
                    hold(),
                ] {
                    ex.submit(a.kind().into(), a, None);
                    let r = rx.recv().await.unwrap();
                    assert_eq!(r.status, ActionStatus::Failed, "{r:?}");
                    let why = if unknown {
                        "cannot determine"
                    } else {
                        "protected PID"
                    };
                    assert!(r.error.unwrap().contains(why));
                    assert!(log.lock().unwrap().log.is_empty());
                }
            }
        }

        #[tokio::test]
        async fn looks_in_os_units_and_accepts_a_known_desktop() {
            let (ex, log, mut rx, _) = desk(&[7], false, |_, at| {
                Ok(match at {
                    Some((-90, 60)) => vec![7],
                    Some((-80, 60)) => vec![],
                    _ => vec![2],
                })
            });
            for (action, status) in [
                (click(Some(Point::new(10, 20))), ActionStatus::Failed),
                (click(Some(Point::new(20, 20))), ActionStatus::Done),
                (key(), ActionStatus::Done),
            ] {
                ex.submit("a".into(), action, None);
                assert_eq!(rx.recv().await.unwrap().status, status);
            }
            assert_eq!(log.lock().unwrap().log.len(), 6);
        }

        #[tokio::test]
        async fn waits_for_the_keyboard_after_a_click() {
            for unknown in [false, true] {
                let asked = AtomicU64::new(0);
                let (ex, log, mut rx, _) = desk(&[7], false, move |_, _| {
                    match asked.fetch_add(1, Ordering::SeqCst) {
                        0..5 if unknown => anyhow::bail!("no window"),
                        0..5 => Ok(vec![7]),
                        _ => Ok(vec![2]),
                    }
                });
                ex.submit("a".into(), Action::TypeText { text: "x".into() }, None);
                assert_eq!(rx.recv().await.unwrap().status, ActionStatus::Done);
                assert_eq!(log.lock().unwrap().log, ["text x"]);
            }
        }

        #[tokio::test]
        async fn no_option_never_asks() {
            let (ex, _, mut rx, _) = desk(&[], false, |_, _| panic!("unexpected probe"));
            for action in [click(None), scroll(), key()] {
                ex.submit("a".into(), action, None);
                assert_eq!(rx.recv().await.unwrap().status, ActionStatus::Done);
            }
        }

        #[tokio::test]
        async fn stops_between_injections_and_releases_held_keys() {
            for (action, expected) in [
                (click(None), vec!["button left click"]),
                (scroll(), vec!["scroll 0 -1"]),
                (key(), vec!["key return click"]),
                (
                    Action::TypeText {
                        text: "字".repeat(100),
                    },
                    vec!["text 字"],
                ),
                (hold(), vec!["key shift press", "key shift release"]),
            ] {
                let (ex, log, mut rx, _) = desk(&[7], false, |d, _| {
                    Ok(vec![if d.log.is_empty() { 2 } else { 7 }])
                });
                ex.submit(action.kind().into(), action, None);
                let r = rx.recv().await.unwrap();
                assert_eq!(r.status, ActionStatus::Failed, "{r:?}");
                assert_eq!(log.lock().unwrap().log, expected);
            }
        }

        #[tokio::test]
        async fn a_window_comes_up_during_the_glide() {
            let (ex, log, mut rx, _) = desk(&[7], true, |d, _| {
                Ok(vec![if d.pos == Some(Point::new(10, 20)) {
                    2
                } else {
                    7
                }])
            });
            ex.submit("glide".into(), click(Some(Point::new(70, 40))), None);
            assert_eq!(rx.recv().await.unwrap().status, ActionStatus::Failed);
            assert!(log.lock().unwrap().log.is_empty());
        }

        #[tokio::test]
        async fn a_window_comes_up_on_the_way_or_at_the_drop() {
            for drop in [false, true] {
                let (ex, log, mut rx, _) = desk(&[7], false, move |d, at| {
                    let on_way = at == Some((-60, 60));
                    let covered = d.pos == Some(Point::new(260, 40)) && at == Some((30, 60));
                    Ok(vec![if (drop && covered) || (!drop && on_way) {
                        7
                    } else {
                        2
                    }])
                });
                ex.submit("drag".into(), drag(), None);
                assert_eq!(rx.recv().await.unwrap().status, ActionStatus::Failed);
                let d = log.lock().unwrap();
                assert_eq!(d.log[1], "button left press");
                assert_eq!(d.log.last().unwrap(), "button left release");
                assert_eq!(
                    d.pos,
                    Some(if drop {
                        Point::new(20, 40)
                    } else {
                        Point::new(60, 40)
                    })
                );
            }
        }

        #[tokio::test]
        async fn a_cancelled_mouse_down_also_releases_somewhere_safe() {
            let (ex, log, mut rx, _) = desk(&[7], false, |d, at| {
                Ok(vec![if !d.log.is_empty() && at == Some((-95, 50)) {
                    7
                } else {
                    2
                }])
            });
            ex.submit(
                "down".into(),
                Action::MouseDown {
                    button: MouseButton::Left,
                },
                None,
            );
            assert_eq!(rx.recv().await.unwrap().status, ActionStatus::Done);
            ex.quit().await;
            assert_eq!(
                log.lock().unwrap().log,
                ["button left press", "move 0 0", "button left release"]
            );
        }
    }

    #[tokio::test]
    async fn scaled_click_and_visible_ripple_use_the_same_screen_pixel() {
        #[derive(Default)]
        struct Trace(Mutex<Vec<Point>>);
        impl Watch for Trace {
            fn moved(&self, p: Point) {
                self.0.lock().unwrap().push(p);
            }
            fn pressed(&self, p: Point) {
                self.0.lock().unwrap().push(p);
            }
        }
        let trace = Arc::new(Trace::default());
        let (ex, log, mut rx, _) = setup_with(|rig, _| {
            rig.geometry = StreamGeometry::new(Size::new(1920, 1080), Size::new(1280, 720));
            rig.watch = trace.clone();
            rig.glide = false;
        });
        for (from, to) in [
            ((0, 0), (0, 0)),
            ((417, 333), (626, 500)),
            ((1279, 719), (1919, 1079)),
        ] {
            ex.submit(
                "scaled".into(),
                Action::Click {
                    at: Some(Point::new(from.0, from.1)),
                    button: MouseButton::Left,
                    count: 1,
                    modifiers: vec![],
                },
                None,
            );
            assert_eq!(rx.recv().await.unwrap().status, ActionStatus::Done);
            let target = Point::new(to.0, to.1);
            assert_eq!(
                std::mem::take(&mut *trace.0.lock().unwrap()),
                [target, target]
            );
            assert_eq!(
                std::mem::take(&mut log.lock().unwrap().log),
                [
                    format!("move {} {}", to.0, to.1),
                    "button left click".into()
                ]
            );
        }
        ex.quit().await;
    }

    #[tokio::test]
    async fn runs_in_order_with_mapping() {
        let (ex, log, mut rx, _) = setup();
        ex.submit(
            "1".into(),
            Action::Click {
                at: Some(Point::new(100, 50)),
                button: MouseButton::Left,
                count: 2,
                modifiers: vec!["shift".into()],
            },
            None,
        );
        ex.submit(
            "2".into(),
            Action::Key {
                combo: "ctrl+s".into(),
                repeat: 1,
            },
            None,
        );
        ex.submit(
            "3".into(),
            Action::Scroll {
                at: None,
                direction: ScrollDirection::Up,
                amount: 3,
            },
            None,
        );
        for id in ["1", "2", "3"] {
            let r = rx.recv().await.unwrap();
            assert_eq!((r.action_id.as_str(), r.status), (id, ActionStatus::Done));
        }
        assert_eq!(
            log.lock().unwrap().log,
            vec![
                "move 200 100",
                "key shift press",
                "button left click",
                "button left click",
                "key shift release",
                "key ctrl press",
                "key s click",
                "key ctrl release",
                "scroll 0 -3",
            ]
        );
    }

    #[tokio::test]
    async fn cancel_drops_queue_and_interrupts_wait() {
        let (ex, log, mut rx, _) = setup();
        ex.submit("w".into(), Action::Wait { duration_ms: 5_000 }, None);
        ex.submit(
            "t".into(),
            Action::TypeText {
                text: "never".into(),
            },
            None,
        );
        tokio::time::sleep(Duration::from_millis(30)).await;
        let t0 = std::time::Instant::now();
        ex.cancel_all();
        let a = rx.recv().await.unwrap();
        let b = rx.recv().await.unwrap();
        assert!(
            t0.elapsed() < Duration::from_millis(500),
            "wait was not interrupted"
        );
        assert_eq!(
            (a.action_id.as_str(), a.status),
            ("w", ActionStatus::Cancelled)
        );
        assert_eq!(
            (b.action_id.as_str(), b.status),
            ("t", ActionStatus::Cancelled)
        );
        assert!(log.lock().unwrap().log.is_empty());
        // New work after the cancel runs normally.
        ex.submit("n".into(), Action::TypeText { text: "ok".into() }, None);
        assert_eq!(rx.recv().await.unwrap().status, ActionStatus::Done);
    }

    #[tokio::test]
    async fn screen_changes_while_the_overlay_moves_out_of_the_way() {
        struct Cover(Arc<FrameHint>);
        impl Watch for Cover {
            fn make_way(&self, _: Point) -> bool {
                self.0.mark_large_change();
                true
            }
        }
        for apart in [true, false] {
            let (ex, log, mut rx, hint) = setup_with(|r, _| {
                r.takeover = Arc::new(Takeover::new(apart));
                r.watch = Arc::new(Cover(r.hint.clone()));
            });
            hint.next_seq.store(8, Ordering::SeqCst);
            ex.submit(
                "click".into(),
                Action::Click {
                    at: Some(Point::new(2, 3)),
                    button: MouseButton::Left,
                    count: 1,
                    modifiers: vec![],
                },
                Some(7),
            );
            assert_eq!(rx.recv().await.unwrap().status, ActionStatus::Stale);
            assert_eq!(log.lock().unwrap().log, ["move 4 6"]);
        }
    }

    #[tokio::test]
    async fn a_user_click_interrupts_a_hold_even_if_the_button_is_back_up() {
        use crate::takeover::Detector;
        let takeover = Arc::new(Takeover::new(true));
        let (ex, log, mut rx, _) = setup_with(|r, _| r.takeover = takeover.clone());
        ex.submit(
            "hold".into(),
            Action::HoldKey {
                combo: "shift+down".into(),
                duration_ms: 30_000,
            },
            None,
        );
        tokio::time::timeout(Duration::from_secs(2), async {
            while log.lock().unwrap().log.len() < 2 {
                tokio::task::yield_now().await;
            }
            let mut detector = Detector::default();
            let mut s = InputSample::default();
            for down in [true, false] {
                s.theirs.button = down;
                detector.poll(s, 3_000_000, &takeover, true, &Default::default());
            }
            let r = rx.recv().await.unwrap();
            assert_eq!(r.status, ActionStatus::Cancelled);
            assert!(r.error.unwrap().contains("hold"));
            assert_eq!(
                log.lock().unwrap().log,
                [
                    "key shift press",
                    "key down press",
                    "key down release",
                    "key shift release"
                ]
            );
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn small_cell_change_stops_only_pending_strict_clicks() {
        let (ex, log, mut rx, hint) = setup();
        hint.next_seq.store(0, Ordering::SeqCst);
        hint.mark_any_change();
        hint.next_seq.store(1, Ordering::SeqCst);
        let click = Action::Click {
            at: Some(Point::new(3, 2)),
            button: MouseButton::Left,
            count: 1,
            modifiers: vec![],
        };
        ex.submit_strict("old".into(), click.clone(), Some(u32::MAX));
        assert_eq!(rx.recv().await.unwrap().status, ActionStatus::Stale);
        assert!(log.lock().unwrap().log.is_empty());
        ex.submit_strict("fresh".into(), click.clone(), Some(0));
        // An opaque ID from an external model never opts into strict checks.
        ex.submit("direct-check-1".into(), click.clone(), Some(u32::MAX));
        ex.submit_in_crop("direct-check-2".into(), click, Some(u32::MAX), test_crop());
        for expected in ["fresh", "direct-check-1", "direct-check-2"] {
            let r = rx.recv().await.unwrap();
            assert_eq!(
                (r.action_id.as_str(), r.status),
                (expected, ActionStatus::Done)
            );
        }
    }

    #[tokio::test]
    async fn strict_click_without_a_frame_never_moves_or_presses() {
        let (ex, log, mut rx, hint) = setup();
        let click = Action::Click {
            at: Some(Point::new(3, 2)),
            button: MouseButton::Left,
            count: 1,
            modifiers: vec![],
        };
        ex.submit_strict("missing".into(), click.clone(), None);
        let r = rx.recv().await.unwrap();
        assert_eq!(r.status, ActionStatus::Stale);
        assert!(r.error.unwrap().contains("frame_seq"));
        assert!(hint.force.load(Ordering::SeqCst));
        assert!(log.lock().unwrap().log.is_empty());
        ex.submit("ordinary".into(), click, None);
        assert_eq!(rx.recv().await.unwrap().status, ActionStatus::Done);
    }

    #[tokio::test]
    async fn stale_frame_guard() {
        let (ex, log, mut rx, hint) = setup();
        // Frames 0..=4 sent; frame 5 shows a dialog popping up.
        hint.next_seq.store(5, Ordering::SeqCst);
        hint.mark_large_change();
        hint.next_seq.store(6, Ordering::SeqCst);
        let click = |x| Action::Click {
            at: Some(Point::new(x, 1)),
            button: MouseButton::Left,
            count: 1,
            modifiers: vec![],
        };
        ex.submit("old".into(), click(1), Some(4));
        ex.submit("wait".into(), Action::Wait { duration_ms: 1 }, Some(4));
        ex.submit("fresh".into(), click(2), Some(5));
        ex.submit("unknown".into(), click(3), None);
        let r = rx.recv().await.unwrap();
        assert_eq!(
            (r.action_id.as_str(), r.status),
            ("old", ActionStatus::Stale)
        );
        assert!(r.error.unwrap().contains("frame 5"));
        for id in ["wait", "fresh", "unknown"] {
            let r = rx.recv().await.unwrap();
            assert_eq!((r.action_id.as_str(), r.status), (id, ActionStatus::Done));
        }
        assert_eq!(log.lock().unwrap().log[0], "move 4 2");
        assert!(hint.force.load(Ordering::SeqCst));
    }

    fn test_crop() -> CropInfo {
        CropInfo {
            req_id: "c1".into(),
            crop_seq: 0,
            rect: kotodama_proto::Rect::new(100, 50, 100, 100),
            screen_rect: kotodama_proto::Rect::new(200, 100, 200, 200),
            width: 200,
            height: 200,
            scale: 1.0,
            frame_seq: None,
            changed_since_request: false,
            ts_us: 0,
        }
    }

    #[tokio::test]
    async fn crop_points_map_exactly() {
        let (ex, log, mut rx, _) = setup();
        let crop = test_crop();
        let mv = |x, y| Action::MouseMove {
            to: Point::new(x, y),
        };
        ex.submit_in_crop("c".into(), mv(13, 7), None, crop);
        ex.submit("s".into(), mv(13, 7), None);
        for _ in 0..2 {
            assert_eq!(rx.recv().await.unwrap().status, ActionStatus::Done);
        }
        // In the crop: 1:1 screen pixels (odd coordinates are reachable).
        // In the stream: 2x grid.
        assert_eq!(log.lock().unwrap().log, vec!["move 213 107", "move 26 14"]);
    }

    #[tokio::test]
    async fn bad_combo_fails_cleanly() {
        let (ex, _log, mut rx, _) = setup();
        ex.submit(
            "k".into(),
            Action::Key {
                combo: "ctrl+nope".into(),
                repeat: 1,
            },
            None,
        );
        let r = rx.recv().await.unwrap();
        assert_eq!(r.status, ActionStatus::Failed);
        assert!(r.error.unwrap().contains("unknown key"));
    }

    /// Writes down what it is told, and refuses to leave one place.
    #[derive(Default)]
    struct Diary {
        log: Mutex<Vec<String>>,
        way: Mutex<Vec<Point>>,
    }
    impl Watch for Diary {
        fn acting(&self, id: &str, action: &Action) {
            self.log
                .lock()
                .unwrap()
                .push(format!("{id} {}", action.kind()));
        }
        fn working(&self, on: bool) {
            self.log.lock().unwrap().push(format!("working {on}"));
        }
        fn moved(&self, to: Point) {
            self.way.lock().unwrap().push(to);
        }
        fn pressed(&self, at: Point) {
            self.log
                .lock()
                .unwrap()
                .push(format!("pressed {} {}", at.x, at.y));
        }
        fn typed(&self) {
            self.log.lock().unwrap().push("typed".into());
        }
        fn make_way(&self, at: Point) -> bool {
            at != Point::new(1000, 0)
        }
    }

    #[tokio::test]
    async fn glides_and_tells_what_it_does() {
        let log = Arc::new(Mutex::new(DryRunDriver::new(false)));
        log.lock().unwrap().pass(Point::new(100, 100)).unwrap();
        let (l2, diary) = (log.clone(), Arc::new(Diary::default()));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let ex = Executor::spawn(
            move || Ok(Box::new(Shared(l2)) as Box<dyn InputDriver>),
            rig(Default::default(), diary.clone(), true),
            tx,
        )
        .unwrap();
        let click = |x, y| Action::Click {
            at: Some(Point::new(x, y)),
            button: MouseButton::Left,
            count: 1,
            modifiers: vec![],
        };
        ex.submit("a".into(), click(450, 250), None);
        ex.submit("b".into(), Action::TypeText { text: "x".into() }, None);
        assert!(ex.busy());
        let t0 = Instant::now();
        assert_eq!(rx.recv().await.unwrap().status, ActionStatus::Done);
        assert!((0.25..1.5).contains(&t0.elapsed().as_secs_f32()));
        assert_eq!(rx.recv().await.unwrap().status, ActionStatus::Done);
        // The way there is no business of the log's: it is not an action.
        assert_eq!(
            log.lock().unwrap().log,
            ["move 900 500", "button left click", "text x"]
        );
        let way = std::mem::take(&mut *diary.way.lock().unwrap());
        // A busy machine takes its time between two steps.
        assert!(way.len() > 3, "{way:?}");
        assert_eq!(way.last(), Some(&Point::new(900, 500)));
        assert!(way.windows(2).all(|w| w[0].x <= w[1].x), "{way:?}");
        while ex.busy() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        assert_eq!(
            *diary.log.lock().unwrap(),
            [
                "working true",
                "a click",
                "pressed 900 500",
                "b type_text",
                "typed",
                "working false"
            ]
        );

        // Our own window will not go away there, so nothing is clicked.
        ex.submit("c".into(), click(500, 0), None);
        let r = rx.recv().await.unwrap();
        assert_eq!(r.status, ActionStatus::Failed);
        assert!(r.error.unwrap().contains("in the way"));
        // Cancelled half way: neither there, nor a click.
        ex.submit("d".into(), click(0, 499), None);
        tokio::time::sleep(Duration::from_millis(60)).await;
        ex.cancel_all();
        assert_eq!(rx.recv().await.unwrap().status, ActionStatus::Cancelled);
        assert_eq!(log.lock().unwrap().log[3..], ["move 1000 0"]);
    }

    #[test]
    fn quitting_waits_until_the_driver_is_gone() {
        struct Slow(Arc<AtomicBool>);
        impl InputDriver for Slow {
            fn move_to(&mut self, _: Point) -> anyhow::Result<()> {
                Ok(())
            }
            fn button(&mut self, _: MouseButton, _: Dir) -> anyhow::Result<()> {
                Ok(())
            }
            fn scroll(&mut self, _: i32, _: i32) -> anyhow::Result<()> {
                Ok(())
            }
            fn key(&mut self, _: &str, _: Dir) -> anyhow::Result<()> {
                Ok(())
            }
            fn text(&mut self, _: &str) -> anyhow::Result<usize> {
                Ok(1)
            }
        }
        impl Drop for Slow {
            fn drop(&mut self) {
                std::thread::sleep(Duration::from_millis(50));
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let gone = Arc::new(AtomicBool::new(false));
        let g = gone.clone();
        let rig = rig(Arc::new(FrameHint::default()), Arc::new(Unwatched), false);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let make = move || Ok(Box::new(Slow(g)) as Box<dyn InputDriver>);
        let ex = Executor::spawn(make, rig, tx).unwrap();
        // Another handle does not keep it alive, and what still runs is cancelled.
        let other = ex.clone();
        ex.submit(
            "a".into(),
            Action::Wait {
                duration_ms: 60_000,
            },
            None,
        );
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(ex.quit());
        assert!(gone.load(Ordering::SeqCst));
        assert_eq!(rx.try_recv().unwrap().status, ActionStatus::Cancelled);
        // Once more does no harm.
        rt.block_on(other.quit());
    }

    #[test]
    fn a_glide_ends_where_it_should() {
        for (a, b) in [
            ((0, 0), (900, 300)),
            ((900, 300), (10, 20)),
            ((5, 5), (5, 6)),
        ] {
            let (a, b) = (Point::new(a.0, a.1), Point::new(b.0, b.1));
            let g = Glide::new(a, b);
            assert_eq!((g.at(0.0), g.at(1.0)), (a, b));
            assert!((0.12..=0.42).contains(&g.secs));
        }
        // Slightly above the straight line, in both directions.
        let g = Glide::new(Point::new(0, 500), Point::new(400, 500));
        assert_eq!(g.at(0.5), Point::new(200, 460));
        let g = Glide::new(Point::new(400, 500), Point::new(0, 500));
        assert_eq!(g.at(0.5), Point::new(200, 460));
    }

    #[tokio::test]
    async fn a_stale_release_never_leaves_the_mouse_down() {
        let (ex, log, mut rx, hint) = setup();
        let button = MouseButton::Left;
        ex.submit("down".into(), Action::MouseDown { button }, Some(4));
        assert_eq!(rx.recv().await.unwrap().status, ActionStatus::Done);
        hint.next_seq.store(5, Ordering::SeqCst);
        hint.mark_large_change();
        ex.submit("up".into(), Action::MouseUp { button }, Some(4));
        assert_eq!(rx.recv().await.unwrap().status, ActionStatus::Stale);
        assert_eq!(
            log.lock().unwrap().log,
            ["button left press", "button left release"]
        );
    }

    #[tokio::test]
    async fn lets_go_of_the_mouse_button_when_cancelled() {
        let (ex, log, mut rx, _) = setup();
        let down = Action::MouseDown {
            button: MouseButton::Left,
        };
        ex.submit("down".into(), down, None);
        ex.submit("w".into(), Action::Wait { duration_ms: 5_000 }, None);
        assert_eq!(rx.recv().await.unwrap().status, ActionStatus::Done);
        ex.cancel_all();
        assert_eq!(rx.recv().await.unwrap().status, ActionStatus::Cancelled);
        // Once: there is nothing left to release the second time.
        ex.cancel_all();
        ex.submit("n".into(), Action::TypeText { text: "ok".into() }, None);
        assert_eq!(rx.recv().await.unwrap().status, ActionStatus::Done);
        assert_eq!(
            log.lock().unwrap().log,
            ["button left press", "button left release", "text ok"]
        );
    }

    #[tokio::test]
    async fn waits_until_the_users_hand_rests() {
        let log = Arc::new(Mutex::new(DryRunDriver::new(false)));
        let l2 = log.clone();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let rig = rig(Default::default(), Arc::new(Unwatched), false);
        let (clock, takeover) = (rig.clock, rig.takeover.clone());
        let ex = Executor::spawn(
            move || Ok(Box::new(Shared(l2)) as Box<dyn InputDriver>),
            rig,
            tx,
        )
        .unwrap();
        // As if the user had just answered a question with the mouse.
        takeover.answered(clock.now_us());
        let t0 = Instant::now();
        ex.submit("w".into(), Action::Wait { duration_ms: 1 }, None);
        ex.submit("t".into(), Action::TypeText { text: "a".into() }, None);
        assert_eq!(rx.recv().await.unwrap().status, ActionStatus::Done);
        assert!(log.lock().unwrap().log.is_empty());
        assert_eq!(rx.recv().await.unwrap().status, ActionStatus::Done);
        assert!(t0.elapsed() > Duration::from_millis(200));
        // Cancelling does not wait.
        takeover.answered(clock.now_us());
        ex.submit("t".into(), Action::TypeText { text: "b".into() }, None);
        ex.cancel_all();
        assert_eq!(rx.recv().await.unwrap().status, ActionStatus::Cancelled);
        assert_eq!(log.lock().unwrap().log, ["text a"]);
    }

    #[tokio::test]
    async fn an_esc_that_only_the_driver_hears_of_stops_everything() {
        struct Still;
        impl InputProbe for Still {
            fn sample(&mut self) -> Option<InputSample> {
                Some(InputSample::default())
            }
        }
        let driver = Shared(Arc::new(Mutex::new(DryRunDriver::new(false))));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let rig = rig(Default::default(), Arc::new(Unwatched), false);
        let (clock, takeover) = (rig.clock, rig.takeover.clone());
        let ex = Executor::spawn(
            move || Ok(Box::new(driver) as Box<dyn InputDriver>),
            rig,
            tx,
        );
        let ex = ex.unwrap();
        let (trips, mut tripped) = tokio::sync::mpsc::unbounded_channel();
        let stop = Arc::new(AtomicBool::new(false));
        spawn_poller(
            Box::new(|| Ok(Box::new(Still) as Box<dyn InputProbe>)),
            Default::default(),
            takeover,
            ex.clone(),
            clock,
            Some(trips),
            stop.clone(),
        )
        .unwrap();
        let text = "stop me".into();
        ex.submit("t".into(), Action::TypeText { text }, None);
        let duration_ms = 60_000;
        ex.submit("w".into(), Action::Wait { duration_ms }, None);
        assert_eq!(tripped.recv().await, Some(Trip::Escape));
        assert_eq!(rx.recv().await.unwrap().action_id, "t");
        assert_eq!(rx.recv().await.unwrap().status, ActionStatus::Cancelled);
        stop.store(true, Ordering::SeqCst);
    }
}
