//! A pointer of the model's own, so that the user keeps theirs.
//!
//! The model's pointer is a drawing on the screen (see the `overlay` feature); systems have only
//! one that clicks. So where there is no better way, the driver borrows the user's cursor for a
//! click. It goes there, clicks and comes back in one piece, too quickly to be seen, and nothing
//! that the user does gets in between. Only a drag, a context menu, or something that has to be
//! hovered over keeps it longer. Then it goes back by as much as the model moved it, so that the
//! user's own movements count; and hovering ends as soon as they touch the mouse.
//!
//! The keyboard is shared in the same way. What the user types is for the window they work in, as
//! long as they can see it, wherever the model works:
//!
//! - Somebody who is busy with something of their own (see [`User`]) gets the keyboard back after
//!   every action, unless the model has a menu open. That would close.
//! - While somebody watches, it stays where the model works. But that window is guarded: the first
//!   key that they press brings the keyboard back to them, and gets there itself, too.
//!
//! While the model clicks or types something, what the user types waits, wherever they are, so that
//! the keyboard never leaves them in the middle of a word. That takes some hundredths of a second.
//!
//! The model remembers the window it works in, and goes on there.

use std::fmt::Debug;
use std::thread::sleep;
use std::time::{Duration, Instant};

use anyhow::{ensure, Result};
use kotodama_proto::{ActionSpeed, MouseButton, Point};
use tracing::{debug, warn};

use crate::input::{ActionTiming, Dir, InputDriver, User};
use crate::keep_off::KeepOff;
use crate::takeover::{InputProbe, InputTarget, NativeProbe};
use set::{Held, Set};

#[cfg(target_os = "macos")]
mod mac;
mod set;
#[cfg(windows)]
mod win;
#[cfg(target_os = "linux")]
mod x11;

#[cfg(target_os = "macos")]
use kotodama_proto::MacApp;
#[cfg(target_os = "macos")]
pub(crate) use mac::{document, focus_role, launch_app, System};
#[cfg(windows)]
pub(crate) use win::{move_to, System};
#[cfg(target_os = "linux")]
pub(crate) use x11::System;

/// What we press bears this mark, where a system has room for one, and what we press for the user
/// the other.
pub const OURS: u32 = 0x6b74_6f31;
#[cfg(not(target_os = "linux"))]
const THEIRS: u32 = 0x6b74_6f32;

/// To be called on the main thread before anything else. Some systems tell programs that know
/// nothing of dense displays sizes that are not true; some tell nobody else about the keyboard.
pub fn prepare() {
    #[cfg(target_os = "macos")]
    mac::learn();
    #[cfg(windows)]
    win::see_every_pixel();
}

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
    #[cfg(target_os = "macos")]
    return Ok(Box::new(Borrow::new(mac::Desk::open()?, realm)));
    #[cfg(windows)]
    return Ok(Box::new(Borrow::new(win::Desk::open()?, realm)));
}

/// Opens the eyes for what the user does with mouse and keyboard.
pub fn probe() -> Result<Box<dyn InputProbe>> {
    #[cfg(target_os = "linux")]
    match x11::Probe::open() {
        Ok(p) => return Ok(Box::new(p)),
        Err(e) => debug!("cannot tell the user's keyboard from ours: {e:#}"),
    }
    #[cfg(target_os = "macos")]
    match mac::Probe::open() {
        Ok(p) => return Ok(Box::new(p)),
        Err(e) => debug!("cannot tell the user's keyboard from ours: {e:#}"),
    }
    #[cfg(windows)]
    match win::Probe::open() {
        Ok(p) => return Ok(Box::new(p)),
        Err(e) => debug!("cannot tell the user's keyboard from ours: {e:#}"),
    }
    Ok(Box::new(NativeProbe::open()?))
}

/// A place, or how far it is from one to another.
type Way = (i32, i32);

fn plus(a: Way, b: Way) -> Way {
    (a.0 + b.0, a.1 + b.1)
}

fn minus(a: Way, b: Way) -> Way {
    (a.0 - b.0, a.1 - b.1)
}

/// What is done with the mouse.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Act {
    Go(Way),
    /// The way that all this has taken it, and this one, but in the other direction, from wherever
    /// it is by then.
    Back(Way),
    Down(MouseButton),
    Up(MouseButton),
    /// By so many notches to the right and down.
    Wheel(i32, i32),
}

/// Check the destination of the batch, not the borrowed cursor. A lone up is
/// cleanup: the executor has already chosen where to release.
fn check_mouse(what: &[Act], keep_off: &KeepOff) -> Result<()> {
    match what {
        [Act::Go(_), Act::Up(_)] => Ok(()),
        [Act::Go(to), ..] => keep_off.mouse(*to),
        _ => Ok(()),
    }
}

/// What the guard has caught.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Caught {
    Nothing,
    /// First of all Esc.
    Esc,
    Something,
}

/// Keys that are pressed (true) and released.
type Strokes<K> = Vec<(K, bool)>;

/// The one cursor and the one keyboard of a system. Positions are in its own units.
trait Seat {
    /// A window that can have the keyboard.
    type Window: Copy + PartialEq + Debug;
    type Key: Copy;
    /// So long it takes until one that has just got it hears every key.
    const DEAF: Duration = Duration::from_millis(20);
    /// So long a click may take after [`Seat::act`], until the system is through with it.
    const ON_ITS_WAY: Duration = Duration::from_millis(100);
    /// So long a menu may take to come up after a key, if it has to be waited for.
    const OPENS: Duration = Duration::ZERO;

    fn start_action(&mut self, _timing: &ActionTiming) {}
    #[cfg(target_os = "macos")]
    fn launch_app(&mut self, app: MacApp) -> Result<()>;
    fn watch_frames(&self, _hint: &crate::executor::FrameHint) {}
    fn input_target(
        &mut self,
        _points: &[Way],
        _ours: Option<Self::Window>,
        _borrowed_from: Option<Self::Window>,
        _frame: Option<u32>,
    ) -> Result<Option<InputTarget>> {
        Ok(None)
    }
    fn protect(&mut self, keep_off: KeepOff);
    fn cursor(&mut self) -> Result<Way>;
    /// Whether a button of the mouse is down, whoever holds it.
    fn holding(&mut self) -> Result<bool>;
    /// Whether a key is down that changes what a click does.
    fn bent(&mut self) -> Result<bool> {
        Ok(false)
    }
    /// Does all of this in one piece, as far as the system can, `with` these keys held: nothing
    /// of the user's gets in between. Tells how far that has taken the cursor, without what the
    /// user themselves has moved it.
    fn act(&mut self, what: &[Act], with: &[Self::Key]) -> Result<Way>;
    /// Whether the user, and not we, put the cursor where it is, with something that knows its
    /// place on the screen, such as a pen.
    fn placed(&mut self) -> Result<bool> {
        Ok(false)
    }
    /// Whether a menu, or something else that closes if the keyboard goes elsewhere, has come up
    /// since the last click, and is there.
    fn menu(&mut self) -> Result<bool> {
        Ok(false)
    }

    /// The model does something next that may open a menu, and the user may be about to type.
    fn brace(&mut self) -> Result<()> {
        Ok(())
    }

    /// Closes that menu, if it would not do so by itself when the keyboard goes elsewhere.
    fn dismiss(&mut self) -> Result<()> {
        Ok(())
    }

    /// Whether the user has something open that closes if the keyboard goes elsewhere: a menu, or
    /// the words that an input method offers them. `word`: they may be in the middle of one.
    fn chooses(&mut self, _word: bool) -> Result<bool> {
        Ok(false)
    }
    /// From now on, or no longer, what we type is to stay what it is. Input methods would make
    /// words of another language of it.
    fn plain(&mut self, _on: bool) -> Result<()> {
        Ok(())
    }

    /// The key of that name, ready to be pressed.
    fn find(&mut self, key: &str) -> Result<Self::Key>;
    /// What writes the first characters of a text, one by one.
    fn spell(&mut self, text: &str, most: usize) -> Result<Vec<Strokes<Self::Key>>>;
    /// Presses and releases these in one piece. The guard lets them pass. False if a key of the
    /// user's was quicker; then nothing is written, unless theirs may wait (`first`) and the
    /// system can do that.
    fn strike(&mut self, keys: &[(Self::Key, bool)], first: bool) -> Result<bool>;
    /// Keys that we hold repeat themselves. This is called often enough to do it for a system
    /// that does not.
    fn repeat(&mut self) -> Result<()> {
        Ok(())
    }
    /// Whether any key is down, whoever holds it.
    fn pressed(&mut self) -> Result<Set>;

    /// The window that has the keyboard.
    fn focus(&mut self) -> Result<Option<Self::Window>>;
    /// A strict press may have transferred focus without posting a click.
    fn take_activation(&mut self) -> Option<Self::Window> {
        None
    }
    /// Gives a window the keyboard, and brings it to the front if it `raise`s.
    fn activate(&mut self, w: Self::Window, raise: bool) -> Result<()>;
    /// The window at that place, if a click gives it the keyboard.
    fn under(&mut self, at: Way) -> Result<Option<Self::Window>>;
    /// Whether enough of a window can be seen to work in it.
    fn visible(&mut self, w: Self::Window) -> Result<bool>;
    /// Whether they belong to the same program.
    fn akin(&mut self, a: Self::Window, b: Self::Window) -> Result<bool>;

    /// Guards these windows from now on, and no others: the first key that the user presses for
    /// one of them is caught, and all that follow wait, until it is passed on or forgotten.
    /// False if that does not work here.
    fn guard(&mut self, windows: &[Self::Window]) -> Result<bool>;
    fn caught(&mut self) -> Result<Caught>;
    fn forget(&mut self) -> Result<()>;
    /// What was caught goes to the window that has the keyboard now.
    fn pass_on(&mut self) -> Result<()>;
    /// The keyboard is back in the user's window, and what they type gets there next.
    fn returned(&mut self) -> Result<()> {
        Ok(())
    }

    /// Nothing has been done for a while. Returns whether all is as if we were not there; else
    /// this is called again.
    fn tidy(&mut self) -> Result<bool> {
        Ok(true)
    }
}

/// Why nothing can be clicked right now.
const BUSY: &str = "the user holds a mouse button or a key";
/// So long it may take until a menu is there. Some programs ask only then where the cursor is.
const MENU: Duration = Duration::from_millis(70);
/// After a right click there is most likely one to come, and it closes at once if its window has
/// lost the keyboard. That can wait for the slow ones, as long as the user does not type.
const SLOW_MENU: Duration = Duration::from_millis(600);
/// A window that does not come to the front within this time never will.
const ARRIVE: Duration = Duration::from_millis(400);
/// The user drags something. Then the model waits, up to a point,
const DRAG: Duration = Duration::from_secs(2);
/// and not for long if it has begun to click.
const BRIEFLY: Duration = Duration::from_millis(300);
/// A moment in which the user does not move the mouse is a good one to click. We look for one,
/// but not for long.
const STILL: Duration = Duration::from_millis(10);
const RESTLESS: Duration = Duration::from_millis(150);
/// How long something is hovered over, if the user lets us.
const HOVER: Duration = Duration::from_secs(8);
/// The clicked window has the keyboard after this time, if it wants it.
const SETTLE: Duration = Duration::from_millis(80);
/// So many characters are looked up at once. The keyboard is checked again
/// between characters, even if they were all looked up together.
const BURST: usize = 8;
/// Where the user's keys cannot be caught, they have a turn after so many of ours.
const TURN: usize = 32;
/// Where they can, somebody who types without a break waits for so long while we do.
const ROOM: Duration = Duration::from_millis(60);
/// After this time what was clicked or typed has been seen to.
const DIGEST: Duration = Duration::from_millis(20);
/// If the system is slow, the clicked window may have the keyboard only after this time.
const LATE: Duration = Duration::from_millis(500);
/// A window that comes up within this time is the result of the model's action.
const AFTERMATH: Duration = Duration::from_secs(3);
/// So long the model's window has the keyboard after an action, if the user does not want it.
const REST: Duration = Duration::from_secs(20);
/// Between two actions that belong together there is less than this.
const LINGER: Duration = Duration::from_millis(200);
/// How often we look what the user does, and which window has the keyboard.
const BLINK: Duration = Duration::from_millis(5);
const GLANCE: Duration = Duration::from_millis(20);

