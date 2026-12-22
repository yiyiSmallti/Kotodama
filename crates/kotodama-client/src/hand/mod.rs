//! A pointer of the model's own, so that the user keeps theirs.
//!
//! The model's pointer is a drawing on the screen (see the `overlay` feature); systems have only
//! one that clicks. So where there is no better way, the driver borrows the user's cursor for the
//! moment of a click, a few milliseconds, and puts it back where it was, give or take what the
//! user moved it meanwhile. Only a drag, or something that has to be hovered over, keeps it
//! longer; hovering ends as soon as the user touches the mouse.
//!
//! The keyboard is shared in the same way. While the user is busy with something of their own
//! (see [`User`]), the window they use gets the keyboard back after every action, and the model
//! remembers the window it works in. While they watch, the keyboard stays with the model's work,
//! as it would after a click of their own.

use std::fmt::Debug;
use std::thread::sleep;
use std::time::{Duration, Instant};

use anyhow::{ensure, Context, Result};
use kotodama_proto::{MouseButton, Point};
use tracing::{debug, warn};

use crate::input::{Dir, InputDriver, User};

#[cfg(target_os = "linux")]
mod x11;

/// Where the model's pointer lives.
#[derive(Clone, Copy, Debug)]
pub struct Realm {
    /// The top left corner of the captured monitor on the desktop, in the units of the system.
    pub origin: (i32, i32),
    /// Captured pixels per unit of the system (2.0 on a Retina Mac, 1.0 elsewhere).
    pub scale: f32,
    /// The pointer's first position, in captured pixels.
    pub start: Point,
}

/// Opens the driver for this system.
pub fn open(realm: Realm) -> Result<Box<dyn InputDriver + Send>> {
    #[cfg(target_os = "linux")]
    return Ok(Box::new(Borrow::new(x11::Desk::open()?, realm)));
    #[cfg(not(target_os = "linux"))]
    {
        let _ = realm;
        anyhow::bail!("not written for this system yet")
    }
}

/// The one cursor and the one keyboard of a system. Positions are in its own units.
trait Seat {
    /// A window that can have the keyboard.
    type Window: Copy + PartialEq + Debug;

    fn cursor(&mut self) -> Result<(i32, i32)>;
    /// Moves the cursor, as the mouse does.
    fn go(&mut self, to: (i32, i32)) -> Result<()>;
    /// Whether a button of the mouse is down, whoever holds it.
    fn holding(&mut self) -> Result<bool>;
    fn button(&mut self, b: MouseButton, down: bool) -> Result<()>;
    fn wheel(&mut self, dx: i32, dy: i32) -> Result<()>;
    fn key(&mut self, key: &str, dir: Dir) -> Result<()>;
    fn text(&mut self, s: &str) -> Result<()>;
    /// The window that has the keyboard.
    fn focus(&mut self) -> Result<Option<Self::Window>>;
    /// Gives a window the keyboard, and brings it to the front if it `raise`s.
    fn activate(&mut self, w: Self::Window, raise: bool) -> Result<()>;
    /// Nothing has been done for a while.
    fn tidy(&mut self) -> Result<()> {
        Ok(())
    }
}

/// How long the cursor is there before a button goes down, the button is down, the second click
/// of a double click takes to follow, and the cursor stays afterwards.
const LAND: Duration = Duration::from_millis(3);
const HOLD: Duration = Duration::from_millis(8);
const AGAIN: Duration = Duration::from_millis(30);
const STAY: Duration = Duration::from_millis(4);
/// Some programs ask where the cursor is before they open a context menu there.
const MENU: Duration = Duration::from_millis(70);
/// A press or a window that does not arrive within this time never will.
const ARRIVE: Duration = Duration::from_millis(400);
/// The user drags something. Then the model waits, up to a point.
const DRAG: Duration = Duration::from_secs(2);
/// How long something is hovered over, if the user lets us.
const HOVER: Duration = Duration::from_secs(8);
/// The clicked window has the keyboard after this time, if it wants it.
const SETTLE: Duration = Duration::from_millis(80);
/// A window that comes up within this time is the result of the model's action.
const AFTERMATH: Duration = Duration::from_secs(3);

/// The user's cursor is with the model.
struct Loan {
    /// Where it belongs.
    home: (i32, i32),
    /// Where the model put it.
    put: (i32, i32),
    /// It only hovers, until then.
    until: Option<Instant>,
}

