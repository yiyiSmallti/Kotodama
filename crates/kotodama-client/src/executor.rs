//! Action executor.
//!
//! Runs on its own OS thread (input APIs are blocking and some are not `Send`)
//! and executes actions strictly in order. Cancellation is epoch-based: a
//! cancel bumps the epoch, and every job queued under an older epoch is
//! reported as `cancelled` instead of being run. Long actions (`wait`,
//! `hold_key`, long `type_text`) check the epoch while they run.
//!
//! Stale-frame guard: every action carries the `frame_seq` the model decided
//! on. If the capture loop has since seen a large screen change (a dialog
//! popped up, the page navigated), the action is refused as `stale` instead of
//! clicking into whatever is there now.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;

use kotodama_media::SessionClock;
use kotodama_proto::{
    Action, ActionResult, ActionStatus, CropInfo, MouseButton, Point, ScrollDirection,
    StreamGeometry,
};
use tracing::{debug, warn};

use crate::input::{is_modifier, parse_combo, Dir, InputDriver};
use crate::takeover::Takeover;

/// Shared with the capture loop: lets the executor ask for a fresh frame right
/// after an action so the model sees the effect without waiting a frame period.
#[derive(Default)]
pub struct FrameHint {
    /// Sequence number the next sent frame will carry.
    pub next_seq: AtomicU32,
    pub force: AtomicBool,
    /// `seq + 1` of the first frame showing the latest large screen change
    /// (0 = none yet). Actions decided on an earlier frame are stale.
    pub change_mark: AtomicU64,
}

impl FrameHint {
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
    /// Points are in this crop's pixels.
    crop: Option<CropInfo>,
    epoch: u64,
}

#[derive(Clone)]
pub struct Executor {
    tx: mpsc::Sender<Job>,
    epoch: Arc<AtomicU64>,
}

const TEXT_CHUNK: usize = 48;

struct Ctx<'a> {
    driver: &'a mut dyn InputDriver,
    geometry: StreamGeometry,
    crop: Option<&'a CropInfo>,
    epoch: &'a AtomicU64,
    my_epoch: u64,
}