/// If they are in another window now, that is most likely because of a click.
fn clicked() -> User {
    User {
        clicks: true,
        ..User::default()
    }
}

/// The user's cursor is with the model.
struct Loan {
    /// How far the model has moved it, all in all.
    way: Way,
    /// Where the model put it.
    put: Way,
    /// It only hovers, until then.
    until: Option<Instant>,
}

struct Borrow<S: Seat> {
    seat: S,
    timing: ActionTiming,
    realm: Realm,
    /// Where the model's pointer is.
    at: Point,
    loan: Option<Loan>,
    /// How many buttons and keys the model holds, and with which keys it clicks.
    buttons: usize,
    keys: usize,
    with: Vec<S::Key>,

    /// The window the model works in; none before it has done something for the user since they
    /// were at something else.
    ours: Option<S::Window>,
    /// The one the user works in. When the model does nothing, that is the one with the keyboard.
    theirs: Option<S::Window>,
    /// The one that had the keyboard when we looked, then.
    seen: Option<S::Window>,
    looked: Instant,
    /// Since when nobody has it.
    lost: Option<Instant>,
    /// From the beginning of an action until the keyboard is back with the user. In the meantime
    /// the model's window is guarded, if possible.
    kept: bool,
    guarded: bool,
    /// The user's window is guarded as well. It has been since a moment in which they did not
    /// type, so nothing has begun there.
    room: bool,
    /// Since when a key of theirs has been waiting.
    waits: Option<Instant>,

    /// The model is at it.
    acts: bool,
    /// How many keys it has pressed so far.
    struck: usize,
    /// The user was at something of their own when it began.
    busy: bool,
    /// When they last had a menu open.
    chose: Option<Instant>,
    /// The keys that they hold.
    held: Held,
    /// See [`User::bout`].
    bout: u32,
    /// The window it clicked into, and when. That may be about to get the keyboard.
    hit: Option<S::Window>,
    clicked: Option<Instant>,
    /// When it last clicked at all, and how long that may take to open a menu.
    tapped: Option<(Instant, Duration)>,
    /// Where the user kept the mouse still just before a click, and when.
    still: Option<(Way, Instant)>,
    /// When it was done.
    acted: Instant,
    /// What comes up until then is its doing.
    aftermath: Option<Instant>,
    untidy: bool,
    /// See [`InputDriver::stopped`].
    stopped: bool,
}

/// How far the cursor is from there. Systems round, so a hair's breadth is nothing.
fn off(from: Way, to: Way) -> bool {
    let way = minus(to, from);
    way.0.abs().max(way.1.abs()) > 2
}

/// A window on the desktop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Rect {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

/// Whether enough of a window shows to work in it, with others lying `above`.
fn shows(window: Rect, above: &[Rect]) -> bool {
    const N: i32 = 12;
    let free = |i: i32| {
        let x = window.x + (2 * (i % N) + 1) * window.w / (2 * N);
        let y = window.y + (2 * (i / N) + 1) * window.h / (2 * N);
        let over = |r: &Rect| (r.x..r.x + r.w).contains(&x) && (r.y..r.y + r.h).contains(&y);
        !above.iter().any(over)
    };
    // A quarter of it.
    (0..N * N).filter(|i| free(*i)).count() >= (N * N / 4) as usize
}

/// The mouse.
impl<S: Seat> Borrow<S> {
    fn new(seat: S, realm: Realm) -> Self {
        let now = Instant::now();
        Self {
            seat,
            timing: ActionTiming::default(),
            realm,
            at: realm.start,
            loan: None,
            buttons: 0,
            keys: 0,
            with: Vec::new(),
            ours: None,
            theirs: None,
            seen: None,
            looked: now,
            lost: None,
            kept: false,
            guarded: false,
            room: false,
            waits: None,
            acts: false,
            struck: 0,
            busy: false,
            chose: None,
            held: Held::new(now),
            bout: 0,
            hit: None,
            clicked: None,
            tapped: None,
            still: None,
            acted: now,
            aftermath: None,
            untidy: false,
            stopped: false,
        }
    }

    fn os(&self, p: Point) -> Way {
        let (o, s) = (self.realm.origin, self.realm.scale.max(0.1));
        (
            o.0 + (p.x as f32 / s).round() as i32,
            o.1 + (p.y as f32 / s).round() as i32,
        )
    }

    /// Waits until the user has nothing on the cursor, holds no key that would make another click
    /// of ours, and, if they do so soon, keeps it still.
    fn wait_for_it(&mut self, patience: Duration) -> Result<()> {
        let start = Instant::now();
        let still = self.still.take().filter(|s| s.1.elapsed() < BRIEFLY);
        let (mut at, mut dropped) = (still.map(|s| s.0), false);
        loop {
            ensure!(!self.timing.cancelled(), "cancelled");
            self.check_user()?;
            let drags = self.buttons == 0 && self.seat.holding()?;
            if drags {
                // A press can predate the tap. Never wait out such a drag
                // and click the same place as if nothing happened there.
                if let Some(share) = &self.timing.sharing {
                    share
                        .takeover
                        .pointer_input(self.seat.cursor()?, None, share.clock.now_us());
                    share.check()?;
                }
            }
            let held = drags || self.seat.bent()?;
            if held && self.caught(true)? == Caught::Something {
                // This may take a while, and they cannot let go of a key that is held back.
                self.hand_back(true)?;
                self.kept = true;
            }
            dropped |= drags;
            let now = self.seat.cursor()?;
            let was = at.replace(now);
            if !held && (was == at || start.elapsed() > RESTLESS) {
                self.still = Some((now, Instant::now()));
                if dropped {
                    // They may be in another window now.
                    self.look(clicked())?;
                }
                return Ok(());
            }
            ensure!(!held || start.elapsed() < patience, BUSY);
            self.timing.pause(STILL);
        }
    }

    /// Finds a good moment to press a button. The user may do that while we aim.
    fn ready(&mut self) -> Result<()> {
        loop {
            self.wait_for_it(BRIEFLY)?;
            self.aim()?;
            if self.buttons > 0 || !self.seat.holding()? {
                return Ok(());
            }
        }
    }

    /// Takes the cursor to the model's pointer, and does something there.
    fn act(&mut self, what: &[Act]) -> Result<()> {
        let put = self.os(self.at);
        let way = self
            .seat
            .act(&[&[Act::Go(put)], what].concat(), &self.with)?;
        let so_far = self.loan.take().map_or((0, 0), |l| l.way);
        self.loan = Some(Loan {
            way: plus(so_far, way),
            put,
            until: None,
        });
        Ok(())
    }

    /// The same, but the cursor is back at once, unless it was there already.
    fn dart(&mut self, what: &[Act]) -> Result<()> {
        if self.loan.is_some() {
            return self.act(what);
        }
        let there = [Act::Go(self.os(self.at))];
        let all = [&there, what, &[Act::Back((0, 0))]].concat();
        self.seat.act(&all, &self.with).map(|_| ())
    }

    fn give_back(&mut self) -> Result<()> {
        match self.loan.take() {
            Some(loan)
                if loan.until.is_some()
                    && self.timing.sharing.is_some()
                    && self.seat.holding()? =>
            {
                // A warp would move the user's selection during a drag.
                Ok(())
            }
            Some(loan) if !self.seat.placed()? => {
                self.seat.act(&[Act::Back(loan.way)], &[]).map(|_| ())
            }
            _ => Ok(()),
        }
    }

    fn down(&mut self, b: MouseButton) -> Result<()> {
        self.ready()?;
        ensure!(!self.timing.cancelled(), "cancelled");
        self.check_user()?;
        self.timing.check_strict_frame()?;
        self.act(&[Act::Down(b)])?;
        self.buttons += 1;
        Ok(())
    }

    fn up(&mut self, b: MouseButton) -> Result<()> {
        self.buttons = self.buttons.saturating_sub(1);
        self.act(&[Act::Up(b)])?;
        self.arrive(b)
    }

    fn strike(&mut self, b: MouseButton, count: u32) -> Result<()> {
        self.seat.brace()?;
        for i in 0..count {
            if i > 0 {
                // Always keep a double click together, even at the slowest speed.
                let gap = match self.timing.speed {
                    ActionSpeed::Deliberate => 20,
                    ActionSpeed::Balanced => 10,
                    ActionSpeed::Fast => 5,
                };
                self.timing.pause(Duration::from_millis(gap));
            }
            ensure!(!self.timing.cancelled(), "cancelled");
            self.check_user()?;
            self.timing.check_strict_frame()?;
            let tap = [Act::Down(b), Act::Up(b)];
            // One that moves away in between is no double click to everybody.
            match b == MouseButton::Right || count > 1 {
                true => self.act(&tap)?,
                false => self.dart(&tap)?,
            }
            self.timing.sent_input();
            self.arrive(b)?;
        }
        Ok(())
    }

    /// Waits for a click of ours to get there.
    fn arrive(&mut self, b: MouseButton) -> Result<()> {
        let start = Instant::now();
        while self.buttons == 0 && start.elapsed() < S::ON_ITS_WAY && self.seat.holding()? {
            sleep(Duration::from_millis(1));
        }
        let now = Instant::now();
        let menu = match b {
            MouseButton::Right => SLOW_MENU,
            _ => MENU,
        };
        (self.clicked, self.tapped) = (Some(now), Some((now, menu)));
        Ok(())
    }

    /// Lets go of the cursor, unless there is something on it.
    fn done(&mut self, b: MouseButton) -> Result<()> {
        if self.buttons == 0 {
            let start = Instant::now();
            while b == MouseButton::Right && start.elapsed() < MENU && !self.seat.menu()? {
                sleep(Duration::from_millis(2));
            }
            self.give_back()?;
        }
        Ok(())
    }
}

/// The keyboard.
impl<S: Seat> Borrow<S> {
    /// A captured Esc still belongs to the kill switch; only a regular key
    /// destined for this window can yield the current action.
    fn check_user(&mut self) -> Result<()> {
        if self.timing.sharing.is_some() && self.seat.caught()? == Caught::Something {
            self.timing.guarded_key()?;
        }
        self.timing.check_user()?;
        Ok(())
    }

    /// The model clicks next. What is there may get the keyboard.
    fn aim(&mut self) -> Result<()> {
        if self.buttons == 0 {
            self.hit = self.seat.under(self.os(self.at))?;
            self.guard()?;
        }
        Ok(())
    }

    /// Guards the model's window, and one that is about to become it, and the user's if there has
    /// to be `room`.
    fn guard(&mut self) -> Result<()> {
        let mut all: Vec<S::Window> = Vec::new();
        for w in [self.ours, self.hit].into_iter().flatten() {
            if self.kept && Some(w) != self.theirs && !all.contains(&w) {
                all.push(w);
            }
        }
        if self.room {
            let n = all.len();
            all.extend(self.theirs);
            self.guarded = self.seat.guard(&all)?;
            if self.guarded {
                return Ok(());
            }
            self.room = false;
            all.truncate(n);
        }
        self.guarded = self.seat.guard(&all)?;
        Ok(())
    }

    /// The user's window is theirs again.
    fn close(&mut self) -> Result<()> {
        match std::mem::take(&mut self.room) {
            true => self.guard(),
            false => Ok(()),
        }
    }