struct Borrow<S: Seat> {
    seat: S,
    realm: Realm,
    /// Where the model's pointer is.
    at: Point,
    loan: Option<Loan>,
    /// How many buttons the model holds.
    held: usize,
    /// The window the model works in.
    ours: Option<S::Window>,
    /// The one the user works in, while they are busy.
    theirs: Option<S::Window>,
    /// The one that had the keyboard when we looked.
    seen: Option<S::Window>,
    /// The model clicked then. What it clicked may be about to get the keyboard.
    clicked: Option<Instant>,
    aftermath: Option<Instant>,
}

/// What the user moved the cursor. Systems round, so a hair's breadth is nothing.
fn moved(from: (i32, i32), to: (i32, i32)) -> (i32, i32) {
    let d = (to.0 - from.0, to.1 - from.1);
    if d.0.abs().max(d.1.abs()) <= 2 {
        (0, 0)
    } else {
        d
    }
}

impl<S: Seat> Borrow<S> {
    fn new(seat: S, realm: Realm) -> Self {
        Self {
            seat,
            realm,
            at: realm.start,
            loan: None,
            held: 0,
            ours: None,
            theirs: None,
            seen: None,
            clicked: None,
            aftermath: None,
        }
    }

    fn os(&self, p: Point) -> (i32, i32) {
        let (o, s) = (self.realm.origin, self.realm.scale.max(0.1));
        (
            o.0 + (p.x as f32 / s).round() as i32,
            o.1 + (p.y as f32 / s).round() as i32,
        )
    }

    /// Has the user's cursor where the model's pointer is.
    fn take(&mut self) -> Result<()> {
        if self.loan.is_none() {
            let start = Instant::now();
            while self.seat.holding()? {
                ensure!(start.elapsed() < DRAG, "the user holds a mouse button");
                sleep(Duration::from_millis(5));
            }
            let home = self.seat.cursor()?;
            self.loan = Some(Loan {
                home,
                put: home,
                until: None,
            });
        }
        self.follow()?;
        sleep(LAND);
        Ok(())
    }

    /// Moves the borrowed cursor after the model's pointer.
    fn follow(&mut self) -> Result<()> {
        let to = self.os(self.at);
        let now = self.seat.cursor()?;
        if let Some(loan) = &mut self.loan {
            let d = moved(loan.put, now);
            loan.home = (loan.home.0 + d.0, loan.home.1 + d.1);
            loan.until = None;
            loan.put = to;
            self.seat.go(to)?;
        }
        Ok(())
    }

    fn give_back(&mut self) -> Result<()> {
        if let Some(loan) = self.loan.take() {
            let d = moved(loan.put, self.seat.cursor()?);
            self.seat.go((loan.home.0 + d.0, loan.home.1 + d.1))?;
        }
        Ok(())
    }

    fn up(&mut self, b: MouseButton) -> Result<()> {
        self.held = self.held.saturating_sub(1);
        self.seat.button(b, false)?;
        // Only when it has arrived may the cursor go elsewhere.
        let start = Instant::now();
        while self.held == 0 && self.seat.holding()? && start.elapsed() < ARRIVE {
            sleep(Duration::from_millis(1));
        }
        self.clicked = Some(Instant::now());
        Ok(())
    }

    fn down(&mut self, b: MouseButton) -> Result<()> {
        self.held += 1;
        self.seat.button(b, true)
    }

    fn strike(&mut self, b: MouseButton, count: u32) -> Result<()> {
        for i in 0..count {
            if i > 0 {
                sleep(AGAIN);
            }
            self.down(b)?;
            sleep(HOLD);
            self.up(b)?;
        }
        Ok(())
    }

    /// Lets go of the cursor, unless there is something on it.
    fn done(&mut self, b: MouseButton) -> Result<()> {
        if self.held == 0 {
            sleep(if b == MouseButton::Right { MENU } else { STAY });
            self.give_back()?;
        }
        Ok(())
    }

    /// Finds out which window the model's click led to.
    fn settle(&mut self) -> Result<()> {
        if let Some(at) = self.clicked.take() {
            let mut now = self.seat.focus()?;
            while (now.is_none() || now == self.seen) && at.elapsed() < SETTLE {
                sleep(Duration::from_millis(5));
                now = self.seat.focus()?;
            }
            debug!("the model clicked in {now:?}, after {:?}", self.seen);
            (self.ours, self.seen) = (now, now);
        }
        Ok(())
    }