impl Ctx<'_> {
    fn cancelled(&self) -> bool {
        self.epoch.load(Ordering::SeqCst) != self.my_epoch
    }

    fn sleep(&self, d: Duration) -> bool {
        let mut left = d;
        while !left.is_zero() {
            if self.cancelled() {
                return false;
            }
            let step = left.min(Duration::from_millis(10));
            std::thread::sleep(step);
            left -= step;
        }
        !self.cancelled()
    }

    fn map(&self, p: Point) -> Point {
        match self.crop {
            // Crop pixels map to the screen exactly, without going through the
            // coarser stream grid.
            Some(c) => {
                let q = c.to_screen(p);
                let s = self.geometry.screen;
                Point::new(
                    q.x.clamp(0, s.width as i32 - 1),
                    q.y.clamp(0, s.height as i32 - 1),
                )
            }
            None => self.geometry.to_screen(p),
        }
    }

    fn with_keys<T>(
        &mut self,
        keys: &[String],
        f: impl FnOnce(&mut Self) -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        let mut pressed = Vec::new();
        let mut res = Ok(());
        for k in keys {
            match self.driver.key(k, Dir::Press) {
                Ok(()) => pressed.push(k.clone()),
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

    fn run(&mut self, action: &Action) -> anyhow::Result<()> {
        match action {
            Action::Click {
                at,
                button,
                count,
                modifiers,
            } => {
                if let Some(p) = at {
                    let p = self.map(*p);
                    self.driver.move_to(p)?;
                }
                let mods = Self::mods(modifiers)?;
                let (button, count) = (*button, (*count).clamp(1, 3));
                self.with_keys(&mods, |c| {
                    for _ in 0..count {
                        c.driver.button(button, Dir::Click)?;
                    }
                    Ok(())
                })
            }
            Action::MouseMove { to } => {
                let p = self.map(*to);
                self.driver.move_to(p)
            }
            Action::MouseDown { button } => self.driver.button(*button, Dir::Press),
            Action::MouseUp { button } => self.driver.button(*button, Dir::Release),
            Action::Drag {
                from,
                to,
                modifiers,
            } => {
                let (a, b) = (self.map(*from), self.map(*to));
                let mods = Self::mods(modifiers)?;
                self.driver.move_to(a)?;
                self.with_keys(&mods, |c| {
                    c.driver.button(MouseButton::Left, Dir::Press)?;
                    // Intermediate moves so drag-and-drop targets register the motion.
                    let steps = 12;
                    let mut res = Ok(());
                    for i in 1..=steps {
                        let p = Point::new(
                            a.x + (b.x - a.x) * i / steps,
                            a.y + (b.y - a.y) * i / steps,
                        );
                        if let Err(e) = c.driver.move_to(p) {
                            res = Err(e);
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(8));
                    }
                    let up = c.driver.button(MouseButton::Left, Dir::Release);
                    res.and(up)
                })
            }
            Action::Scroll {
                at,
                direction,
                amount,
            } => {
                if let Some(p) = at {
                    let p = self.map(*p);
                    self.driver.move_to(p)?;
                }
                let n = (*amount).min(50) as i32;
                let (dx, dy) = match direction {
                    ScrollDirection::Up => (0, -n),
                    ScrollDirection::Down => (0, n),
                    ScrollDirection::Left => (-n, 0),
                    ScrollDirection::Right => (n, 0),
                };
                self.driver.scroll(dx, dy)
            }
            Action::TypeText { text } => {
                let chars: Vec<char> = text.chars().collect();
                for chunk in chars.chunks(TEXT_CHUNK) {
                    if self.cancelled() {
                        anyhow::bail!("cancelled while typing");
                    }
                    self.driver.text(&chunk.iter().collect::<String>())?;
                }
                Ok(())
            }
            Action::Key { combo, repeat } => {
                let keys = parse_combo(combo)?;
                for _ in 0..(*repeat).clamp(1, 100) {
                    if self.cancelled() {
                        anyhow::bail!("cancelled");
                    }
                    let (mods, rest): (Vec<String>, Vec<String>) =
                        keys.iter().cloned().partition(|k| is_modifier(k));
                    if rest.is_empty() {
                        // modifier-only combo: tap them
                        self.with_keys(&mods, |_| Ok(()))?;
                    } else {
                        self.with_keys(&mods, |c| {
                            for k in &rest {
                                c.driver.key(k, Dir::Click)?;
                            }
                            Ok(())
                        })?;
                    }
                }
                Ok(())
            }
            Action::HoldKey { combo, duration_ms } => {
                let keys = parse_combo(combo)?;
                let d = Duration::from_millis(*duration_ms);
                self.with_keys(&keys, |c| {
                    c.sleep(d);
                    Ok(())
                })
            }
            Action::Wait { duration_ms } => {
                self.sleep(Duration::from_millis(*duration_ms));
                Ok(())
            }
        }
    }
}

/// Marks every injected input on the kill switch's [`Takeover`], so the
/// cursor moves and key presses we cause are not taken for the user. Waits
/// and key holds are not marked: input during them is the user's.
struct Marked {
    inner: Box<dyn InputDriver>,
    takeover: Arc<Takeover>,
    clock: SessionClock,
}

impl Marked {
    fn mark<T>(&mut self, f: impl FnOnce(&mut dyn InputDriver) -> T) -> T {
        self.takeover.begin_inject();
        let r = f(self.inner.as_mut());
        self.takeover.end_inject(self.clock.now_us());
        r
    }
}

impl InputDriver for Marked {
    fn move_to(&mut self, p: Point) -> anyhow::Result<()> {
        self.mark(|d| d.move_to(p))
    }
    fn button(&mut self, b: MouseButton, dir: Dir) -> anyhow::Result<()> {
        self.mark(|d| d.button(b, dir))
    }
    fn scroll(&mut self, dx: i32, dy: i32) -> anyhow::Result<()> {
        self.mark(|d| d.scroll(dx, dy))
    }
    fn key(&mut self, key: &str, dir: Dir) -> anyhow::Result<()> {
        self.mark(|d| d.key(key, dir))
    }
    fn text(&mut self, s: &str) -> anyhow::Result<()> {
        self.mark(|d| d.text(s))
    }
    fn cursor(&mut self) -> anyhow::Result<Option<Point>> {
        self.inner.cursor()
    }
}

impl Executor {
    /// Starts the executor thread. `make_driver` runs on that thread.
    /// `takeover` is told when input is being injected (so the kill switch can
    /// tell our moves from the user's) and, while it holds, actions are refused.
    pub fn spawn<F>(
        make_driver: F,
        geometry: StreamGeometry,
        clock: SessionClock,
        hint: Arc<FrameHint>,
        takeover: Arc<Takeover>,
        results: tokio::sync::mpsc::UnboundedSender<ActionResult>,
    ) -> anyhow::Result<Self>
    where
        F: FnOnce() -> anyhow::Result<Box<dyn InputDriver>> + Send + 'static,
    {
        let (tx, rx) = mpsc::channel::<Job>();
        let epoch = Arc::new(AtomicU64::new(0));
        let ep = epoch.clone();
        let (ready_tx, ready_rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("executor".into())
            .spawn(move || {
                let mut driver = match make_driver() {
                    Ok(d) => {
                        let _ = ready_tx.send(Ok(()));
                        Box::new(Marked {
                            inner: d,
                            takeover: takeover.clone(),
                            clock,
                        }) as Box<dyn InputDriver>
                    }
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        return;
                    }
                };
                for job in rx {
                    let current = ep.load(Ordering::SeqCst);
                    let stale = match (&job.action, job.frame_seq) {
                        (Action::Wait { .. }, _) | (_, None) => None,
                        (_, Some(seen)) => hint.changed_since(seen).map(|at| (seen, at)),
                    };
                    let (status, error) = if job.epoch != current {
                        (
                            ActionStatus::Cancelled,
                            Some("cancelled before running".to_string()),
                        )
                    } else if takeover.held(clock.now_us()) {
                        (
                            ActionStatus::Cancelled,
                            Some("the user took over the mouse/keyboard".to_string()),
                        )
                    } else if let Some((seen, at)) = stale {
                        // Make sure the model gets to see what changed.
                        hint.force.store(true, Ordering::SeqCst);
                        (
                            ActionStatus::Stale,
                            Some(format!(
                                "screen changed substantially at frame {at}, after frame {seen} the action was planned on"
                            )),
                        )
                    } else {
                        let mut ctx = Ctx {
                            driver: driver.as_mut(),
                            geometry,
                            crop: job.crop.as_ref(),
                            epoch: &ep,
                            my_epoch: job.epoch,
                        };
                        let res = ctx.run(&job.action);
                        let cancelled = ctx.cancelled();
                        match res {
                            Ok(()) if cancelled => (
                                ActionStatus::Cancelled,
                                Some("cancelled while running".into()),
                            ),
                            Ok(()) => (ActionStatus::Done, None),
                            Err(e) if cancelled => (ActionStatus::Cancelled, Some(e.to_string())),
                            Err(e) => (ActionStatus::Failed, Some(e.to_string())),
                        }
                    };
                    debug!(id = %job.id, kind = job.action.kind(), ?status, "action finished");
                    if status == ActionStatus::Done {
                        hint.force.store(true, Ordering::SeqCst);
                    }
                    let r = ActionResult {
                        action_id: job.id,
                        status,
                        error,
                        ts_us: clock.now_us(),
                        after_frame_seq: Some(hint.next_seq.load(Ordering::SeqCst)),
                    };
                    if results.send(r).is_err() {
                        break;
                    }
                }
            })?;
        ready_rx
            .recv()
            .map_err(|_| anyhow::anyhow!("executor thread died"))??;
        Ok(Self { tx, epoch })
    }

    /// Queues an action. `frame_seq` is the frame the model decided on (enables
    /// the stale-frame guard).
    pub fn submit(&self, id: String, action: Action, frame_seq: Option<u32>) {
        self.submit_job(id, action, frame_seq, None);
    }

    /// Queues an action whose points are pixels of `crop`.
    pub fn submit_in_crop(
        &self,
        id: String,
        action: Action,
        frame_seq: Option<u32>,
        crop: CropInfo,
    ) {
        self.submit_job(id, action, frame_seq, Some(crop));
    }

    fn submit_job(
        &self,
        id: String,
        action: Action,
        frame_seq: Option<u32>,
        crop: Option<CropInfo>,
    ) {
        let epoch = self.epoch.load(Ordering::SeqCst);
        let _ = self.tx.send(Job {
            id,
            action,
            frame_seq,
            crop,
            epoch,
        });
    }

    /// Cancels everything queued or running.
    pub fn cancel_all(&self) {
        self.epoch.fetch_add(1, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::DryRunDriver;
    use kotodama_proto::Size;
    use std::sync::Mutex;

    /// Driver that shares its log with the test.
    struct Shared(Arc<Mutex<DryRunDriver>>);
    impl InputDriver for Shared {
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
        fn text(&mut self, s: &str) -> anyhow::Result<()> {
            self.0.lock().unwrap().text(s)
        }
    }

    type Setup = (
        Executor,
        Arc<Mutex<DryRunDriver>>,
        tokio::sync::mpsc::UnboundedReceiver<ActionResult>,
        Arc<FrameHint>,
    );

    fn setup() -> Setup {
        let log = Arc::new(Mutex::new(DryRunDriver::new(false)));
        let l2 = log.clone();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let g = StreamGeometry::new(Size::new(2000, 1000), Size::new(1000, 500));
        let hint = Arc::new(FrameHint::default());
        let ex = Executor::spawn(
            move || Ok(Box::new(Shared(l2)) as Box<dyn InputDriver>),
            g,
            SessionClock::start(),
            hint.clone(),
            Arc::new(Takeover::default()),
            tx,
        )
        .unwrap();
        (ex, log, rx, hint)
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

    #[tokio::test]
    async fn crop_points_map_exactly() {
        let (ex, log, mut rx, _) = setup();
        let crop = CropInfo {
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
        };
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
}