    /// Finds out which window the model's click led to.
    fn settle(&mut self) -> Result<()> {
        let Some(at) = self.clicked.take() else {
            return Ok(());
        };
        let hit = self.hit.take();
        let mut now = self.seat.focus()?;
        // It takes the system a moment to give the keyboard to another window, or to nobody after
        // a click on the bare desktop.
        let elsewhere = hit != self.seen;
        let most = match hit {
            Some(_) if elsewhere => SETTLE,
            _ => GLANCE,
        };
        while (now.is_none() || elsewhere && now == self.seen) && at.elapsed() < most {
            sleep(BLINK);
            now = self.seat.focus()?;
        }
        let back = now == self.theirs && now != hit;
        if hit.is_some() && (back || now.is_none() || now == self.seen) {
            // It has the keyboard already; or the keyboard follows the mouse, or the user, and
            // went back with them.
            self.ours = now.filter(|w| Some(*w) == hit).or(hit);
        } else if now.is_some() && now != self.seen {
            self.ours = now;
        }
        // Else it was a menu, a panel or the bare desktop. That is no window to work in.
        self.seen = now;
        debug!(
            "the model clicked into {hit:?} and works in {:?}",
            self.ours
        );
        self.guard()
    }

    /// Notices if the keyboard went to another window, and whose that is.
    fn look(&mut self, user: User) -> Result<()> {
        self.settle()?;
        self.looked = Instant::now();
        let Some(now) = self.seat.focus()? else {
            let since = *self.lost.get_or_insert(self.looked);
            if !self.acts && since.elapsed() >= SETTLE {
                let new = self.seen.take().is_some();
                if self.kept || new && !user.clicks && !user.switches {
                    // The model has closed its window, or clicked where there is none.
                    self.hand_back(false)?;
                } else if new {
                    self.theirs = None;
                }
            }
            return Ok(());
        };
        self.lost = None;
        let new = self.seen.replace(now) != Some(now);
        if Some(now) == self.theirs {
            return Ok(());
        }
        if self.went(now, new, user)? {
            self.theirs = Some(now);
        } else if new {
            debug!("window {now:?} came up; the model goes on there");
            (self.ours, self.kept) = (Some(now), true);
            self.acted = Instant::now();
            self.guard()?;
            self.pause()?;
        }
        Ok(())
    }

    /// Whether the window that has the keyboard now is the user's choice.
    fn went(&mut self, now: S::Window, new: bool, user: User) -> Result<bool> {
        if user.clicks {
            // Into the model's window, perhaps, to write there.
            let at = self.seat.cursor()?;
            if self.seat.under(at)? == Some(now) {
                return Ok(true);
            }
        }
        let known = Some(now) == self.ours;
        if !new || known && self.acted.elapsed() < LATE {
            return Ok(false);
        }
        if self.aftermath.is_none() {
            return Ok(true);
        }
        // Programs open new windows for whoever uses them.
        let mut of = |w: Option<S::Window>| w.map_or(Ok(false), |w| self.seat.akin(w, now));
        Ok(match (of(self.theirs)?, of(self.ours)?) {
            (true, false) => true,
            (false, true) if !known => false,
            _ => user.clicks || user.switches,
        })
    }

    /// What the user typed. One Esc is for the model, and has done its work when it stops.
    fn caught(&mut self, stops: bool) -> Result<Caught> {
        Ok(match self.seat.caught()? {
            Caught::Esc if stops && !self.busy => {
                self.seat.forget()?;
                self.stopped = true;
                Caught::Esc
            }
            Caught::Esc => {
                debug!(stops, busy = self.busy, "leaving Esc with the user");
                Caught::Something
            }
            c => c,
        })
    }

    /// Whether the model's last click has opened a menu.
    fn opens(&mut self) -> Result<bool> {
        while !self.seat.menu()? {
            let soon = self.tapped.is_some_and(|(t, most)| t.elapsed() < most);
            if !soon || self.caught(true)? != Caught::Nothing {
                return Ok(false);
            }
            if self.seat.focus()?.is_some_and(|w| Some(w) != self.seen) {
                // The user has gone to another window.
                self.look(clicked())?;
                return Ok(false);
            }
            sleep(BLINK);
        }
        Ok(true)
    }

    /// The model has the keyboard, but does not need it for now.
    fn pause(&mut self) -> Result<()> {
        let typed = self.caught(true)? == Caught::Something;
        let back = match self.theirs {
            Some(w) if Some(w) != self.seen => {
                let loose = !self.guarded || self.seen.is_none();
                loose || self.busy && self.seat.visible(w)? && !self.opens()?
            }
            _ => true,
        };
        if back || typed {
            self.hand_back(typed)?;
        }
        Ok(())
    }

    /// The user gets the keyboard back, and with it what they `typed`.
    fn hand_back(&mut self, typed: bool) -> Result<()> {
        let r = self.back_to_theirs(typed);
        r.and(self.let_go())
    }

    fn back_to_theirs(&mut self, typed: bool) -> Result<()> {
        self.seat.dismiss()?;
        if let Some(theirs) = self.theirs.filter(|w| Some(*w) != self.seen) {
            sleep(DIGEST.saturating_sub(self.acted.elapsed()));
            self.close()?;
            let visible = self.seat.visible(theirs)?;
            // Somebody who types on wants the window back that the model's has covered. Otherwise
            // they can only mean the one that they see.
            let back = (visible || typed && self.busy) && self.give(theirs, !visible)?;
            debug!("the keyboard goes back to {theirs:?}: {back}");
            match back {
                true => self.seat.returned()?,
                false => self.theirs = self.seen,
            }
        }
        Ok(())
    }

    /// The keyboard is all the user's again, wherever they are.
    fn let_go(&mut self) -> Result<()> {
        (self.kept, self.guarded, self.untidy) = (false, false, true);
        (self.room, self.waits) = (false, None);
        let r = self.seat.guard(&[]);
        self.seat.pass_on().and(r).map(|_| ())
    }

    /// Gives a window the keyboard. It comes to the front only if there is no other way.
    fn give(&mut self, w: S::Window, mut raise: bool) -> Result<bool> {
        loop {
            self.seat.activate(w, raise)?;
            let start = Instant::now();
            while start.elapsed() < if raise { ARRIVE } else { SETTLE } {
                self.seen = self.seat.focus()?.or(self.seen);
                if self.seen == Some(w) {
                    return Ok(true);
                }
                sleep(Duration::from_millis(3));
            }
            if raise {
                return Ok(false);
            }
            raise = true;
        }
    }

    /// The model's window gets the keyboard.
    fn enter(&mut self) -> Result<()> {
        self.settle()?;
        let Some(ours) = self.ours else {
            ensure!(
                !self.busy,
                "the user has the keyboard; click into the window first"
            );
            // The user looks at the window they mean, as they would with somebody at the keys.
            self.ours = self.seen;
            ensure!(
                self.ours.is_some(),
                "no window has the keyboard; click into one first"
            );
            return Ok(());
        };
        if Some(ours) != self.seen {
            debug!("back to {ours:?} from {:?}", self.seen);
            let raise = !self.seat.visible(ours)?;
            ensure!(
                self.give(ours, raise)?,
                "cannot get back to the window that the model worked in; click into it first"
            );
            self.guard()?;
            sleep(S::DEAF);
        }
        Ok(())
    }

    /// The user types, or may want to.
    fn wanted(&mut self) -> Result<bool> {
        // A click may take the keyboard to another window, and what we type after it.
        if self.buttons == 0 && self.seat.holding()? {
            return Ok(true);
        }
        match self.caught(true)? {
            Caught::Nothing => {}
            Caught::Something if self.first() => {}
            _ => return Ok(true),
        }
        // Keys that are not caught would mix with ours.
        let mixes = !self.guarded || !self.room && self.theirs == self.seen;
        let turn = self.busy && !self.guarded && self.struck >= TURN;
        Ok(turn || mixes && self.keys == 0 && self.pressed()?)
    }

    /// Whether the model writes on although a key of the user's waits. Somebody who types without
    /// a break would leave it no time for anything.
    fn first(&mut self) -> bool {
        let since = *self.waits.get_or_insert_with(Instant::now);
        self.busy && since.elapsed() < ROOM
    }

    /// Presses keys that belong together. False if the user goes first.
    fn press(&mut self, keys: &[(S::Key, bool)]) -> Result<bool> {
        self.check_user()?;
        if self.wanted()? {
            return Ok(false);
        }
        ensure!(!self.timing.cancelled(), "cancelled");
        if !self.seat.strike(keys, self.busy)? {
            return Ok(false);
        }
        let n = keys.iter().filter(|k| k.1).count();
        if n > 0 {
            self.timing.sent_input();
        }
        self.struck += n;
        // A complete chord or Unicode character is one strike. The executor
        // adds the longer deliberate pause between strikes, outside the guard.
        let ms = if self.timing.speed == ActionSpeed::Fast {
            1
        } else {
            2
        };
        self.timing.pause(Duration::from_millis(ms) * n as u32);
        Ok(true)
    }

    /// The same for keys that write nothing. They may open a menu.
    fn command(&mut self, keys: &[(S::Key, bool)]) -> Result<bool> {
        self.seat.brace()?;
        let done = self.press(keys)?;
        if done && S::OPENS > Duration::ZERO {
            self.tapped = Some((Instant::now(), S::OPENS));
        }
        Ok(done)
    }

    /// Whether a key is down.
    fn pressed(&mut self) -> Result<bool> {
        Ok(self.held.any(self.seat.pressed()?, Instant::now()))
    }

    /// Whether the user has a menu or the like open. Finding that out may take a while, and we
    /// ask all the time.
    fn chooses(&mut self, word: bool) -> Result<bool> {
        if self.chose.is_none_or(|t| t.elapsed() >= GLANCE) {
            let now = self.seat.chooses(word)?;
            self.chose = now.then(Instant::now);
        }
        Ok(self.chose.is_some())
    }

    fn try_begin(&mut self, user: User) -> Result<bool> {
        if self.bout != user.bout {
            (self.bout, self.ours) = (user.bout, None);
        }
        self.look(user)?;
        self.hit = None;
        match self.caught(user.stops)? {
            Caught::Nothing => {}
            Caught::Esc => return Ok(false),
            Caught::Something => {
                self.hand_back(true)?;
                self.timing.guarded_key()?;
                return Ok(false);
            }
        }
        if self.pressed()? || user.lately && self.chooses(user.word)? {
            return Ok(false);
        }
        let kept = std::mem::replace(&mut self.kept, true);
        if !kept {
            self.theirs = self.seen;
        }
        (self.room, self.waits) = (true, None);
        self.guard()?;
        if self.room && self.pressed()? {
            // That one was quicker.
            match kept {
                true => self.close()?,
                false => self.let_go()?,
            }
            return Ok(false);
        }
        (self.acts, self.struck) = (true, 0);
        (self.busy, self.untidy) = (user.busy, true);
        self.aftermath = Some(Instant::now() + AFTERMATH);
        Ok(true)
    }

    fn try_end(&mut self) -> Result<()> {
        if self.timing.yielded() {
            return self.yield_input();
        }
        if self.buttons == 0 && self.loan.as_ref().is_some_and(|l| l.until.is_none()) {
            // The model moved its pointer, but did not come to click.
            self.give_back()?;
        }
        if std::mem::take(&mut self.acts) {
            self.acted = Instant::now();
            // The window that it was turned off for still has the keyboard.
            self.seat.plain(false)?;
            self.settle()?;
            // A refused press never reached arrive(). Track the focus we
            // borrowed before replaying guarded keys. A physical press or
            // another switch means the user has chosen their own window.
            if let Some(w) = self.seat.take_activation() {
                let now = self.seat.focus()?;
                if self.seat.holding()? || (now != Some(w) && now != self.seen) {
                    self.theirs = now;
                }
                self.seen = now;
            }
            self.pause()?;
            self.close()?;
        }
        Ok(())
    }