    /// Notices if the keyboard went to another window, and whose that is.
    fn look(&mut self, user: User) -> Result<()> {
        self.settle()?;
        let now = self.seat.focus()?;
        if now == self.seen || now.is_none() {
            return Ok(());
        }
        self.seen = now;
        if user.switching || self.aftermath.is_none() {
            // The user went there.
            if user.busy {
                self.theirs = now;
            } else {
                self.ours = now;
            }
            return Ok(());
        }
        debug!("window {now:?} came up; the model goes on there");
        self.ours = now;
        self.back_to_theirs()
    }

    /// Somebody who is busy goes on where they were.
    fn back_to_theirs(&mut self) -> Result<()> {
        if let Some(theirs) = self.theirs.filter(|w| Some(*w) != self.seen) {
            self.seat.activate(theirs, false)?;
            self.seen = Some(theirs);
        }
        Ok(())
    }

    fn try_rest(&mut self, user: User) -> Result<Option<Duration>> {
        let now = Instant::now();
        let mut nap = None;
        if let Some(until) = self.loan.as_ref().and_then(|l| l.until) {
            let put = self.loan.as_ref().map_or((0, 0), |l| l.put);
            if now >= until || user.busy || moved(put, self.seat.cursor()?) != (0, 0) {
                self.give_back()?;
            } else {
                nap = Some(Duration::from_millis(10));
            }
        }
        if let Some(until) = self.aftermath {
            self.look(user)?;
            if now >= until {
                self.aftermath = None;
            } else {
                nap = nap.or(Some(Duration::from_millis(50)));
            }
        }
        self.seat.tidy()?;
        Ok(nap)
    }

    fn try_end(&mut self) -> Result<()> {
        if self.theirs.is_some() {
            self.settle()?;
            if self.theirs != self.seen {
                // What was clicked or typed should have been seen to.
                sleep(Duration::from_millis(20));
                self.back_to_theirs()?;
            }
        }
        Ok(())
    }
}

impl<S: Seat> InputDriver for Borrow<S> {
    fn move_to(&mut self, p: Point) -> Result<()> {
        self.at = p;
        self.follow()
    }

    // Nobody but the user needs to see the way there.
    fn pass(&mut self, p: Point) -> Result<()> {
        self.at = p;
        Ok(())
    }

    fn to_os(&self, p: Point) -> (i32, i32) {
        self.os(p)
    }

    fn button(&mut self, b: MouseButton, dir: Dir) -> Result<()> {
        match dir {
            Dir::Click => self.click(b, 1),
            Dir::Press => {
                self.take()?;
                self.down(b)
            }
            Dir::Release => {
                self.up(b)?;
                self.done(b)
            }
        }
    }

    fn click(&mut self, b: MouseButton, count: u32) -> Result<()> {
        self.take()?;
        let r = self.strike(b, count);
        // Whatever happened, the user gets the cursor back.
        self.done(b).and(r)
    }

    fn hover(&mut self) -> Result<()> {
        if self.held == 0 {
            self.take()?;
            if let Some(loan) = &mut self.loan {
                loan.until = Some(Instant::now() + HOVER);
            }
        }
        Ok(())
    }

    fn scroll(&mut self, dx: i32, dy: i32) -> Result<()> {
        self.take()?;
        let r = self.seat.wheel(dx, dy);
        self.done(MouseButton::Left).and(r)
    }

    fn key(&mut self, key: &str, dir: Dir) -> Result<()> {
        self.seat.key(key, dir)
    }

    fn text(&mut self, s: &str) -> Result<()> {
        self.seat.text(s)
    }

    fn cursor(&mut self) -> Result<Option<Point>> {
        Ok(Some(self.at))
    }

    fn begin(&mut self, user: User) -> Result<()> {
        self.look(user)?;
        self.theirs = match self.theirs {
            _ if !user.busy => None,
            None => self.seen,
            theirs => theirs,
        };
        self.aftermath = Some(Instant::now() + AFTERMATH);
        Ok(())
    }

    fn face(&mut self) -> Result<()> {
        self.settle()?;
        if self.theirs.is_none() {
            // The user watches. As ever, the keys go where the keyboard is.
            self.ours = self.seen;
            return Ok(());
        }
        let ours = self
            .ours
            .context("the user has the keyboard; click into the window first")?;
        if Some(ours) == self.seen {
            return Ok(());
        }
        debug!("back to {ours:?} from {:?}", self.seen);
        self.seat.activate(ours, true)?;
        let start = Instant::now();
        while self.seat.focus()? != Some(ours) {
            ensure!(
                start.elapsed() < ARRIVE,
                "cannot get back to the window that the model worked in"
            );
            sleep(Duration::from_millis(5));
        }
        self.seen = Some(ours);
        sleep(Duration::from_millis(20));
        Ok(())
    }

