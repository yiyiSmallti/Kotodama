//! Action executor.
//!
//! Runs on its own OS thread (input APIs are blocking and some are not `Send`)
//! and executes actions strictly in order. Cancellation is epoch-based: a
//! cancel bumps the epoch, and every job queued under an older epoch is
//! reported as `cancelled` instead of being run. Long actions (`wait`,
//! `hold_key`, long `type_text`) check the epoch while they run.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;

use kotodama_media::SessionClock;
use kotodama_proto::{
    Action, ActionResult, ActionStatus, MouseButton, Point, ScrollDirection, StreamGeometry,
};
use tracing::{debug, warn};

use crate::input::{is_modifier, parse_combo, Dir, InputDriver};

/// Shared with the capture loop: lets the executor ask for a fresh frame right
/// after an action so the model sees the effect without waiting a frame period.
#[derive(Default)]
pub struct FrameHint {
    /// Sequence number the next sent frame will carry.
    pub next_seq: AtomicU32,
    pub force: AtomicBool,
}

struct Job {
    id: String,
    action: Action,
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
        self.geometry.to_screen(p)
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

impl Executor {
    /// Starts the executor thread. `make_driver` runs on that thread.
    pub fn spawn<F>(
        make_driver: F,
        geometry: StreamGeometry,
        clock: SessionClock,
        hint: Arc<FrameHint>,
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
                        d
                    }
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        return;
                    }
                };
                for job in rx {
                    let current = ep.load(Ordering::SeqCst);
                    let (status, error) = if job.epoch != current {
                        (
                            ActionStatus::Cancelled,
                            Some("cancelled before running".to_string()),
                        )
                    } else {
                        let mut ctx = Ctx {
                            driver: driver.as_mut(),
                            geometry,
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

    pub fn submit(&self, id: String, action: Action) {
        let epoch = self.epoch.load(Ordering::SeqCst);
        let _ = self.tx.send(Job { id, action, epoch });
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

    fn setup() -> (
        Executor,
        Arc<Mutex<DryRunDriver>>,
        tokio::sync::mpsc::UnboundedReceiver<ActionResult>,
    ) {
        let log = Arc::new(Mutex::new(DryRunDriver::new(false)));
        let l2 = log.clone();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let g = StreamGeometry::new(Size::new(2000, 1000), Size::new(1000, 500));
        let ex = Executor::spawn(
            move || Ok(Box::new(Shared(l2)) as Box<dyn InputDriver>),
            g,
            SessionClock::start(),
            Arc::new(FrameHint::default()),
            tx,
        )
        .unwrap();
        (ex, log, rx)
    }

    #[tokio::test]
    async fn runs_in_order_with_mapping() {
        let (ex, log, mut rx) = setup();
        ex.submit(
            "1".into(),
            Action::Click {
                at: Some(Point::new(100, 50)),
                button: MouseButton::Left,
                count: 2,
                modifiers: vec!["shift".into()],
            },
        );
        ex.submit(
            "2".into(),
            Action::Key {
                combo: "ctrl+s".into(),
                repeat: 1,
            },
        );
        ex.submit(
            "3".into(),
            Action::Scroll {
                at: None,
                direction: ScrollDirection::Up,
                amount: 3,
            },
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
        let (ex, log, mut rx) = setup();
        ex.submit("w".into(), Action::Wait { duration_ms: 5_000 });
        ex.submit(
            "t".into(),
            Action::TypeText {
                text: "never".into(),
            },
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
        ex.submit("n".into(), Action::TypeText { text: "ok".into() });
        assert_eq!(rx.recv().await.unwrap().status, ActionStatus::Done);
    }

    #[tokio::test]
    async fn bad_combo_fails_cleanly() {
        let (ex, _log, mut rx) = setup();
        ex.submit(
            "k".into(),
            Action::Key {
                combo: "ctrl+nope".into(),
                repeat: 1,
            },
        );
        let r = rx.recv().await.unwrap();
        assert_eq!(r.status, ActionStatus::Failed);
        assert!(r.error.unwrap().contains("unknown key"));
    }
}