    /// Abandon a half-prepared click without keeping a guard for the next
    /// one. Never switch back over a user's deliberate click or window switch.
    fn yield_input(&mut self) -> Result<()> {
        self.acts = false;
        self.still = None;
        self.aftermath = None;
        self.tapped = None;
        self.clicked = None;
        let activation = self.seat.take_activation().or(self.hit.take());
        if self.buttons == 0 {
            self.give_back()?;
        }
        self.seat.plain(false)?;
        if !self.kept {
            return Ok(());
        }
        let user = self.timing.user().unwrap_or_default();
        let typed = self.caught(true)? == Caught::Something;
        let now = self.seat.focus()?;
        let changed = now != self.seen && now != activation && now != self.ours;
        if changed
            || user.switches
            || self.seat.holding()?
            || user.clicks && {
                let at = self.seat.cursor()?;
                self.seat.under(at)? == now
            }
        {
            self.theirs = now;
        }
        self.seen = now;
        self.hand_back(typed)
    }

    fn try_rest(&mut self, user: User) -> Result<Option<Duration>> {
        let now = Instant::now();
        let hovers = self.loan.as_ref().and_then(|l| Some((l.put, l.until?)));
        if let Some((put, until)) = hovers {
            if now >= until || user.busy || off(put, self.seat.cursor()?) {
                self.give_back()?;
            }
        }
        let alert = self.aftermath.is_some() || self.kept;
        // Don't adopt a newly focused window while a key is held. The hold
        // loop checks its original target and must release before any handoff.
        if self.keys == 0 && alert && self.looked.elapsed() >= GLANCE {
            self.look(user)?;
        }
        self.aftermath = self.aftermath.filter(|t| now < *t);
        if self.kept {
            // Keys that cannot be caught make them busy, too. Where a click leads is not for us to
            // say: into the model's window, or into one that is about to get the keyboard.
            let began = user.busy && !self.busy && !user.clicks;
            let typed = self.caught(user.stops)? == Caught::Something || !self.guarded && began;
            let theirs = self.theirs.is_none_or(|w| Some(w) == self.seen);
            // While the model is about to click, the keyboard is still where it was. And a key that
            // it holds would go on in the user's window; it will be up in a moment.
            let over = theirs || self.acted.elapsed() >= REST;
            if typed && self.keys == 0 || !self.acts && over {
                self.hand_back(typed)?;
            }
        }
        if self.untidy && self.acted.elapsed() >= LINGER {
            self.untidy = !self.seat.tidy()?;
        }
        Ok(if self.kept || self.loan.is_some() {
            Some(BLINK)
        } else if self.aftermath.is_some() {
            Some(GLANCE)
        } else if self.untidy {
            Some(LINGER)
        } else {
            None
        })
    }

    /// Something went wrong. Whatever it was, the user's keyboard must work.
    fn failed(&mut self, what: &str, e: &anyhow::Error) {
        warn!("{what}: {e:#}");
        if let Err(e) = self.seat.plain(false).and(self.let_go()) {
            warn!("letting go of the keyboard: {e:#}");
        }
    }
}

impl<S: Seat> InputDriver for Borrow<S> {
    fn watch_frames(&self, hint: &crate::executor::FrameHint) {
        self.seat.watch_frames(hint);
    }

    fn input_target(
        &mut self,
        points: &[Point],
        user: User,
        frame: Option<u32>,
    ) -> Result<Option<InputTarget>> {
        let points: Vec<_> = points.iter().map(|&p| self.os(p)).collect();
        let ours = self.ours.filter(|_| user.bout == self.bout);
        // A key caught while the model has borrowed focus belongs to the
        // user's previous window, unless they explicitly chose another one.
        let borrowed_from = self
            .theirs
            .filter(|_| self.kept && self.guarded && !user.clicks && !user.switches);
        self.seat.input_target(&points, ours, borrowed_from, frame)
    }

    fn start_action(&mut self, timing: ActionTiming) {
        self.seat.start_action(&timing);
        self.timing = timing;
    }

    #[cfg(target_os = "macos")]
    fn launch_app(&mut self, app: MacApp) -> Result<()> {
        self.check_user()?;
        if self.buttons != 0
            || self.keys != 0
            || self.seat.holding()?
            || self.caught(true)? != Caught::Nothing
        {
            return Err(crate::executor::interrupted(
                "input in progress before launch",
            ));
        }
        self.timing.check_launch(&app)?;
        // Return any hover and release the old window's guard before the
        // switch. Neither a queued key nor a later rest() may pull focus back.
        self.give_back()?;
        self.let_go()?;
        self.acts = false;
        self.aftermath = None;
        self.ours = None;
        self.theirs = None;
        self.seat.launch_app(app)
    }

    fn protect(&mut self, keep_off: KeepOff) {
        self.seat.protect(keep_off);
    }

    fn checks_clicks(&self) -> bool {
        true
    }

    fn native_text(&self) -> bool {
        true
    }
    fn move_to(&mut self, p: Point) -> Result<()> {
        let was = std::mem::replace(&mut self.at, p);
        if self.loan.is_some() {
            if let Err(e) = self.act(&[]) {
                // A refused drag step never moved the pointer. Cleanup must
                // release at the last accepted position.
                self.at = was;
                return Err(e);
            }
        }
        Ok(())
    }

    // Nobody but the user needs to see the way there.
    fn pass(&mut self, p: Point) -> Result<()> {
        // These are overlay-only positions. An interrupted drag must
        // release at the last position actually delivered to the window.
        if self.buttons == 0 || self.timing.sharing.is_none() {
            self.at = p;
        }
        Ok(())
    }

    fn to_os(&self, p: Point) -> (i32, i32) {
        self.os(p)
    }

    fn button(&mut self, b: MouseButton, dir: Dir) -> Result<()> {
        match dir {
            Dir::Click => self.click(b, 1),
            Dir::Press => self.down(b),
            Dir::Release => {
                let r = self.up(b);
                self.done(b).and(r)
            }
        }
    }

    fn free(&mut self) -> Result<bool> {
        self.wait_for_it(DRAG)?;
        // The click may take the keyboard elsewhere, and an input method does not like that in the
        // middle of a word.
        Ok(self.room || !self.pressed()?)
    }

    fn click(&mut self, b: MouseButton, count: u32) -> Result<()> {
        self.ready()?;
        let r = self.strike(b, count);
        // Whatever happened, the user gets the cursor back.
        self.done(b).and(r)
    }

    fn with(&mut self, mods: &[String]) -> Result<bool> {
        let keys: Result<_> = mods.iter().map(|k| self.seat.find(k)).collect();
        self.with = keys?;
        Ok(true)
    }

    fn hover(&mut self) -> Result<()> {
        if self.buttons == 0 {
            self.wait_for_it(DRAG)?;
            ensure!(!self.timing.cancelled(), "cancelled");
            self.check_user()?;
            self.act(&[])?;
            if let Some(loan) = &mut self.loan {
                loan.until = Some(Instant::now() + HOVER);
            }
        }
        Ok(())
    }

    fn scroll(&mut self, dx: i32, dy: i32) -> Result<()> {
        self.wait_for_it(BRIEFLY)?;
        ensure!(!self.timing.cancelled(), "cancelled");
        self.check_user()?;
        let r = self.dart(&[Act::Wheel(dx, dy)]);
        self.done(MouseButton::Left).and(r)
    }

    fn key(&mut self, key: &str, dir: Dir) -> Result<()> {
        let key = self.seat.find(key)?;
        if dir == Dir::Release {
            // This one cannot wait.
            self.keys = self.keys.saturating_sub(1);
            return self.seat.strike(&[(key, false)], true).map(|_| ());
        }
        let taps = [(key, true), (key, false)];
        let n = if dir == Dir::Press { 1 } else { 2 };
        ensure!(self.command(&taps[..n])?, "the user has the keyboard");
        self.keys += usize::from(dir == Dir::Press);
        Ok(())
    }

    fn chord(&mut self, mods: &[String], keys: &[String]) -> Result<bool> {
        let mut all = Vec::new();
        for k in mods {
            all.push((self.seat.find(k)?, true));
        }
        for k in keys {
            let k = self.seat.find(k)?;
            all.extend([(k, true), (k, false)]);
        }
        for i in (0..mods.len()).rev() {
            all.push((all[i].0, false));
        }
        self.command(&all)
    }

    fn text(&mut self, s: &str) -> Result<usize> {
        let all = self.seat.spell(s, BURST)?;
        for (n, keys) in all.iter().enumerate() {
            if !self.press(keys)? {
                return Ok(n);
            }
        }
        Ok(all.len())
    }

    fn cursor(&mut self) -> Result<Option<Point>> {
        Ok(Some(self.at))
    }

    fn begin(&mut self, user: User) -> Result<bool> {
        let r = self.try_begin(user);
        if let Err(e) = &r {
            if self.timing.yielded() {
                return r;
            }
            self.failed("asking for the keyboard", e);
        }
        r
    }

    fn face(&mut self) -> Result<()> {
        self.check_user()?;
        if self.keys > 0 {
            // rest() cannot propagate errors. The hold loop calls face()
            // before each rest so that a failed repeat ends the hold.
            if self.caught(true)? != Caught::Nothing {
                return Err(crate::executor::interrupted("user interrupted key hold"));
            }
            return self.seat.repeat();
        }
        self.enter()?;
        self.seat.plain(true)
    }

    fn end(&mut self) {
        if let Err(e) = self.try_end() {
            self.failed("giving the keyboard back", &e);
        }
    }

    fn rest(&mut self, user: User) -> Option<Duration> {
        self.try_rest(user).unwrap_or_else(|e| {
            self.failed("looking after the cursor and the keyboard", &e);
            None
        })
    }

    fn stopped(&mut self) -> bool {
        std::mem::take(&mut self.stopped)
    }

    fn discard_stop_key(&mut self) {
        // The poller and the worker see the same press independently. A
        // cancellation can arrive before begin(), or during a wait, when
        // end() has no active keyboard loan to finish. Do not arm a latch:
        // the next key after cancellation must still belong to the user.
        if !self.busy && self.kept {
            if let Err(e) = self.seat.caught().and_then(|key| match key {
                Caught::Esc => self.seat.forget(),
                _ => Ok(()),
            }) {
                warn!("discarding the stop key: {e:#}");
            }
        }
    }

    fn leave(&mut self) {
        if self.buttons == 0 {
            if let Err(e) = self.give_back() {
                warn!("giving the cursor back: {e:#}");
            }
        }
    }
}

