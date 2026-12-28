//! Resolve a virtual action before it waits for the physical hand. Compare
//! capture and dispatch layouts. The detector supplies desktop coordinates
//! in Quartz points (including the origin of a secondary display).

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use super::{Seen, Way, Win, MENU, MENU_BAR, SYSTEM};
use crate::executor::Refused;
use crate::takeover::{InputTarget, Interaction};

/// No pixels, titles or key events. Static layouts share one allocation.
type Layouts = VecDeque<(u32, Arc<[Seen]>)>;

#[derive(Clone, Default)]
pub(super) struct History(Arc<Mutex<Layouts>>);

impl History {
    pub(super) fn record(&self, seq: u32, all: Vec<Seen>) {
        let mut frames = self.0.lock().unwrap();
        let layout = match frames.back() {
            Some((_, previous)) if **previous == all => previous.clone(),
            _ => Arc::from(all),
        };
        if frames.len() >= 512 {
            frames.pop_front();
        }
        frames.push_back((seq, layout));
    }

    pub(super) fn verify(&self, seq: u32, points: &[Way], now: &[Seen]) -> Result<(), Refused> {
        let frames = self.0.lock().unwrap();
        let Some((_, source)) = frames.iter().rev().find(|(n, _)| *n == seq) else {
            return Err(Refused::stale("source window layout unavailable"));
        };
        if points.iter().any(|&p| at(source, p) != at(now, p)) {
            return Err(Refused::stale("window under pointer changed since capture"));
        }
        Ok(())
    }
}

/// Keep panels and menus for identity checks even if a click cannot focus
/// them. Ignore transparent, desktop-sized system overlays as in Seat::under.
pub(super) fn at(all: &[Seen], (x, y): Way) -> Option<Seen> {
    all.iter().copied().find(|w| {
        let r = w.rect;
        ((0..SYSTEM).contains(&w.level) || w.level == MENU || MENU_BAR.contains(&w.level))
            && (r.x..r.x + r.w).contains(&x)
            && (r.y..r.y + r.h).contains(&y)
    })
}

#[derive(Default)]
pub(super) struct Plan {
    points: Vec<(Way, Option<Seen>)>,
    keyboard: Option<Win>,
}

impl Plan {
    pub(super) fn new(
        all: Vec<Seen>,
        points: &[Way],
        front: Option<Win>,
        ours: Option<Win>,
        borrowed_from: Option<Win>,
    ) -> (Self, InputTarget) {
        let keyboard = if points.is_empty() {
            ours.or(front)
        } else {
            None
        };
        let points: Vec<_> = points.iter().map(|&p| (p, at(&all, p))).collect();
        let users = if ours == front {
            borrowed_from.or(front)
        } else {
            front
        };
        let aimed = points.clone();
        let shares = move |input| {
            let same = |w: Win| {
                Some(w) == keyboard || aimed.iter().any(|(_, hit)| hit.is_some_and(|s| s.win == w))
            };
            match input {
                Interaction::Keyboard => users.is_none_or(same),
                Interaction::Pointer { at: p, window } => {
                    // The same small control can move between windows, e.g.
                    // when a menu appears. A bare desktop has no window id.
                    let near = aimed
                        .iter()
                        .any(|(q, _)| p.0.abs_diff(q.0).max(p.1.abs_diff(q.1)) <= 12);
                    near || window
                        .and_then(|id| all.iter().find(|s| s.win.id == id).copied())
                        .or_else(|| at(&all, p))
                        .is_some_and(|s| same(s.win))
                }
            }
        };
        (Self { points, keyboard }, Box::new(shares))
    }

    /// Recheck both identity and geometry. Even with the same PID a new
    /// window or a shifted title bar cannot inherit an old click.
    pub(super) fn verify(&self, point: Way, now: Option<Seen>) -> Result<(), Refused> {
        if self.points.iter().any(|&(p, was)| p == point && was != now) {
            return Err(Refused::stale("pointer target changed before input"));
        }
        Ok(())
    }

    pub(super) fn verify_keyboard(&self, now: Option<Win>) -> Result<(), Refused> {
        if self.keyboard.is_some() && self.keyboard != now {
            return Err(Refused::stale("keyboard target changed before input"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::Rect;
    use super::*;

    fn window(id: u32, x: i32) -> Seen {
        Seen {
            win: Win { pid: 17, id },
            level: 0,
            rect: Rect {
                x,
                y: -50,
                w: 300,
                h: 300,
            },
        }
    }

    fn moves(x: i32) -> Interaction {
        Interaction::Pointer {
            at: (x, 20),
            window: None,
        }
    }

    #[test]
    fn overlap_same_pid_borrowed_focus_and_drag_destination() {
        let (a, b, c) = (window(1, -250), window(2, 0), window(3, 500));
        let plan = |points: &[Way], back| {
            Plan::new(vec![a, b, c], points, Some(b.win), Some(b.win), back).1
        };
        let click = plan(&[(250, 100)], Some(a.win));
        assert!(click(moves(100)));
        assert!(!click(moves(10)), "window 1 covers window 2 here");
        assert!(click(Interaction::Pointer {
            at: (10, 20),
            window: Some(2)
        }));
        assert!(
            !click(Interaction::Keyboard),
            "guard will return the key to 1"
        );
        assert!(plan(&[(250, 100)], None)(Interaction::Keyboard));
        let drag = plan(&[(200, 100), (550, 100)], Some(a.win));
        assert!(drag(moves(150)) && drag(moves(700)));
        assert!(!drag(moves(-150)));
        let key = plan(&[], Some(a.win));
        assert!(key(moves(150)));
        assert!(!key(moves(-150)) && !key(Interaction::Keyboard));
    }

    #[test]
    fn bare_desktop_only_conflicts_near_the_action() {
        let (_, shares) = Plan::new(vec![], &[(-300, 20)], None, None, None);
        assert!(shares(moves(-289)));
        assert!(!shares(moves(0)));
    }

    #[test]
    fn never_retarget_a_delayed_press_to_a_new_or_moved_window() {
        let w = window(1, 0);
        let p = (25, 20);
        let (plan, _) = Plan::new(vec![w], &[p], Some(w.win), None, None);
        plan.verify(p, Some(w)).unwrap();
        for now in [
            None,
            Some(window(2, 0)),
            Some(window(1, 10)),
            Some(Seen { level: MENU, ..w }),
        ] {
            assert!(plan.verify(p, now).is_err());
        }
        let (keys, _) = Plan::new(vec![w], &[], Some(w.win), None, None);
        assert!(keys.verify_keyboard(Some(window(2, 0).win)).is_err());
        assert!(keys.verify_keyboard(None).is_err());
    }

    #[test]
    fn an_older_frame_cannot_aim_at_a_replacement_even_before_the_job_starts() {
        let history = History::default();
        let (a, b) = (window(1, 0), window(2, 350));
        let points = [(30, 30), (500, 30)];
        history.record(u32::MAX, vec![a, b]);
        history.record(0, vec![a, b]);
        let replacement = [a, window(3, 350)];
        assert!(history.verify(u32::MAX, &points, &replacement).is_err());
        assert!(history.verify(0, &points[..1], &replacement).is_ok());
        assert!(history.verify(0, &points, &[a, window(2, 360)]).is_err());
        assert!(history.verify(1, &points, &replacement).is_err());
        history.record(1, replacement.to_vec());
        assert!(history.verify(1, &points, &replacement).is_ok());
    }
}