    fn end(&mut self) {
        if let Err(e) = self.try_end() {
            warn!("giving the keyboard back: {e:#}");
        }
    }

    fn rest(&mut self, user: User) -> Option<Duration> {
        self.try_rest(user).unwrap_or_else(|e| {
            warn!("looking after the cursor and the keyboard: {e:#}");
            None
        })
    }

    fn leave(&mut self) {
        if self.held == 0 {
            if let Err(e) = self.give_back() {
                warn!("giving the cursor back: {e:#}");
            }
        }
    }
}

impl<S: Seat> Drop for Borrow<S> {
    fn drop(&mut self) {
        self.held = 0;
        self.leave();
        let _ = self.seat.tidy();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    #[derive(Default)]
    struct World {
        log: Vec<String>,
        cursor: (i32, i32),
        down: bool,
        focus: u32,
        /// What a click gives the keyboard to.
        click: Option<u32>,
    }

    #[derive(Clone, Default)]
    struct Fake(Rc<RefCell<World>>);

    impl Seat for Fake {
        type Window = u32;
        fn cursor(&mut self) -> Result<(i32, i32)> {
            Ok(self.0.borrow().cursor)
        }
        fn go(&mut self, to: (i32, i32)) -> Result<()> {
            let mut w = self.0.borrow_mut();
            w.cursor = to;
            w.log.push(format!("go {} {}", to.0, to.1));
            Ok(())
        }
        fn holding(&mut self) -> Result<bool> {
            Ok(self.0.borrow().down)
        }
        fn button(&mut self, _: MouseButton, down: bool) -> Result<()> {
            let mut w = self.0.borrow_mut();
            w.down = down;
            w.log.push(if down { "down" } else { "up" }.into());
            if down {
                w.focus = w.click.unwrap_or(w.focus);
            }
            Ok(())
        }
        fn wheel(&mut self, dx: i32, dy: i32) -> Result<()> {
            self.0.borrow_mut().log.push(format!("wheel {dx} {dy}"));
            Ok(())
        }
        fn key(&mut self, key: &str, _: Dir) -> Result<()> {
            let mut w = self.0.borrow_mut();
            let line = format!("key {key} in {}", w.focus);
            w.log.push(line);
            Ok(())
        }
        fn text(&mut self, s: &str) -> Result<()> {
            self.key(s, Dir::Click)
        }
        fn focus(&mut self) -> Result<Option<u32>> {
            Ok(Some(self.0.borrow().focus))
        }
        fn activate(&mut self, w: u32, _: bool) -> Result<()> {
            self.0.borrow_mut().focus = w;
            Ok(())
        }
    }

    const WATCHES: User = User {
        busy: false,
        switching: false,
    };
    const BUSY: User = User {
        busy: true,
        switching: false,
    };
    const CLICKS: User = User {
        busy: true,
        switching: true,
    };

    fn driver() -> (Borrow<Fake>, Fake) {
        let seat = Fake::default();
        seat.0.borrow_mut().cursor = (500, 500);
        let realm = Realm {
            origin: (1000, 0),
            scale: 2.0,
            start: Point::new(100, 10),
        };
        (Borrow::new(seat.clone(), realm), seat)
    }

    impl Fake {
        fn log(&self) -> Vec<String> {
            std::mem::take(&mut self.0.borrow_mut().log)
        }
    }

    fn act(d: &mut Borrow<Fake>, user: User, f: impl FnOnce(&mut Borrow<Fake>) -> Result<()>) {
        d.begin(user).unwrap();
        f(d).unwrap();
        d.end();
    }

    #[test]
    fn a_click_borrows_the_cursor_for_a_moment() {
        let (mut d, seat) = driver();
        d.pass(Point::new(20, 20)).unwrap();
        d.move_to(Point::new(40, 60)).unwrap();
        assert_eq!(seat.log(), [""; 0]);
        d.click(MouseButton::Left, 2).unwrap();
        let there_and_back = ["go 1020 30", "down", "up", "down", "up", "go 500 500"];
        assert_eq!(seat.log(), there_and_back);
        assert_eq!(d.cursor().unwrap(), Some(Point::new(40, 60)));
        d.scroll(0, 3).unwrap();
        assert_eq!(seat.log(), ["go 1020 30", "wheel 0 3", "go 500 500"]);
    }

    #[test]
    fn a_drag_keeps_it_and_the_users_own_movement_counts() {
        let (mut d, seat) = driver();
        d.move_to(Point::new(0, 0)).unwrap();
        d.button(MouseButton::Left, Dir::Press).unwrap();
        d.move_to(Point::new(20, 0)).unwrap();
        // The user pushes the mouse a little.
        seat.0.borrow_mut().cursor.1 += 30;
        d.move_to(Point::new(40, 0)).unwrap();
        d.button(MouseButton::Left, Dir::Release).unwrap();
        assert_eq!(
            seat.log(),
            [
                "go 1000 0",
                "down",
                "go 1010 0",
                "go 1020 0",
                "up",
                "go 500 530"
            ]
        );
    }

    #[test]
    fn hovers_until_the_user_touches_the_mouse() {
        let (mut d, seat) = driver();
        act(&mut d, WATCHES, |d| {
            d.move_to(Point::new(0, 0))?;
            d.hover()
        });
        assert_eq!(seat.log(), ["go 1000 0"]);
        assert!(d.rest(WATCHES).is_some());
        assert_eq!(seat.log(), [""; 0]);
        // A click close by goes there directly.
        act(&mut d, WATCHES, |d| {
            d.move_to(Point::new(0, 20))?;
            d.hover()
        });
        assert_eq!(seat.log(), ["go 1000 10", "go 1000 10"]);
        seat.0.borrow_mut().cursor.0 += 7;
        d.rest(WATCHES);
        assert_eq!(seat.log(), ["go 507 500"]);
    }

    #[test]
    fn waits_for_the_user_to_drop_what_they_drag() {
        let (mut d, seat) = driver();
        seat.0.borrow_mut().down = true;
        assert!(d.click(MouseButton::Left, 1).is_err());
        assert_eq!(seat.log(), [""; 0]);
        seat.0.borrow_mut().down = false;
        d.click(MouseButton::Left, 1).unwrap();
        assert_eq!(seat.log().len(), 4);
    }

    #[test]
    fn a_user_who_watches_leaves_the_keyboard_to_the_model() {
        let (mut d, seat) = driver();
        seat.0.borrow_mut().focus = 1;
        seat.0.borrow_mut().click = Some(2);
        act(&mut d, WATCHES, |d| d.click(MouseButton::Left, 1));
        d.rest(WATCHES);
        assert_eq!(seat.0.borrow().focus, 2);
        // The user clicks a field and asks for something to be typed there.
        d.aftermath = None;
        seat.0.borrow_mut().focus = 3;
        seat.log();
        act(&mut d, WATCHES, |d| {
            d.face()?;
            d.text("a")
        });
        assert_eq!(seat.log(), ["key a in 3"]);
    }

    #[test]
    fn a_busy_user_keeps_the_keyboard() {
        let (mut d, seat) = driver();
        seat.0.borrow_mut().focus = 1;
        seat.0.borrow_mut().click = Some(2);
        act(&mut d, BUSY, |d| d.click(MouseButton::Left, 1));
        assert_eq!(seat.0.borrow().focus, 1);
        seat.log();
        let write = |d: &mut Borrow<Fake>| {
            d.face()?;
            d.text("a")
        };
        act(&mut d, BUSY, write);
        assert_eq!(seat.log(), ["key a in 2"]);
        assert_eq!(seat.0.borrow().focus, 1);
        // A dialog comes up. It is the model's.
        seat.0.borrow_mut().focus = 4;
        d.rest(BUSY);
        assert_eq!(seat.0.borrow().focus, 1);
        act(&mut d, BUSY, write);
        assert_eq!(seat.log(), ["key a in 4"]);
        // The user goes to another window. That one is theirs.
        seat.0.borrow_mut().focus = 5;
        d.rest(CLICKS);
        assert_eq!(seat.0.borrow().focus, 5);
        act(&mut d, BUSY, write);
        assert_eq!(seat.log(), ["key a in 4"]);
        assert_eq!(seat.0.borrow().focus, 5);
    }

    #[test]
    fn does_not_write_into_the_window_of_a_busy_user() {
        let (mut d, seat) = driver();
        d.begin(BUSY).unwrap();
        assert!(d.face().is_err());
        // Unless that is where the model clicked.
        act(&mut d, BUSY, |d| d.click(MouseButton::Left, 1));
        seat.log();
        act(&mut d, BUSY, |d| {
            d.face()?;
            d.text("a")
        });
        assert_eq!(seat.log(), ["key a in 0"]);
    }
}