impl<S: Seat> Drop for Borrow<S> {
    fn drop(&mut self) {
        self.buttons = 0;
        self.leave();
        let _ = self.seat.plain(false);
        let _ = self.hand_back(false);
        let _ = self.seat.tidy();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    /// Windows have numbers. 0 is none.
    #[derive(Default)]
    struct World {
        keep_off: KeepOff,
        before_strike: Option<Hook>,
        log: Vec<String>,
        cursor: (i32, i32),
        down: bool,
        focus: u32,
        activation: Option<u32>,
        /// What is under the cursor, and what a click there gives the keyboard to.
        under: u32,
        click: Option<u32>,
        hidden: Vec<u32>,
        /// Which belong to the same program.
        akin: Vec<(u32, u32)>,
        /// Since when a menu has been open.
        menu: Option<Instant>,
        guarded: Vec<u32>,
        cannot_guard: bool,
        /// What the user typed since the guard caught them.
        caught: Vec<&'static str>,
        /// They press a key just before there is a guard.
        quick: bool,
        /// They hold a key, one that changes clicks, too, for so many looks.
        holds: bool,
        bent: usize,
        pen: bool,
        /// They have a menu open; and an input method is on, in these windows.
        chooses: bool,
        method: Vec<u32>,
        off: Option<u32>,
    }

    type Hook = Box<dyn Fn()>;

    /// The hook runs whenever somebody looks at the mouse, or for a menu.
    #[derive(Clone, Default)]
    struct Fake(Rc<RefCell<World>>, Rc<RefCell<Option<Hook>>>);

    impl Seat for Fake {
        type Window = u32;
        type Key = char;
        #[cfg(target_os = "macos")]
        fn launch_app(&mut self, app: MacApp) -> Result<()> {
            let mut world = self.0.borrow_mut();
            world.log.push(format!("launch_app {}", app.name()));
            world.focus = 3;
            Ok(())
        }
        fn protect(&mut self, keep_off: KeepOff) {
            self.0.borrow_mut().keep_off = keep_off;
        }
        fn cursor(&mut self) -> Result<Way> {
            Ok(self.0.borrow().cursor)
        }
        fn brace(&mut self) -> Result<()> {
            if let Some(change) = self.0.borrow_mut().before_strike.take() {
                change();
            }
            Ok(())
        }
        fn holding(&mut self) -> Result<bool> {
            if let Some(f) = &*self.1.borrow() {
                f();
            }
            Ok(self.0.borrow().down)
        }
        fn bent(&mut self) -> Result<bool> {
            let mut w = self.0.borrow_mut();
            let any = w.bent > 0 || w.caught.contains(&"shift");
            w.bent = w.bent.saturating_sub(1);
            Ok(any)
        }
        fn act(&mut self, what: &[Act], with: &[char]) -> Result<Way> {
            let mut w = self.0.borrow_mut();
            check_mouse(what, &w.keep_off)?;
            let mut way = (0, 0);
            let mut all: Vec<_> = with.iter().map(|k| format!("with {k}")).collect();
            for a in what {
                all.push(match *a {
                    Act::Go(to) => {
                        way = plus(way, minus(to, w.cursor));
                        w.cursor = to;
                        format!("go {} {}", to.0, to.1)
                    }
                    Act::Back(so_far) => {
                        w.cursor = minus(w.cursor, plus(so_far, way));
                        way = (0, 0);
                        format!("back to {} {}", w.cursor.0, w.cursor.1)
                    }
                    Act::Down(_) => {
                        w.down = true;
                        w.focus = w.click.unwrap_or(w.focus);
                        "down".into()
                    }
                    Act::Up(_) => {
                        w.down = false;
                        "up".into()
                    }
                    Act::Wheel(dx, dy) => format!("wheel {dx} {dy}"),
                });
            }
            w.log.push(all.join(", "));
            Ok(way)
        }
        fn placed(&mut self) -> Result<bool> {
            Ok(self.0.borrow().pen)
        }
        fn menu(&mut self) -> Result<bool> {
            if let Some(f) = &*self.1.borrow() {
                f();
            }
            Ok(self.0.borrow().menu.is_some_and(|t| t <= Instant::now()))
        }
        fn chooses(&mut self, _word: bool) -> Result<bool> {
            Ok(self.0.borrow().chooses)
        }
        fn plain(&mut self, on: bool) -> Result<()> {
            let mut w = self.0.borrow_mut();
            let focus = w.focus;
            if on && w.method.contains(&focus) {
                w.method.retain(|x| *x != focus);
                w.off = Some(focus);
            } else if !on && w.off.take().is_some() {
                w.method.push(focus);
            }
            Ok(())
        }
        fn find(&mut self, key: &str) -> Result<char> {
            Ok(key.chars().next().unwrap())
        }
        fn spell(&mut self, text: &str, most: usize) -> Result<Vec<Strokes<char>>> {
            let some = text.chars().take(most);
            Ok(some.map(|c| vec![(c, true), (c, false)]).collect())
        }
        fn strike(&mut self, keys: &[(char, bool)], first: bool) -> Result<bool> {
            let mut w = self.0.borrow_mut();
            let down: String = keys.iter().filter(|k| k.1).map(|k| k.0).collect();
            if !w.caught.is_empty() && !first && !down.is_empty() {
                return Ok(false);
            }
            let method = if w.method.contains(&w.focus) { "?" } else { "" };
            let line = format!("{down}{method} in {}", w.focus);
            w.log.push(line);
            Ok(true)
        }
        fn pressed(&mut self) -> Result<Set> {
            Ok(Set::from_iter(self.0.borrow().holds.then_some(7)))
        }
        fn focus(&mut self) -> Result<Option<u32>> {
            Ok(Some(self.0.borrow().focus).filter(|w| *w != 0))
        }
        fn take_activation(&mut self) -> Option<u32> {
            self.0.borrow_mut().activation.take()
        }
        fn activate(&mut self, window: u32, raise: bool) -> Result<()> {
            let mut w = self.0.borrow_mut();
            w.focus = window;
            if raise {
                w.hidden.retain(|x| *x != window);
                w.log.push(format!("raise {window}"));
            }
            Ok(())
        }
        fn under(&mut self, _: Way) -> Result<Option<u32>> {
            Ok(Some(self.0.borrow().under).filter(|w| *w != 0))
        }
        fn visible(&mut self, w: u32) -> Result<bool> {
            Ok(!self.0.borrow().hidden.contains(&w))
        }
        fn akin(&mut self, a: u32, b: u32) -> Result<bool> {
            Ok(a == b || self.0.borrow().akin.contains(&(a, b)))
        }
        fn guard(&mut self, windows: &[u32]) -> Result<bool> {
            let mut w = self.0.borrow_mut();
            if !w.cannot_guard {
                w.guarded = windows.to_vec();
            }
            w.holds |= !windows.is_empty() && std::mem::take(&mut w.quick);
            Ok(!w.cannot_guard)
        }
        fn caught(&mut self) -> Result<Caught> {
            Ok(match self.0.borrow().caught.first() {
                None => Caught::Nothing,
                Some(&"esc") => Caught::Esc,
                Some(_) => Caught::Something,
            })
        }
        fn forget(&mut self) -> Result<()> {
            self.0.borrow_mut().caught.clear();
            Ok(())
        }
        fn pass_on(&mut self) -> Result<()> {
            let mut w = self.0.borrow_mut();
            for k in std::mem::take(&mut w.caught) {
                let method = if w.method.contains(&w.focus) { "?" } else { "" };
                let line = format!("user's {k}{method} in {}", w.focus);
                w.log.push(line);
            }
            Ok(())
        }
    }

    const WATCHES: User = User {
        busy: false,
        lately: false,
        word: false,
        clicks: false,
        switches: false,
        bout: 0,
        stops: true,
    };
    const BUSY: User = User {
        busy: true,
        ..WATCHES
    };
    const CLICKS: User = User {
        clicks: true,
        ..BUSY
    };
    const SWITCHES: User = User {
        switches: true,
        ..BUSY
    };

    /// The user works in window 1, the model is about to click into window 2.
    fn driver() -> (Borrow<Fake>, Fake) {
        let seat = Fake::default();
        {
            let mut w = seat.0.borrow_mut();
            w.cursor = (500, 500);
            w.focus = 1;
            (w.under, w.click) = (2, Some(2));
        }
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
        /// The model clicks there next.
        fn put(&self, under: u32, click: Option<u32>) {
            let mut w = self.0.borrow_mut();
            (w.under, w.click) = (under, click);
        }
        /// The window that has the keyboard, and those that are guarded.
        fn state(&self) -> (u32, Vec<u32>) {
            let w = self.0.borrow();
            (w.focus, w.guarded.clone())
        }
        fn user_types(&self, k: &'static str) {
            let mut w = self.0.borrow_mut();
            if w.guarded.contains(&w.focus) || !w.caught.is_empty() {
                w.caught.push(k);
            } else {
                let line = format!("user's {k} in {}", w.focus);
                w.log.push(line);
            }
        }
    }

    fn act(d: &mut Borrow<Fake>, user: User, f: impl FnOnce(&mut Borrow<Fake>) -> Result<()>) {
        assert!(d.begin(user).unwrap());
        f(d).unwrap();
        d.end();
    }

    fn click(d: &mut Borrow<Fake>) -> Result<()> {
        d.click(MouseButton::Left, 1)
    }

    fn write(d: &mut Borrow<Fake>) -> Result<()> {
        d.face()?;
        assert_eq!(d.text("x")?, 1);
        Ok(())
    }

    /// Time passes.
    fn rest(d: &mut Borrow<Fake>, user: User) {
        d.looked -= GLANCE;
        d.rest(user);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn launch_app_does_not_return_focus_to_the_previous_window() {
        let (mut d, seat) = driver();
        act(&mut d, WATCHES, click);
        assert_eq!(seat.state().0, 2);
        seat.log();
        d.start_action(ActionTiming {
            authorized_app: Some(MacApp::Preview),
            ..Default::default()
        });
        act(&mut d, WATCHES, |d| d.launch_app(MacApp::Preview));
        rest(&mut d, WATCHES);
        assert_eq!(seat.log(), ["launch_app Preview"]);
        assert_eq!(seat.state(), (3, vec![]));
        act(&mut d, WATCHES, write);
        assert_eq!(seat.log(), ["x in 3"]);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn launch_app_leaves_a_guarded_key_in_its_original_window() {
        let (mut d, seat) = driver();
        d.start_action(ActionTiming {
            authorized_app: Some(MacApp::Notes),
            ..sharing(true)
        });
        assert!(d.begin(WATCHES).unwrap());
        seat.user_types("x");
        assert!(d.launch_app(MacApp::Notes).is_err());
        d.end();
        assert_eq!(seat.log(), ["user's x in 1"]);
        assert_eq!(seat.state(), (1, vec![]));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn launch_app_cancelled_during_hand_checks_never_reaches_the_seat() {
        let (mut d, seat) = driver();
        let timing = ActionTiming {
            authorized_app: Some(MacApp::Notes),
            ..Default::default()
        };
        let epoch = timing.epoch.clone();
        d.start_action(timing);
        assert!(d.begin(WATCHES).unwrap());
        *seat.1.borrow_mut() = Some(Box::new(move || {
            epoch.store(1, std::sync::atomic::Ordering::SeqCst);
        }));
        let err = d.launch_app(MacApp::Notes).unwrap_err();
        assert!(err.is::<crate::executor::Refused>());
        d.end();
        assert!(seat.log().is_empty());
        assert_eq!(seat.state(), (1, vec![]));
    }

    #[test]
    fn a_click_borrows_the_cursor_too_quickly_to_be_seen() {
        let (mut d, seat) = driver();
        InputDriver::pass(&mut d, Point::new(20, 20)).unwrap();
        d.move_to(Point::new(40, 60)).unwrap();
        assert_eq!(seat.log(), [""; 0]);
        click(&mut d).unwrap();
        assert_eq!(seat.log(), ["go 1020 30, down, up, back to 500 500"]);
        assert_eq!(d.cursor().unwrap(), Some(Point::new(40, 60)));
        d.scroll(0, 3).unwrap();
        assert_eq!(seat.log(), ["go 1020 30, wheel 0 3, back to 500 500"]);
        // These take a little longer.
        d.click(MouseButton::Left, 2).unwrap();
        d.click(MouseButton::Right, 1).unwrap();
        let tap = "go 1020 30, down, up";
        let back = "back to 500 500";
        assert_eq!(seat.log(), [tap, tap, back, tap, back]);
    }

    #[tokio::test]
    async fn a_change_inside_the_driver_returns_stale_to_the_executor() {
        use crate::executor::{Executor, FrameHint, Rig};
        use crate::takeover::Takeover;
        use crate::watch::Unwatched;
        use kotodama_proto::{Action, ActionStatus, Size, StreamGeometry};
        use std::sync::{atomic::Ordering, Arc};

        let hint = Arc::new(FrameHint::default());
        hint.next_seq.store(8, Ordering::SeqCst);
        let size = Size::new(800, 600);
        let rig = Rig {
            geometry: StreamGeometry::new(size, size),
            clock: kotodama_media::SessionClock::start(),
            hint: hint.clone(),
            takeover: Arc::new(Takeover::new(true)),
            watch: Arc::new(Unwatched),
            glide: false,
            keep_off: Default::default(),
        };
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let ex = Executor::spawn(
            move || {
                let (driver, seat) = driver();
                // After the executor's last check, inside Borrow::strike.
                seat.0.borrow_mut().before_strike = Some(Box::new(move || hint.mark_any_change()));
                Ok(Box::new(driver))
            },
            rig,
            tx,
        )
        .unwrap();
        let click = Action::Click {
            at: Some(Point::new(100, 10)),
            button: MouseButton::Left,
            count: 1,
            modifiers: vec![],
        };
        ex.submit_strict("strict".into(), click.clone(), Some(7));
        assert_eq!(rx.recv().await.unwrap().status, ActionStatus::Stale);
        ex.submit("ordinary".into(), click, Some(7));
        assert_eq!(rx.recv().await.unwrap().status, ActionStatus::Done);
        ex.quit().await;
    }

    #[test]
    fn a_changed_frame_never_blocks_a_release_or_the_return_trip() {
        use std::sync::{atomic::Ordering, Arc};
        let (mut d, seat) = driver();
        let hint = Arc::new(crate::executor::FrameHint::default());
        hint.next_seq.store(8, Ordering::SeqCst);
        d.start_action(ActionTiming {
            strict_frame: Some((hint.clone(), 7)),
            ..Default::default()
        });
        d.button(MouseButton::Left, Dir::Press).unwrap();
        hint.mark_any_change();
        d.button(MouseButton::Left, Dir::Release).unwrap();
        assert!(!seat.0.borrow().down);
        assert_eq!(seat.0.borrow().cursor, (500, 500));
        assert!(click(&mut d).unwrap_err().is::<crate::executor::Refused>());
        assert_eq!(
            seat.log(),
            ["go 1050 5, down", "go 1050 5, up", "back to 500 500"]
        );
    }

    #[test]
    fn checks_the_destination_of_the_virtual_mouse() {
        struct Windows;
        impl crate::keep_off::Windows for Windows {
            fn at(&self, at: Way) -> Result<Vec<u32>> {
                Ok(vec![if at == (1050, 5) { 2 } else { 1 }])
            }
            fn focused(&self) -> Result<Vec<u32>> {
                Ok(vec![1])
            }
        }

        let (mut d, seat) = driver();
        d.protect(KeepOff::fake(&[2], Windows));
        assert!(click(&mut d).is_err());
        assert!(d.scroll(0, 1).is_err());
        assert!(d.button(MouseButton::Left, Dir::Press).is_err());
        assert_eq!(d.buttons, 0);
        assert!(seat.log().is_empty());
        d.move_to(Point::new(40, 60)).unwrap();
        click(&mut d).unwrap();
        assert_eq!(seat.log(), ["go 1020 30, down, up, back to 500 500"]);
    }

    #[test]
    fn modifiers_belong_to_whoever_holds_them() {
        let (mut d, seat) = driver();
        assert!(d.with(&["ctrl".into()]).unwrap());
        click(&mut d).unwrap();
        d.with(&[]).unwrap();
        seat.0.borrow_mut().bent = 3;
        click(&mut d).unwrap();
        assert_eq!(seat.0.borrow().bent, 0);
        let tap = "go 1050 5, down, up, back to 500 500";
        assert_eq!(seat.log(), [&format!("with c, {tap}"), tap]);
        // Somebody who never lets go of the key.
        seat.0.borrow_mut().bent = usize::MAX;
        assert!(click(&mut d).is_err());
        assert_eq!(seat.log(), [""; 0]);
    }

    #[test]
    fn a_key_that_is_held_back_is_not_waited_for() {
        let (mut d, seat) = driver();
        act(&mut d, WATCHES, click);
        assert_eq!(seat.state(), (2, vec![2]));
        seat.log();
        act(&mut d, WATCHES, |d| {
            seat.user_types("shift");
            click(d)
        });
        let tap = "go 1050 5, down, up, back to 500 500";
        assert_eq!(seat.log(), ["user's shift in 1", tap]);
        assert_eq!(seat.state(), (2, vec![2]));
    }

    #[test]
    fn a_drag_keeps_it_and_the_users_own_movement_counts() {
        let (mut d, seat) = driver();
        d.move_to(Point::new(0, 0)).unwrap();
        d.button(MouseButton::Left, Dir::Press).unwrap();
        d.end();
        d.move_to(Point::new(20, 0)).unwrap();
        // The user pushes the mouse a little.
        seat.0.borrow_mut().cursor.1 += 30;
        d.move_to(Point::new(40, 0)).unwrap();
        d.button(MouseButton::Left, Dir::Release).unwrap();
        assert_eq!(
            seat.log(),
            [
                "go 1000 0, down",
                "go 1010 0",
                "go 1020 0",
                "go 1020 0, up",
                "back to 500 530"
            ]
        );
        // A pen has told us where it is.
        d.button(MouseButton::Left, Dir::Press).unwrap();
        seat.0.borrow_mut().pen = true;
        d.button(MouseButton::Left, Dir::Release).unwrap();
        assert_eq!(seat.log(), ["go 1020 0, down", "go 1020 0, up"]);
    }

    #[test]
    fn hovers_until_the_user_touches_the_mouse() {
        let (mut d, seat) = driver();
        let hover = |y: i32| {
            move |d: &mut Borrow<Fake>| {
                d.move_to(Point::new(0, y))?;
                d.hover()
            }
        };
        act(&mut d, WATCHES, hover(0));
        assert_eq!(seat.log(), ["go 1000 0"]);
        assert!(d.rest(WATCHES).is_some());
        assert_eq!(seat.log(), [""; 0]);
        // Something close by is reached directly.
        act(&mut d, WATCHES, hover(20));
        assert_eq!(seat.log(), ["go 1000 10", "go 1000 10"]);
        seat.0.borrow_mut().cursor.0 += 7;
        d.rest(WATCHES);
        assert_eq!(seat.log(), ["back to 507 500"]);
        // An action that comes to nothing gives it back, too.
        act(&mut d, WATCHES, hover(0));
        seat.log();
        act(&mut d, WATCHES, |d| d.move_to(Point::new(0, 40)));
        assert_eq!(seat.log(), ["go 1000 20", "back to 507 500"]);
    }

    #[test]
    fn interrupting_a_glide_does_not_drop_on_an_overlay_only_position() {
        let (mut d, seat) = driver();
        d.start_action(sharing(true));
        d.button(MouseButton::Left, Dir::Press).unwrap();
        d.pass(Point::new(400, 260)).unwrap();
        let share = d.timing.sharing.as_ref().unwrap();
        share
            .takeover
            .pointer_input((500, 500), None, share.clock.now_us());
        assert!(d.check_user().is_err());
        d.button(MouseButton::Left, Dir::Release).unwrap();
        d.end();
        assert_eq!(
            seat.log(),
            ["go 1050 5, down", "go 1050 5, up", "back to 500 500"]
        );
        assert!(!seat.0.borrow().down);
    }

    #[test]
    fn a_physical_drag_during_hover_keeps_the_users_position_and_button() {
        let (mut d, seat) = driver();
        d.start_action(sharing(true));
        act(&mut d, WATCHES, |d| d.hover());
        seat.log();
        {
            let mut w = seat.0.borrow_mut();
            w.cursor = (1123, 75);
            w.down = true;
        }
        rest(&mut d, CLICKS);
        assert!(d.loan.is_none());
        assert_eq!(seat.0.borrow().cursor, (1123, 75));
        assert!(seat.0.borrow().down);
        assert!(seat.log().is_empty());
    }

    #[test]
    fn an_existing_drag_at_the_target_cannot_be_waited_out_then_clicked() {
        let (mut d, seat) = driver();
        d.start_action(sharing(true));
        seat.0.borrow_mut().down = true;
        assert!(click(&mut d).is_err());
        assert!(d.timing.yielded());
        assert!(seat.0.borrow().down);
        seat.0.borrow_mut().down = false;
        assert!(click(&mut d).is_err());
        assert!(seat.log().is_empty());
    }

    #[test]
    fn waits_for_the_user_to_drop_what_they_drag() {
        let (mut d, seat) = driver();
        seat.0.borrow_mut().down = true;
        assert!(click(&mut d).is_err());
        assert_eq!(seat.log(), [""; 0]);
        seat.0.borrow_mut().down = false;
        click(&mut d).unwrap();
        assert_eq!(seat.log().len(), 1);
    }

    #[test]
    fn a_click_that_has_been_waited_for_does_not_wait_again() {
        let (mut d, seat) = driver();
        InputDriver::free(&mut d).unwrap();
        // It is known that the mouse rests.
        let looks = Rc::new(std::cell::Cell::new(0));
        let n = looks.clone();
        *seat.1.borrow_mut() = Some(Box::new(move || n.set(n.get() + 1)));
        d.wait_for_it(BRIEFLY).unwrap();
        assert_eq!(looks.get(), 1);
        // Somebody who begins to drag only now is not waited for long: other things are ready.
        seat.0.borrow_mut().down = true;
        let begun = Instant::now();
        assert!(click(&mut d).is_err());
        assert!(begun.elapsed() < DRAG / 2);
        assert_eq!(seat.log(), [""; 0]);
    }

    #[test]
    fn the_first_key_of_somebody_who_watched_is_theirs() {
        let (mut d, seat) = driver();
        act(&mut d, WATCHES, click);
        rest(&mut d, WATCHES);
        // What the model opened stays open.
        assert_eq!(seat.state(), (2, vec![2]));
        seat.log();
        seat.user_types("a");
        seat.user_types("b");
        assert_eq!(seat.log(), [""; 0]);
        rest(&mut d, WATCHES);
        assert_eq!(seat.log(), ["user's a in 1", "user's b in 1"]);
        assert_eq!(seat.state(), (1, vec![]));
        // The model waits until they let go.
        seat.0.borrow_mut().holds = true;
        assert!(!d.begin(BUSY).unwrap());
        seat.0.borrow_mut().holds = false;
        // It goes on where it was.
        act(&mut d, BUSY, write);
        assert_eq!(seat.log(), ["x in 2"]);
        assert_eq!(seat.state(), (1, vec![]));
    }

    fn sharing(keyboard: bool) -> ActionTiming {
        use crate::input::Sharing;
        use crate::takeover::{Interaction, Takeover};
        use std::sync::Arc;
        let takeover = Arc::new(Takeover::new(true));
        takeover.turn(true, 0);
        ActionTiming {
            sharing: Some(Arc::new(Sharing {
                target: Box::new(move |i| i != Interaction::Keyboard || keyboard),
                takeover,
                clock: Default::default(),
                source_us: 0,
                yielded: Default::default(),
                sent: Default::default(),
            })),
            ..Default::default()
        }
    }

    #[test]
    fn same_window_guard_gives_the_first_key_back_once_and_never_clicks() {
        let (mut d, seat) = driver();
        seat.put(1, Some(1));
        d.start_action(sharing(true));
        assert!(d.begin(BUSY).unwrap());
        seat.user_types("a");
        seat.user_types("b");
        assert!(click(&mut d).unwrap_err().is::<crate::executor::Refused>());
        assert!(d.timing.yielded());
        d.end();
        assert_eq!(seat.state(), (1, vec![]));
        assert_eq!(seat.log(), ["user's a in 1", "user's b in 1"]);
        assert!(!d.kept && !d.room && !d.stopped());
        // A decision on a fresh image starts without a stale guard or key.
        d.start_action(sharing(true));
        act(&mut d, WATCHES, click);
        assert_eq!(seat.log(), ["go 1050 5, down, up, back to 500 500"]);
    }

    #[test]
    fn another_window_keeps_its_keys_and_esc_remains_a_hard_stop() {
        let (mut d, seat) = driver();
        d.start_action(sharing(false));
        act(&mut d, BUSY, |d| {
            seat.user_types("x");
            click(d)
        });
        assert_eq!(
            seat.log(),
            ["go 1050 5, down, up, back to 500 500", "user's x in 1"]
        );
        assert!(!d.timing.yielded());
        d.start_action(sharing(true));
        assert!(d.begin(WATCHES).unwrap());
        d.face().unwrap();
        seat.user_types("esc");
        assert_eq!(d.text("z").unwrap(), 0);
        d.end();
        assert!(d.stopped());
        assert!(!d.timing.yielded());
        assert!(seat.log().is_empty());
    }

    #[test]
    fn handoff_after_activation_returns_focus_unless_the_user_switched() {
        for (focus, expected) in [(2, 1), (3, 3)] {
            let (mut d, seat) = driver();
            d.start_action(sharing(true));
            assert!(d.begin(BUSY).unwrap());
            d.aim().unwrap();
            seat.user_types("a");
            seat.0.borrow_mut().activation = Some(2);
            seat.0.borrow_mut().focus = focus;
            assert!(d.check_user().is_err());
            d.end();
            assert_eq!(seat.state(), (expected, vec![]));
            assert_eq!(seat.log(), [format!("user's a in {expected}")]);
            assert!(d.loan.is_none() && d.tapped.is_none() && !d.kept);
        }
    }

    #[test]
    fn refused_activation_returns_guarded_keys_without_stealing_a_new_focus() {
        for (now, held, expected) in [(2, false, 1), (3, false, 3), (2, true, 2)] {
            let (mut d, seat) = driver();
            assert!(d.begin(BUSY).unwrap());
            d.aim().unwrap();
            seat.user_types("a");
            // The driver has focused window 2 but refuses before Down.
            seat.0.borrow_mut().activation = Some(2);
            seat.0.borrow_mut().focus = now;
            seat.0.borrow_mut().down = held;
            d.end();
            assert_eq!(seat.state(), (expected, vec![]));
            assert_eq!(seat.0.borrow().down, held);
            assert_eq!(seat.log(), [format!("user's a in {expected}")]);
            assert!(d.clicked.is_none() && d.tapped.is_none());
        }
    }

    #[test]
    fn what_the_user_types_waits_until_the_click_is_done() {
        for user in [WATCHES, BUSY] {
            let (mut d, seat) = driver();
            act(&mut d, user, |d| {
                assert_eq!(seat.state(), (1, vec![1]));
                seat.user_types("a");
                seat.0.borrow_mut().holds = true;
                assert!(d.free()?);
                click(d)?;
                seat.user_types("b");
                Ok(())
            });
            let tap = "go 1050 5, down, up, back to 500 500";
            assert_eq!(seat.log(), [tap, "user's a in 1", "user's b in 1"]);
            assert_eq!(seat.state(), (1, vec![]));
        }
    }

    #[test]
    fn a_key_that_is_quicker_than_the_guard_goes_first() {
        let (mut d, seat) = driver();
        seat.0.borrow_mut().quick = true;
        assert!(!d.begin(BUSY).unwrap());
        assert_eq!(seat.state(), (1, vec![]));
        seat.0.borrow_mut().holds = false;
        // While they watch, the model keeps the keyboard.
        act(&mut d, WATCHES, click);
        seat.0.borrow_mut().quick = true;
        assert!(!d.begin(WATCHES).unwrap());
        assert_eq!(seat.state(), (2, vec![2]));
    }

    #[test]
    fn somebody_who_never_pauses_waits_for_a_few_keys() {
        let (mut d, seat) = driver();
        act(&mut d, BUSY, click);
        seat.log();
        act(&mut d, BUSY, |d| {
            d.face()?;
            seat.user_types("a");
            assert_eq!(d.text("xy")?, 2);
            d.waits = d.waits.map(|t| t - ROOM);
            assert_eq!(d.text("z")?, 0);
            Ok(())
        });
        assert_eq!(seat.log(), ["x in 2", "y in 2", "user's a in 1"]);
        assert_eq!(seat.state(), (1, vec![]));
    }

    #[test]
    fn a_key_in_the_middle_of_it_is_theirs_too() {
        let (mut d, seat) = driver();
        // Even while the click is on its way.
        act(&mut d, WATCHES, |d| {
            click(d)?;
            seat.user_types("a");
            Ok(())
        });
        assert_eq!(seat.log().last().unwrap(), "user's a in 1");
        act(&mut d, WATCHES, |d| {
            write(d)?;
            seat.user_types("b");
            assert_eq!(d.text("yz")?, 0);
            assert!(!d.chord(&["ctrl".into()], &["s".into()])?);
            Ok(())
        });
        assert_eq!(seat.log(), ["x in 2", "user's b in 1"]);
        // One that comes just before makes the model wait.
        act(&mut d, WATCHES, click);
        seat.log();
        seat.user_types("c");
        assert!(!d.begin(WATCHES).unwrap());
        assert_eq!(seat.log(), ["user's c in 1"]);
    }

    #[test]
    fn an_input_method_is_for_the_user_alone() {
        let (mut d, seat) = driver();
        seat.0.borrow_mut().method = vec![1, 2];
        act(&mut d, WATCHES, click);
        seat.log();
        act(&mut d, WATCHES, |d| {
            write(d)?;
            seat.user_types("a");
            assert_eq!(d.text("y")?, 0);
            Ok(())
        });
        assert_eq!(seat.log(), ["x in 2", "user's a? in 1"]);
        act(&mut d, BUSY, write);
        assert_eq!(seat.log(), ["x in 2"]);
        assert_eq!(seat.0.borrow().method, [1, 2]);
        // Even if something goes wrong.
        assert!(d.begin(WATCHES).unwrap());
        d.face().unwrap();
        assert_eq!(seat.0.borrow().method, [1]);
        drop(d);
        assert_eq!(seat.0.borrow().method, [1, 2]);
    }

    #[test]
    fn waits_while_the_user_chooses_from_a_menu() {
        let (mut d, seat) = driver();
        seat.0.borrow_mut().chooses = true;
        let lately = User {
            lately: true,
            ..BUSY
        };
        assert!(!d.begin(lately).unwrap());
        // Something that has been open for so long is nothing that they look at.
        assert!(d.begin(BUSY).unwrap());
        d.end();
        seat.0.borrow_mut().chooses = false;
        // It does not look all the time.
        assert!(!d.begin(lately).unwrap());
        sleep(GLANCE);
        assert!(d.begin(lately).unwrap());
    }

    #[test]
    fn cancelling_between_strikes_returns_the_cursor_and_restores_the_ime() {
        for typing in [false, true] {
            let (mut d, seat) = driver();
            let timing = ActionTiming {
                speed: ActionSpeed::Fast,
                ..Default::default()
            };
            let epoch = timing.epoch.clone();
            d.start_action(timing);
            seat.0.borrow_mut().method = vec![1];
            let world = seat.0.clone();
            *seat.1.borrow_mut() = Some(Box::new(move || {
                if !world.borrow().log.is_empty() {
                    epoch.store(1, std::sync::atomic::Ordering::SeqCst);
                }
            }));
            act(&mut d, WATCHES, |d| {
                if typing {
                    d.face()?;
                    assert!(d.text("你🙂").is_err());
                } else {
                    assert!(d.click(MouseButton::Left, 2).is_err());
                }
                Ok(())
            });
            if typing {
                assert_eq!(seat.log(), ["你 in 1"]);
                assert_eq!(seat.0.borrow().method, [1]);
            } else {
                assert_eq!(seat.log(), ["go 1050 5, down, up", "back to 500 500"]);
            }
        }
    }

    #[test]
    fn letters_go_one_by_one_and_chords_in_one_piece() {
        let (mut d, seat) = driver();
        act(&mut d, WATCHES, |d| {
            d.face()?;
            assert_eq!(d.text("你好")?, 2);
            assert_eq!(d.text("")?, 0);
            assert!(d.chord(&["ctrl".into(), "alt".into()], &["s".into()])?);
            d.key("shift", Dir::Press)?;
            d.key("shift", Dir::Release)
        });
        let all = ["你 in 1", "好 in 1", "cas in 1", "s in 1", " in 1"];
        assert_eq!(seat.log(), all);
    }

    #[test]
    fn after_a_while_the_keyboard_goes_back_by_itself() {
        let (mut d, seat) = driver();
        act(&mut d, WATCHES, click);
        d.acted -= REST;
        rest(&mut d, WATCHES);
        assert_eq!(seat.state(), (1, vec![]));
        act(&mut d, WATCHES, write);
        assert_eq!(seat.log().last().unwrap(), "x in 2");
        // Not to a window that cannot be seen any more.
        d.acted -= REST;
        seat.0.borrow_mut().hidden = vec![1];
        rest(&mut d, WATCHES);
        assert_eq!(seat.state(), (2, vec![]));
    }

    #[test]
    fn a_busy_user_keeps_the_keyboard() {
        let (mut d, seat) = driver();
        act(&mut d, BUSY, click);
        assert_eq!(seat.state(), (1, vec![]));
        seat.log();
        act(&mut d, BUSY, write);
        assert_eq!(seat.log(), ["x in 2"]);
        assert_eq!(seat.state(), (1, vec![]));
        // A dialog comes up. It is the model's.
        seat.0.borrow_mut().focus = 4;
        rest(&mut d, BUSY);
        assert_eq!(seat.state(), (1, vec![]));
        act(&mut d, BUSY, write);
        assert_eq!(seat.log(), ["x in 4"]);
        // The user goes to another window. That one is theirs.
        seat.0.borrow_mut().focus = 5;
        rest(&mut d, CLICKS);
        assert_eq!(seat.state(), (5, vec![]));
        act(&mut d, BUSY, write);
        assert_eq!(seat.log(), ["x in 4"]);
        assert_eq!(seat.state(), (5, vec![]));
    }

    #[test]
    fn a_new_window_belongs_to_whoever_uses_its_program() {
        let (mut d, seat) = driver();
        seat.0.borrow_mut().akin = vec![(1, 11), (2, 12)];
        act(&mut d, BUSY, click);
        // The user is busy with keys and clicks, but this is a dialog of the model's program.
        seat.0.borrow_mut().focus = 12;
        rest(&mut d, SWITCHES);
        assert_eq!(seat.state(), (1, vec![]));
        // And this one of the user's.
        seat.0.borrow_mut().focus = 11;
        rest(&mut d, BUSY);
        assert_eq!(seat.state(), (11, vec![]));
        act(&mut d, BUSY, write);
        assert_eq!(seat.log().last().unwrap(), "x in 12");
        assert_eq!(seat.state(), (11, vec![]));
    }

    #[test]
    fn a_slow_system_does_not_confuse_it() {
        let (mut d, seat) = driver();
        // The keyboard has not come to the clicked window yet.
        seat.put(2, None);
        act(&mut d, SWITCHES, click);
        seat.0.borrow_mut().focus = 2;
        rest(&mut d, SWITCHES);
        assert_eq!(seat.state(), (1, vec![]));
        // Long after that, it is the user who goes there.
        d.acted -= LATE;
        seat.0.borrow_mut().focus = 2;
        seat.put(1, None);
        rest(&mut d, SWITCHES);
        assert_eq!(seat.state(), (2, vec![]));
    }

    #[test]
    fn the_user_goes_elsewhere_while_the_model_waits_for_the_mouse() {
        let (mut d, seat) = driver();
        act(&mut d, WATCHES, click);
        assert_eq!(seat.state(), (2, vec![2]));
        // They begin to drag over their text, and with that they are back in their window.
        assert!(d.begin(WATCHES).unwrap());
        {
            let mut w = seat.0.borrow_mut();
            (w.focus, w.down, w.click) = (1, true, None);
        }
        let user = seat.clone();
        let drop = std::cell::Cell::new(0);
        *seat.1.borrow_mut() = Some(Box::new(move || {
            drop.set(drop.get() + 1);
            user.0.borrow_mut().down = drop.get() < 3;
        }));
        click(&mut d).unwrap();
        d.end();
        seat.0.borrow_mut().focus = 1;
        act(&mut d, BUSY, write);
        assert_eq!(seat.log().last().unwrap(), "x in 2");
        assert_eq!(seat.state(), (1, vec![]));
    }

    #[test]
    fn a_menu_is_no_window_to_work_in() {
        let (mut d, seat) = driver();
        act(&mut d, BUSY, click);
        // The menu that it opened has no name, and takes no keyboard.
        seat.put(0, None);
        act(&mut d, BUSY, click);
        seat.log();
        act(&mut d, BUSY, write);
        assert_eq!(seat.log(), ["x in 2"]);
    }

    #[test]
    fn nobody_types_into_nothing() {
        let lost = |d: &mut Borrow<Fake>, seat: &Fake, user: User| {
            seat.0.borrow_mut().focus = 0;
            rest(d, user);
            d.lost = d.lost.map(|t| t - SETTLE);
            rest(d, user);
        };
        for user in [WATCHES, BUSY] {
            let (mut d, seat) = driver();
            // The bare desktop.
            seat.put(0, Some(0));
            act(&mut d, user, click);
            assert_eq!(seat.state(), (1, vec![]));
            // The system may take a while to notice, or the model's window closes.
            for (under, to) in [(0, None), (2, Some(2))] {
                seat.put(under, to);
                act(&mut d, user, click);
                lost(&mut d, &seat, user);
                assert_eq!(seat.state(), (1, vec![]));
            }
        }
        // Unless the user has done that.
        let (mut d, seat) = driver();
        act(&mut d, BUSY, click);
        lost(&mut d, &seat, CLICKS);
        rest(&mut d, BUSY);
        assert_eq!(seat.state(), (0, vec![]));
    }

    #[test]
    fn a_menu_stays_open_until_a_busy_user_types() {
        let (mut d, seat) = driver();
        seat.0.borrow_mut().menu = Some(Instant::now());
        act(&mut d, BUSY, click);
        rest(&mut d, BUSY);
        assert_eq!(seat.state(), (2, vec![2]));
        // The model takes something from it.
        act(&mut d, BUSY, |d| {
            write(d)?;
            seat.0.borrow_mut().menu = None;
            Ok(())
        });
        assert_eq!(seat.state(), (1, vec![]));
        seat.0.borrow_mut().menu = Some(Instant::now());
        act(&mut d, BUSY, click);
        seat.log();
        seat.user_types("a");
        rest(&mut d, BUSY);
        assert_eq!(seat.log(), ["user's a in 1"]);
        assert_eq!(seat.state(), (1, vec![]));
    }

    #[test]
    fn a_menu_may_take_its_time_to_open() {
        let (mut d, seat) = driver();
        let right = |d: &mut Borrow<Fake>| d.click(MouseButton::Right, 1);
        seat.0.borrow_mut().menu = Some(Instant::now() + 2 * MENU);
        act(&mut d, BUSY, right);
        assert_eq!(seat.state(), (2, vec![2]));
        // The cursor did not wait for it, and nor does somebody who types.
        assert_eq!(seat.0.borrow().cursor, (500, 500));
        seat.0.borrow_mut().menu = None;
        let start = Instant::now();
        act(&mut d, BUSY, |d| {
            right(d)?;
            seat.user_types("a");
            Ok(())
        });
        assert!(start.elapsed() < SLOW_MENU);
        assert_eq!(seat.state(), (1, vec![]));
        // Or they click into another window. Then they want to stay there.
        let (start, w) = (Instant::now(), seat.0.clone());
        act(&mut d, BUSY, |d| {
            right(d)?;
            *seat.1.borrow_mut() = Some(Box::new(move || {
                let mut w = w.borrow_mut();
                (w.focus, w.under) = (3, 3);
            }));
            Ok(())
        });
        assert!(start.elapsed() < SLOW_MENU);
        assert_eq!(seat.state(), (3, vec![]));
        assert_eq!(d.theirs, Some(3));
    }

    #[test]
    fn a_keyboard_that_follows_the_mouse_goes_back_with_it() {
        let (mut d, seat) = driver();
        seat.put(2, None);
        act(&mut d, WATCHES, click);
        assert_eq!(seat.state(), (1, vec![]));
        act(&mut d, WATCHES, write);
        assert_eq!(seat.log().last().unwrap(), "x in 2");
        // Or only a little later.
        seat.put(3, Some(3));
        act(&mut d, WATCHES, click);
        seat.0.borrow_mut().focus = 1;
        rest(&mut d, WATCHES);
        assert_eq!(seat.state(), (1, vec![]));
        act(&mut d, WATCHES, write);
        assert_eq!(seat.log().last().unwrap(), "x in 3");
    }

    #[test]
    fn the_user_may_write_in_the_models_window() {
        let (mut d, seat) = driver();
        act(&mut d, WATCHES, click);
        assert_eq!(seat.state(), (2, vec![2]));
        // They click into it. Until we have looked whose it is now, it keeps the keyboard.
        d.looked = Instant::now();
        d.rest(CLICKS);
        assert_eq!(seat.state(), (2, vec![2]));
        rest(&mut d, CLICKS);
        assert_eq!(seat.state(), (2, vec![]));
        act(&mut d, WATCHES, write);
        assert_eq!(seat.state(), (2, vec![]));
    }

    #[test]
    fn a_click_somewhere_else_takes_the_keyboard_there() {
        let (mut d, seat) = driver();
        act(&mut d, WATCHES, click);
        // The system has not got round to it,
        seat.put(3, None);
        rest(&mut d, CLICKS);
        assert_eq!(seat.state(), (2, vec![2]));
        // and now it has.
        seat.0.borrow_mut().focus = 3;
        rest(&mut d, CLICKS);
        assert_eq!(seat.state(), (3, vec![]));
        act(&mut d, BUSY, write);
        assert_eq!(seat.log().last().unwrap(), "x in 2");
        assert_eq!(seat.state(), (3, vec![]));
        // What takes no keyboard changes nothing: their next key goes where they were.
        act(&mut d, WATCHES, write);
        seat.put(0, None);
        rest(&mut d, CLICKS);
        rest(&mut d, BUSY);
        assert_eq!(seat.state(), (2, vec![2]));
        seat.log();
        seat.user_types("a");
        rest(&mut d, BUSY);
        assert_eq!(seat.log(), ["user's a in 3"]);
    }

    #[test]
    fn a_covered_window_comes_back_only_for_somebody_who_was_busy() {
        // The model's window covers the one that the user looked at.
        let (mut d, seat) = driver();
        seat.0.borrow_mut().hidden = vec![1];
        act(&mut d, WATCHES, click);
        seat.log();
        seat.user_types("a");
        rest(&mut d, WATCHES);
        assert_eq!(seat.log(), ["user's a in 2"]);
        // Or the one that they wrote in.
        let (mut d, seat) = driver();
        seat.0.borrow_mut().hidden = vec![1];
        act(&mut d, BUSY, click);
        rest(&mut d, BUSY);
        assert_eq!(seat.state(), (2, vec![2]));
        seat.log();
        seat.user_types("a");
        rest(&mut d, BUSY);
        assert_eq!(seat.log(), ["raise 1", "user's a in 1"]);
    }

    #[test]
    fn where_keys_cannot_be_caught_the_keyboard_goes_back_at_once() {
        let (mut d, seat) = driver();
        seat.0.borrow_mut().cannot_guard = true;
        act(&mut d, WATCHES, click);
        assert_eq!(seat.state(), (1, vec![]));
        act(&mut d, WATCHES, write);
        assert_eq!(seat.log().last().unwrap(), "x in 2");
        assert_eq!(seat.state(), (1, vec![]));
        seat.0.borrow_mut().focus = 4;
        rest(&mut d, WATCHES);
        assert_eq!(seat.state(), (1, vec![]));
        // Then a busy user has a turn now and then, and nobody types into what they hold.
        act(&mut d, BUSY, |d| {
            write(d)?;
            d.struck = TURN;
            assert_eq!(d.text("y")?, 0);
            Ok(())
        });
        act(&mut d, WATCHES, |d| {
            d.face()?;
            seat.0.borrow_mut().holds = true;
            assert_eq!(d.text("y")?, 0);
            seat.0.borrow_mut().holds = false;
            Ok(())
        });
    }

    #[test]
    fn a_poller_stop_between_actions_does_not_replay_or_steal_a_later_escape() {
        let idle = User {
            stops: false,
            ..WATCHES
        };
        let (mut d, seat) = driver();
        act(&mut d, WATCHES, click);
        seat.log();
        seat.user_types("esc");
        // The poller cancelled before the next begin. No turn remains.
        d.end();
        d.discard_stop_key();
        rest(&mut d, idle);
        assert!(seat.log().is_empty());
        assert!(!d.stopped());
        d.discard_stop_key();
        seat.user_types("esc");
        rest(&mut d, idle);
        assert_eq!(seat.log(), ["user's esc in 1"]);
    }

    #[test]
    fn cancelling_input_keeps_other_buffered_keys_and_a_writers_escape() {
        for (user, key) in [(WATCHES, "x"), (BUSY, "esc")] {
            let (mut d, seat) = driver();
            act(&mut d, WATCHES, click);
            seat.log();
            assert!(d.begin(user).unwrap());
            seat.user_types(key);
            d.discard_stop_key();
            d.end();
            assert_eq!(seat.log(), [format!("user's {key} in 1")]);
            assert!(!d.stopped());
        }
    }

    #[test]
    fn an_esc_that_stops_the_model_does_nothing_else() {
        let (mut d, seat) = driver();
        act(&mut d, WATCHES, click);
        seat.log();
        assert!(!d.stopped());
        seat.user_types("esc");
        assert!(!d.begin(WATCHES).unwrap());
        rest(&mut d, WATCHES);
        assert_eq!(seat.log(), [""; 0]);
        // So it has to stop.
        assert!(d.stopped());
        assert!(!d.stopped());
        // There is nothing left to stop.
        seat.user_types("esc");
        let idle = User {
            stops: false,
            ..WATCHES
        };
        rest(&mut d, idle);
        assert_eq!(seat.log(), ["user's esc in 1"]);
        // Somebody who types needs it for that.
        assert!(d.begin(BUSY).unwrap());
        write(&mut d).unwrap();
        seat.user_types("esc");
        d.end();
        assert_eq!(seat.log(), ["x in 2", "user's esc in 1"]);
        assert!(!d.stopped());
    }

    #[test]
    fn does_not_write_into_the_window_of_a_busy_user() {
        let (mut d, seat) = driver();
        assert!(d.begin(BUSY).unwrap());
        assert!(d.face().is_err());
        d.end();
        // Unless that is where the model clicked.
        seat.put(1, None);
        act(&mut d, BUSY, click);
        seat.log();
        act(&mut d, BUSY, write);
        assert_eq!(seat.log(), ["x in 1"]);
    }

    #[test]
    fn writes_where_the_user_is_when_they_come_and_ask_for_it() {
        let (mut d, seat) = driver();
        act(&mut d, WATCHES, click);
        d.acted -= REST;
        rest(&mut d, WATCHES);
        // They click a field elsewhere, and ask for something to be typed there.
        seat.0.borrow_mut().focus = 3;
        seat.log();
        let again = User { bout: 1, ..WATCHES };
        act(&mut d, again, write);
        assert_eq!(seat.log(), ["x in 3"]);
    }

    #[test]
    fn a_quarter_of_a_window_is_enough() {
        let r = |x, y, w, h| Rect { x, y, w, h };
        let window = r(100, 100, 400, 300);
        assert!(shows(window, &[]));
        assert!(shows(window, &[r(0, 0, 390, 1000)]));
        assert!(!shows(window, &[r(0, 0, 420, 1000)]));
        // Two that each leave half of it.
        assert!(shows(window, &[r(0, 0, 300, 1000), r(300, 0, 900, 250)]));
        assert!(!shows(window, &[r(0, 0, 300, 1000), r(300, 0, 900, 340)]));
    }
}
