//! X11: input through XTEST, windows through the window manager.
//!
//! X11 could give the model a second pointer and a second keyboard. But programs are not used to
//! those coming and going: GTK 3 ones die of it now and then, and Chromium does not listen to the
//! user's keyboard as long as there is another. It could also take the user's devices off the
//! shared cursor and keyboard for a moment. But the server has a race there that brings it down
//! once in a while, and with it everything that the user has open.
//!
//! A window is guarded the way programs for hotkeys work. When a key goes down in it, the server
//! stops the keyboard and tells us, and we say how to go on: with that key, for the window that
//! has the keyboard by then, or without it. Whatever else is typed waits in the server. If we die,
//! it goes on by itself. An open menu is out of reach: most take the keyboard for themselves. For
//! those there is a [`shield`].

use std::thread::sleep;
use std::time::{Duration, Instant};

use anyhow::{bail, ensure, Context, Result};
use kotodama_proto::MouseButton;
use x11rb::connection::{Connection, RequestConnection as _, SequenceNumber};
use x11rb::cookie::{Cookie, VoidCookie};
use x11rb::protocol::xinput::{
    ChangeReason, ConnectionExt as _, DeviceClassData, DeviceId, DeviceType,
    EventMask as DeviceEvents, EventMode, GrabMode22, GrabOwner, GrabType, KeyEventFlags,
    ModifierMask, ValuatorMode, XIDeviceInfo, XIEventMask, XIPassiveGrabDeviceReply,
    X11_EXTENSION_NAME,
};
use x11rb::protocol::xkb::{ConnectionExt as _, DeviceSpec, Group};
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ChangeWindowAttributesAux, ClientMessageEvent, ConnectionExt as _,
    CreateWindowAux, EventMask, GetGeometryReply, GetWindowAttributesReply, GrabMode, GrabStatus,
    InputFocus, KeyButMask, Keycode, Keysym, MapState, Mapping, ModMask, Property, Window,
    WindowClass, BUTTON_PRESS_EVENT, BUTTON_RELEASE_EVENT, KEY_PRESS_EVENT, KEY_RELEASE_EVENT,
    MOTION_NOTIFY_EVENT,
};
use x11rb::protocol::xtest::ConnectionExt as _;
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;
use x11rb::{CURRENT_TIME, NONE};

use super::set::Set;
use super::{
    minus, off, plus, shows, Act, Caught, Rect, Seat, Strokes, Way, BUSY, MENU, SLOW_MENU,
};
use crate::keep_off::KeepOff;
use keys::{keysym, named, Keys};
use shield::{Did, Shield};
use stray::{Away, Stray};

mod ime;
mod keys;
mod probe;
mod shield;
mod stray;
mod windows;

pub(crate) use windows::System;

pub use probe::Probe;

const AGREE: Duration = Duration::from_millis(30);
/// Programs need this long to see that a key means something new.
const LEARN: Duration = Duration::from_millis(30);
/// Within this time, and some for each key, a program that cannot tell us should have gone
/// through what we typed.
const FORGET: Duration = Duration::from_millis(150);
const EACH: Duration = Duration::from_millis(8);
/// One that can may take this long, or it hangs. The user does not wait that long for it.
const HANGS: Duration = Duration::from_secs(1);
const SLOW: Duration = Duration::from_millis(150);
/// So often a movement is tried.
const TRIES: usize = 5;
/// So far the user's mouse moves within the moment that ours take. A way that is not longer is not
/// worth a second try.
const HAIR: i32 = 12;
/// A window manager stops the cursor at a click, to have a look. If it is busy, the user's mouse
/// stands still for as long.
const LOOKS: Duration = Duration::from_secs(2);
const STEP: Duration = Duration::from_millis(20);
/// What it has told an input method is there then.
const ARRIVES: Duration = Duration::from_millis(10);
/// If the input method has heard nothing more for so long, that was all. Where a program takes its
/// time to answer us, everything does.
const CALM: Duration = Duration::from_millis(20);
const SLOWER: u32 = 4;
/// IBus writes some characters itself and hands the keys of others back to the program, which
/// takes longer. In between, those of one kind could overtake the others.
const SORT: Duration = Duration::from_millis(20);
/// Some programs talk to it by way of the server, through Xlib. That loses what IBus has written if
/// the answer to another key is there as well, be it only that this one goes up. So those come one
/// by one there, and an answer gets at least this long.
const WRITES: Duration = Duration::from_millis(12);

pub struct Desk {
    keep_off: KeepOff,
    conn: RustConnection,
    root: Window,
    /// The property that names the active window, if there is a window manager to set it.
    active: Atom,
    managed: bool,
    /// The one that lists all windows from the back to the front, the one that marks a window
    /// that is managed, and the one that tells what kind it is.
    stack: Atom,
    state: Atom,
    kind: Atom,
    /// Panels and the like.
    furniture: [Atom; 2],
    /// Menus and lists to choose from.
    offers: [Atom; 4],
    /// What a program answers to, and the question whether it is still there.
    protocols: Atom,
    ping: Atom,
    asked: u32,
    answered: u32,
    /// The keys that we sent since it was asked last.
    typed: u32,
    /// The one that names the input method that runs.
    servers: Atom,
    methods: ime::Methods,
    /// See [`SORT`]: whether that is the one, and whether the last key was a lent one.
    sorts: bool,
    lent: bool,
    /// See [`WRITES`]: if we write into such a program, this is where it gets the answers.
    letterbox: Option<Letterbox>,
    keys: Option<Keys>,
    /// The window that had the keyboard when we last looked, and the one before we gave it to
    /// another.
    front: Option<Place>,
    from: Option<Place>,
    /// The shared cursor and keyboard, and what programs inject into them. None if the server
    /// does not tell devices apart.
    mouse: Option<DeviceId>,
    keyboard: Option<DeviceId>,
    injected: Vec<DeviceId>,
    /// The keyboard that we type on. It is the shared one if there is none for that.
    types: DeviceSpec,
    /// The windows whose keys are caught.
    guarded: Vec<Window>,
    /// The key that the guard went off with. Until it is let go or passed on, the keyboard
    /// stands still at every one.
    trigger: Option<Keycode>,
    /// The user's key that it stands still at.
    stop: Option<Keycode>,
    /// Keys of ours that the server has yet to come to. The `late` ones come after a key of the
    /// user's, and are for nobody any more.
    sent: Vec<(Keycode, bool)>,
    late: Vec<(Keycode, bool)>,
    /// There was one that writes something among those.
    missed: bool,
    /// Those that we hold.
    held: Vec<Keycode>,
    /// What is typed is in upper case for now.
    upper: bool,
    /// See [`Keys::mark`].
    mark: Option<Keycode>,
    /// A key of the user's that we press for them once more.
    again: Option<Keycode>,
    /// The user may still hold one that went nowhere.
    dropped: Option<Keycode>,
    /// See [`Seat::placed`].
    placed: bool,
    /// Where we have put the cursor, the time for which it is with us, and what the user presses by
    /// then. We hear of that only while we watch.
    put: Way,
    away: Option<Away>,
    stray: Option<Stray>,
    sees: bool,
    /// Whether our button has gone up when we let go of it. None until the server has come to it.
    up: Option<bool>,
    /// The window that was last looked for, the one that the model clicks into, and whether it has.
    found: Option<Place>,
    hit: Option<Place>,
    clicked: bool,
    /// A window that is never on the screen.
    unseen: Window,
    /// The number of the first event that is about a single device.
    xinput: u8,
    /// We want to know when a menu comes up, and these have.
    listens: bool,
    menus: Vec<Window>,
    /// What the model last did that may open one, and when the user last pressed anything, as far
    /// as we have heard.
    did: Option<Did>,
    stirs: Option<Instant>,
    shield: Shield,
    /// See [`Desk::buttons`]. Empty if it has changed.
    buttons: Vec<u8>,
    /// The keys that the model holds.
    holds: Vec<Keycode>,
    /// The user has their keyboard back.
    loose: bool,
}

/// A window that nobody sees. An input method leaves its answers there, one for each key that goes
/// down or up, and the program takes them out.
struct Letterbox {
    window: Window,
    /// So many have yet to come.
    owed: u32,
    /// Those that we stopped waiting for: Xlib now and then does not ask about a key. Or they are
    /// only late.
    lost: u32,
    /// Where those are that have come.
    full: Vec<Atom>,
    /// When something last happened there, since we wait.
    last: Option<Instant>,
    /// So long it took at most until all had come.
    takes: Duration,
}

impl Letterbox {
    fn changes(&mut self, what: Atom, there: bool) {
        self.full.retain(|a| *a != what);
        if there {
            self.full.push(what);
            let from = match self.owed {
                0 => &mut self.lost,
                _ => &mut self.owed,
            };
            *from = from.saturating_sub(1);
        }
        self.last = Some(Instant::now());
    }
}

/// A window and what in it has the keyboard.
#[derive(Clone, Copy, Debug)]
pub struct Place {
    /// As the window manager sees it; none without one.
    window: Window,
    focus: Window,
}

impl PartialEq for Place {
    fn eq(&self, o: &Self) -> bool {
        self.window == o.window && (self.window != NONE || self.focus == o.focus)
    }
}

impl Desk {
    pub fn open() -> Result<Self> {
        ensure!(
            std::env::var("XDG_SESSION_TYPE").as_deref() != Ok("wayland"),
            "this is a Wayland session"
        );
        let (conn, screen) = x11rb::connect(None).context("connecting to the X server")?;
        conn.xtest_get_version(2, 2)?
            .reply()
            .context("the X server has no XTEST")?;
        let root = conn.setup().roots[screen].root;
        let atom = |name: &[u8]| anyhow::Ok(conn.intern_atom(false, name)?.reply()?.atom);
        let (active, supported) = (atom(b"_NET_ACTIVE_WINDOW")?, atom(b"_NET_SUPPORTED")?);
        let (stack, state) = (atom(b"_NET_CLIENT_LIST_STACKING")?, atom(b"WM_STATE")?);
        let kind = atom(b"_NET_WM_WINDOW_TYPE")?;
        let furniture = [
            atom(b"_NET_WM_WINDOW_TYPE_DOCK")?,
            atom(b"_NET_WM_WINDOW_TYPE_DESKTOP")?,
        ];
        let offers = [
            atom(b"_NET_WM_WINDOW_TYPE_MENU")?,
            atom(b"_NET_WM_WINDOW_TYPE_POPUP_MENU")?,
            atom(b"_NET_WM_WINDOW_TYPE_DROPDOWN_MENU")?,
            atom(b"_NET_WM_WINDOW_TYPE_COMBO")?,
        ];
        let servers = atom(b"XIM_SERVERS")?;
        let (protocols, ping) = (atom(b"WM_PROTOCOLS")?, atom(b"_NET_WM_PING")?);
        let can = conn
            .get_property(false, root, supported, AtomEnum::ATOM, 0, 1024)?
            .reply()?;
        let managed = can.value32().is_some_and(|mut v| v.any(|a| a == active));
        let (unseen, kind_of, aux) = (
            conn.generate_id()?,
            WindowClass::INPUT_ONLY,
            CreateWindowAux::new().override_redirect(1),
        );
        conn.create_window(0, unseen, root, 0, 0, 1, 1, 0, kind_of, 0, &aux)?;
        let mut desk = Self {
            keep_off: KeepOff::default(),
            root,
            conn,
            active,
            managed,
            stack,
            state,
            kind,
            furniture,
            offers,
            protocols,
            ping,
            // Window managers ask as well, with the time.
            asked: 0x6b74_0000,
            answered: 0,
            typed: 0,
            servers,
            methods: ime::Methods::default(),
            sorts: false,
            lent: false,
            letterbox: None,
            keys: None,
            front: None,
            from: None,
            mouse: None,
            keyboard: None,
            injected: Vec::new(),
            types: SHARED_KEYBOARD,
            guarded: Vec::new(),
            trigger: None,
            stop: None,
            sent: Vec::new(),
            late: Vec::new(),
            missed: false,
            held: Vec::new(),
            upper: false,
            mark: None,
            again: None,
            dropped: None,
            placed: false,
            put: (0, 0),
            away: None,
            stray: None,
            sees: false,
            up: None,
            found: None,
            hit: None,
            clicked: false,
            unseen,
            xinput: 0,
            listens: false,
            menus: Vec::new(),
            did: None,
            stirs: None,
            shield: Shield::default(),
            buttons: Vec::new(),
            holds: Vec::new(),
            loose: true,
        };
        let xkb = desk.conn.xkb_use_extension(1, 0)?.reply();
        ensure!(xkb.is_ok_and(|x| x.supported), "the X server is too old");
        if let Err(e) = desk.meet_devices() {
            tracing::debug!("the X server does not tell devices apart: {e:#}");
        }
        Ok(desk)
    }

    fn meet_devices(&mut self) -> Result<()> {
        let v = self.conn.xinput_xi_query_version(2, 2)?.reply()?;
        ensure!(v.major_version >= 2, "it is too old");
        let all = self.conn.xinput_xi_query_device(ALL)?.reply()?.infos;
        let mask = vec![XIEventMask::DEVICE_CHANGED];
        let changes = DeviceEvents {
            deviceid: ALL_SHARED,
            mask,
        };
        self.conn.xinput_xi_select_events(self.root, &[changes])?;
        let ours = all.iter().filter(|d| is_xtest(d)).map(|d| d.deviceid);
        self.injected = ours.collect();
        let shared = |t| all.iter().find(|d| d.type_ == t).map(|d| d.deviceid);
        self.mouse = shared(DeviceType::MASTER_POINTER);
        self.keyboard = shared(DeviceType::MASTER_KEYBOARD);
        let of = |d: &&XIDeviceInfo| Some(d.attachment) == self.keyboard && is_xtest(d);
        if let Some(d) = all.iter().find(of) {
            self.types = d.deviceid;
        }
        let xinput = self.conn.extension_information(X11_EXTENSION_NAME)?;
        self.xinput = xinput.map_or(0, |x| x.first_event);
        Ok(())
    }

    /// Injects something, when it is sent. That is the number of it.
    fn fake(&self, kind: u8, detail: u8, (x, y): Way) -> Result<SequenceNumber> {
        let (x, y) = (x as i16, y as i16);
        let sent = self
            .conn
            .xtest_fake_input(kind, detail, CURRENT_TIME, self.root, x, y, 0)?;
        Ok(sent.sequence_number())
    }

    /// Takes the cursor there from wherever it is, and tells how far that is.
    fn go(&mut self, to: Way) -> Result<Way> {
        let from = self.settled()?;
        self.put = to;
        self.leave()?;
        let (now, way) = self.push(from, minus(to, from))?;
        // The mouse moves on all the time. The rest goes along with what comes next.
        let rest = minus(to, now);
        self.fake(MOTION_NOTIFY_EVENT, RELATIVE, rest)?;
        Ok(plus(way, rest))
    }

    /// It has gone so far.
    fn bring_back(&mut self, from: Way, way: Way) -> Result<()> {
        let (_, went) = self.push(from, minus((0, 0), way))?;
        let rest = minus((0, 0), plus(way, went));
        self.fake(MOTION_NOTIFY_EVENT, RELATIVE, rest)?;
        Ok(())
    }

    /// Moves the cursor by so much. Tells where it is then, and how far we have moved it.
    ///
    /// The server does not guard our movements against those of the user's mouse. If both come at
    /// the same moment, it may forget one of them. A click would end up in the user's window then,
    /// or their cursor would stay in ours. So have a look, and try again.
    fn push(&mut self, mut from: Way, mut by: Way) -> Result<(Way, Way)> {
        let far = |way: Way| way.0.abs() + way.1.abs();
        let mut way = (0, 0);
        for n in 0..TRIES {
            let mut left = minus(by, way);
            match n {
                0 | 1 => self.fake(MOTION_NOTIFY_EVENT, RELATIVE, left)?,
                // Desktops may have barriers. This jumps over them.
                _ => self.fake(MOTION_NOTIFY_EVENT, ABSOLUTE, plus(from, left))?,
            };
            let mut now = self.settled()?;
            if now == from && left != (0, 0) {
                // It may only have to wait. If it has not by now, it is lost.
                if self.is_taken()?.0 {
                    let steps = self.feel(from, (left.0.signum(), left.1.signum()))?;
                    (by, left) = (plus(by, steps), plus(left, steps));
                }
                now = self.settled()?;
            }
            let went = minus(now, from);
            // The user has moved it a little further, or back.
            if far(minus(left, went)) <= far(went) || far(left) <= HAIR {
                return Ok((now, by));
            }
            tracing::trace!("the cursor went {went:?} instead of {left:?}");
            if far(went) > HAIR {
                way = plus(way, went);
            }
            from = now;
        }
        Ok((from, way))
    }

    /// If a window manager has stopped the cursor (see [`LOOKS`]), whatever we send in the
    /// meantime waits and adds up. So this takes small steps until one shows. Tells how far they
    /// went.
    fn feel(&self, from: Way, step: Way) -> Result<Way> {
        let (start, mut way) = (Instant::now(), (0, 0));
        loop {
            self.fake(MOTION_NOTIFY_EVENT, RELATIVE, step)?;
            way = plus(way, step);
            let sent = Instant::now();
            while sent.elapsed() < STEP {
                if self.at()? != from {
                    tracing::trace!("the cursor stood still for {:?}", start.elapsed());
                    return Ok(way);
                }
                sleep(Duration::from_micros(500));
            }
            if start.elapsed() > LOOKS {
                return Ok(way);
            }
        }
    }

    /// Where the cursor is.
    fn at(&self) -> Result<Way> {
        let p = self.conn.query_pointer(self.root)?.reply()?;
        Ok((p.root_x.into(), p.root_y.into()))
    }

    /// Where the cursor really is. What the mouse has sent before our last movement may be seen
    /// to only after it, and the mouse goes on from there. Another one that leads nowhere puts
    /// that right.
    fn settled(&self) -> Result<Way> {
        self.fake(MOTION_NOTIFY_EVENT, RELATIVE, (0, 0))?;
        self.at()
    }

    /// Everything is as if these modifiers were held. Their keys would do, but each can be down
    /// only once: we would let go of the user's as well.
    fn lock(&self, mods: ModMask, on: bool) -> Result<()> {
        let none = ModMask::from(0u16);
        let now = if on { mods } else { none };
        self.conn.xkb_latch_lock_state(
            SHARED_KEYBOARD,
            mods,
            now,
            false,
            Group::M1,
            none,
            false,
            0,
        )?;
        Ok(())
    }

    /// Which modifiers these keys are.
    fn modifiers(&self, keys: &[Keycode]) -> Result<ModMask> {
        let map = self.conn.get_modifier_mapping()?.reply()?;
        let per = map.keycodes.len() / 8;
        let bits = map.keycodes.chunks(per.max(1)).enumerate();
        let ours = bits.filter(|(_, codes)| codes.iter().any(|c| keys.contains(c)));
        Ok(ours.fold(0u16, |all, (i, _)| all | 1 << i).into())
    }

    /// The user's keys wait from now on. Not if a menu listens to them.
    fn hush(&self) -> Result<bool> {
        let (Some(keyboard), None) = (self.keyboard, self.trigger) else {
            return Ok(false);
        };
        let r = self.conn.xinput_xi_grab_device(
            self.root,
            CURRENT_TIME,
            NONE,
            keyboard,
            GrabMode::SYNC,
            GrabMode::ASYNC,
            GrabOwner::NO_OWNER,
            &[u32::from(XIEventMask::KEY_PRESS)],
        )?;
        Ok(r.reply()?.status == GrabStatus::SUCCESS)
    }

    fn upper(&mut self, on: bool) -> Result<()> {
        self.upper = on;
        self.lock(ModMask::SHIFT, on)
    }

    fn send(&mut self, key: (Keycode, bool)) -> Result<()> {
        self.sent.push(key);
        self.fake_key(key)
    }

    fn fake_key(&self, (code, down): (Keycode, bool)) -> Result<()> {
        let kind = if down {
            KEY_PRESS_EVENT
        } else {
            KEY_RELEASE_EVENT
        };
        self.fake(kind, code, (0, 0)).map(|_| ())
    }

    fn fake_button(&self, button: u8, down: bool) -> Result<()> {
        let kind = if down {
            BUTTON_PRESS_EVENT
        } else {
            BUTTON_RELEASE_EVENT
        };
        self.fake(kind, button, (0, 0)).map(|_| ())
    }

    /// What programs take the buttons for, from the first one on.
    fn buttons(&mut self) -> Result<Vec<u8>> {
        if self.buttons.is_empty() {
            self.buttons = self.conn.get_pointer_mapping()?.reply()?.map;
        }
        Ok(self.buttons.clone())
    }

    fn state(&self) -> Result<u16> {
        Ok(self.conn.query_pointer(self.root)?.reply()?.mask.into())
    }

    /// Which of the first two layouts is on, and whether Caps Lock is.
    fn layout(&self) -> Result<(usize, bool)> {
        let s = self.state()?;
        let lock = s & u16::from(KeyButMask::LOCK) != 0;
        Ok(((s >> 13 & 3) as usize, lock))
    }

    fn keys(&mut self) -> Result<&mut Keys> {
        if self.keys.is_none() {
            // The user's keyboard may have another layout.
            let keys = Keys::read(&self.conn, self.types)?;
            self.mark = keys.mark;
            self.keys = Some(keys);
        }
        Ok(self.keys.as_mut().expect("just loaded"))
    }

    /// Lends spare keys to the characters that are on none, as far as they go round. For a
    /// shortcut they do without Shift.
    fn lend(
        &mut self,
        wanted: &[Keysym],
        shortcut: bool,
        there: impl Fn(&Keys, Keysym) -> bool,
    ) -> Result<()> {
        let (keys, mut fresh) = (self.keys()?, Vec::new());
        for &sym in wanted {
            if !there(keys, sym) {
                let Some(code) = keys.lend(sym, shortcut) else {
                    break;
                };
                fresh.push(code);
            }
        }
        if let Some(code) = fresh.first() {
            self.tell(&fresh)?;
            // Programs get to know when it is this keyboard's turn. One of its keys that goes up
            // without having been down is enough for that, and nobody hears of it.
            self.fake_key((*code, false))?;
            self.conn.flush()?;
            sleep(LEARN);
        }
        Ok(())
    }

    fn give_back_keys(&mut self) -> Result<()> {
        if self.keys.as_ref().is_some_and(Keys::lends) {
            // Before a key changes its meaning, the program should have looked up the old one.
            self.catch_up(FORGET)?;
        }
        let all = self.keys.as_mut().map(Keys::take_back);
        self.tell(&all.unwrap_or_default())
    }

    /// See [`Keys::write`].
    fn tell(&self, keys: &[Keycode]) -> Result<()> {
        let Some(all) = self.keys.as_ref().filter(|_| !keys.is_empty()) else {
            return Ok(());
        };
        // Nobody else changes any in the meantime.
        self.conn.grab_server()?;
        let r = all.write(&self.conn, self.types, keys);
        self.conn.ungrab_server()?;
        self.conn.flush()?;
        r
    }

    /// We want to hear of the user's buttons and keys, or not.
    fn listen_to_devices(&self) -> Result<()> {
        let of = |on: bool, what: [XIEventMask; 2]| match on {
            true => u32::from(what[0]) | u32::from(what[1]),
            false => 0,
        };
        let buttons = [
            XIEventMask::RAW_BUTTON_PRESS,
            XIEventMask::RAW_BUTTON_RELEASE,
        ];
        let keys = [XIEventMask::RAW_KEY_PRESS, XIEventMask::RAW_KEY_RELEASE];
        let what = of(self.sees, buttons) | of(self.sees || self.shield.is_up(), keys);
        let events = DeviceEvents {
            deviceid: ALL,
            mask: vec![what.into()],
        };
        self.conn.xinput_xi_select_events(self.root, &[events])?;
        Ok(())
    }

    /// Leaves out the menus that have gone.
    fn count_menus(&mut self) {
        let c = &self.conn;
        let there = |w: &Window| {
            let a = c.get_window_attributes(*w).ok();
            let a = a.and_then(|a| a.reply().ok());
            a.is_some_and(|a| a.map_state == MapState::VIEWABLE)
        };
        self.menus.retain(there);
    }

    /// The model does something that may open a menu within this time.
    fn may_come(&mut self, most: Duration) {
        let at = Instant::now();
        self.did = Some(Did { at, most });
    }

    /// Whether a window is another one or in it.
    fn inside(&self, mut w: Window, outer: Window) -> Result<bool> {
        while w > 1 && w != self.root {
            if w == outer {
                return Ok(true);
            }
            w = self.conn.query_tree(w)?.reply()?.parent;
        }
        Ok(false)
    }

    fn place(&self) -> Result<Place> {
        let focus = self.conn.get_input_focus()?.reply()?.focus;
        let window = match self.managed {
            true => self.active_window()?,
            false => NONE,
        };
        Ok(Place { window, focus })
    }

    fn active_window(&self) -> Result<Window> {
        let first = self.list(self.root, self.active, AtomEnum::WINDOW)?;
        Ok(first.first().copied().unwrap_or(NONE))
    }

    /// The numbers in a property.
    fn list(&self, w: Window, name: Atom, kind: impl Into<Atom>) -> Result<Vec<u32>> {
        let p = self.conn.get_property(false, w, name, kind, 0, 4096)?;
        let p = p.reply()?;
        Ok(p.value32().map(Iterator::collect).unwrap_or_default())
    }

    /// Where a window is on the desktop, if it is there at all.
    fn rect(&self, w: Window) -> Result<Rect> {
        let (seen, size, at) = (
            self.conn.get_window_attributes(w)?,
            self.conn.get_geometry(w)?,
            self.conn.translate_coordinates(w, self.root, 0, 0)?,
        );
        let (seen, size, at) = (seen.reply(), size.reply()?, at.reply()?);
        ensure!(seen?.map_state == MapState::VIEWABLE, "it is not shown");
        Ok(Rect {
            x: at.dst_x.into(),
            y: at.dst_y.into(),
            w: size.width.into(),
            h: size.height.into(),
        })
    }

    /// The window that gets the keys of a place. Many a program has a small one for that.
    fn ear(&self, p: Place) -> Result<Window> {
        let now = self.conn.get_input_focus()?.reply()?.focus;
        let there = p.window != NONE && now > 1 && self.inside(now, p.window)?;
        Ok(if there { now } else { p.focus })
    }

    /// The keyboard goes on from where it stands still.
    fn go_on(&mut self, how: EventMode) -> Result<()> {
        if how == EventMode::REPLAY_DEVICE {
            self.trigger = None;
        }
        if let Some(k) = self.keyboard {
            let c = &self.conn;
            c.xinput_xi_allow_events(CURRENT_TIME, k, how, 0, NONE)?;
        }
        Ok(())
    }

    fn is_modifier(&self, code: Keycode) -> Result<bool> {
        Ok(self.modifiers(&[code])? != ModMask::from(0u16))
    }

    /// The user was quicker.
    fn give_way(&mut self) {
        let writes = |k: &(Keycode, bool)| k.1 && Some(k.0) != self.mark;
        self.missed |= self.sent.iter().any(writes);
        self.late.append(&mut self.sent);
    }

    /// Whether any key of ours is down for now.
    fn holds(&self) -> bool {
        let passed = |k: &&(Keycode, bool)| !k.1 && !self.sent.contains(&(k.0, true));
        !self.held.is_empty() || self.sent.iter().any(|k| passed(&k))
    }

    /// Takes in what the server has to say. Returns whether it was anything about keys.
    fn hear(&mut self) -> Result<bool> {
        let mut any = false;
        while let Some((event, number)) = self.conn.poll_for_event_with_sequence()? {
            let (e, down) = match event {
                Event::XinputKeyPress(e) => (e, true),
                Event::XinputKeyRelease(e) => (e, false),
                Event::XinputRawButtonPress(e) => {
                    self.hear_button(&e, true, number);
                    continue;
                }
                Event::XinputRawButtonRelease(e) => {
                    self.hear_button(&e, false, number);
                    continue;
                }
                Event::XinputRawKeyPress(e) => {
                    self.hear_stroke(&e, true, number);
                    continue;
                }
                Event::XinputRawKeyRelease(e) => {
                    self.hear_stroke(&e, false, number);
                    continue;
                }
                Event::XinputDeviceChanged(e) => {
                    if e.reason == ChangeReason::SLAVE_SWITCH {
                        self.placed = e.classes.iter().any(|c| match &c.data {
                            DeviceClassData::Valuator(v) => v.mode == ValuatorMode::ABSOLUTE,
                            _ => false,
                        });
                    }
                    continue;
                }
                Event::MappingNotify(e) => {
                    if e.request == Mapping::POINTER {
                        self.buttons.clear();
                    }
                    continue;
                }
                Event::MapNotify(e) => {
                    if e.override_redirect && self.listens {
                        self.menus.push(e.window);
                    }
                    continue;
                }
                Event::ClientMessage(e) => {
                    if e.type_ == self.protocols && e.format == 32 {
                        let [what, which, ..] = e.data.as_data32();
                        if what == self.ping {
                            self.answered = which;
                        }
                    }
                    continue;
                }
                Event::PropertyNotify(e) => {
                    if let Some(l) = self.letterbox.as_mut().filter(|l| l.window == e.window) {
                        l.changes(e.atom, e.state == Property::NEW_VALUE);
                    }
                    continue;
                }
                _ => continue,
            };
            any = true;
            let (code, ours) = (e.detail as u8, self.injected.contains(&e.sourceid));
            if down {
                self.trigger.get_or_insert(code);
            }
            let is = |k: &(Keycode, bool)| ours && *k == (code, down);
            // One that we hold repeats itself. Then it comes from no device.
            let again = e.flags.contains(KeyEventFlags::KEY_REPEAT);
            let passes = again && self.held.contains(&code);
            if let Some(i) = self.late.iter().position(is) {
                self.late.drain(..=i);
            } else if let Some(i) = self.sent.iter().position(is) {
                self.sent.drain(..=i);
                if Some(code) != self.mark {
                    self.go_on(EventMode::REPLAY_DEVICE)?;
                    continue;
                }
                // Before the user's keys, which wait behind this one.
                self.upper(false)?;
            } else if passes {
                self.go_on(EventMode::REPLAY_DEVICE)?;
                continue;
            } else if down {
                let mods = e.mods.base | if self.upper { e.mods.locked } else { 0 };
                let bent = (self.holds() || self.upper) && mods != 0;
                self.again = self.again.filter(|k| !ours || *k != code);
                if bent && self.held.is_empty() && !self.is_modifier(code)? {
                    // The server was slow, and it got into the middle of ours. There it means
                    // something else, so it has to come once more behind them.
                    self.upper(false)?;
                    self.give_way();
                    self.late.push((code, false));
                    for down in [false, true, false] {
                        self.fake_key((code, down))?;
                    }
                    self.again = Some(code);
                } else if bent && !self.held.is_empty() {
                    // Nobody wants what it would do, and we hold on.
                    self.dropped = Some(code);
                } else if !again || self.dropped != Some(code) {
                    self.stop = Some(code);
                    self.give_way();
                    continue;
                }
            }
            if down || self.trigger != Some(code) {
                self.go_on(EventMode::SYNC_DEVICE)?;
            } else {
                // The server has gone on by itself, and may stand still at the next one already.
                self.trigger = None;
            }
        }
        Ok(any)
    }

    /// Whether the window that we write into still has the keyboard.
    fn stays(&self) -> Result<bool> {
        let Some(front) = self.front else {
            return Ok(false);
        };
        let now = self.conn.get_input_focus()?.reply()?.focus;
        Ok(now == front.focus || front.window != NONE && self.inside(now, front.window)?)
    }

    /// The letterbox of the program that we write into, if it has one. From now on we hear of it.
    fn open_letterbox(&mut self) -> Result<()> {
        self.close_letterbox()?;
        let Some(p) = self.front else {
            return Ok(());
        };
        let whose = self.program(if p.window == NONE { p.focus } else { p.window });
        let mut all = self.conn.query_tree(self.root)?.reply()?.children;
        all.retain(|w| self.program(*w) == whose);
        let asked: Result<Vec<_>, _> = all.iter().map(|w| self.conn.get_geometry(*w)).collect();
        for (window, asked) in all.into_iter().zip(asked?) {
            // Xlib makes them all the same.
            let is = |g: GetGeometryReply| (g.width, g.height, g.border_width) == (1, 1, 1);
            if asked.reply().is_ok_and(is) {
                let aux = ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE);
                self.conn.change_window_attributes(window, &aux)?;
                self.letterbox = Some(Letterbox {
                    window,
                    owed: 0,
                    lost: 0,
                    full: Vec::new(),
                    last: None,
                    takes: Duration::ZERO,
                });
            }
        }
        Ok(())
    }

    fn close_letterbox(&mut self) -> Result<()> {
        if let Some(l) = self.letterbox.take() {
            let aux = ChangeWindowAttributesAux::new().event_mask(EventMask::NO_EVENT);
            self.conn.change_window_attributes(l.window, &aux)?;
        }
        Ok(())
    }

    /// Waits until the program has taken out all the answers. The first one has to come within
    /// `else_`.
    fn emptied(&mut self, else_: Duration, most: Duration) -> Result<()> {
        let start = Instant::now();
        loop {
            self.hear()?;
            let Some(l) = &mut self.letterbox else {
                return Ok(());
            };
            let (all, took) = (l.owed == 0 && l.full.is_empty(), start.elapsed());
            let quiet = match l.last {
                Some(t) => t.elapsed() >= CALM.max(l.takes * 2),
                None => took >= else_.max(l.takes * SLOWER),
            };
            if all || quiet || took >= most {
                tracing::trace!("{} answers less after {took:?}", l.owed);
                if all && l.last.is_some() {
                    l.takes = l.takes.max(took);
                }
                l.lost += std::mem::take(&mut l.owed);
                l.last = None;
                return Ok(());
            }
            sleep(Duration::from_millis(1));
        }
    }

    /// Writes for the letterbox, see [`WRITES`].
    fn post(&mut self, keys: &[(Keycode, bool)], lent: bool) -> Result<bool> {
        if !lent {
            let done = self.write(keys)?;
            self.emptied(WRITES, HANGS)?;
            return Ok(done);
        }
        for key in keys {
            if !self.write(std::slice::from_ref(key))? {
                return Ok(false);
            }
            if !key.1 {
                self.emptied(WRITES, HANGS)?;
                continue;
            }
            // Most characters come in a way of their own, and there is no other answer.
            let takes = self.letterbox.as_ref().map_or(Duration::ZERO, |l| l.takes);
            sleep(WRITES.max(takes));
            self.hear()?;
            if let Some(l) = &mut self.letterbox {
                (l.owed, l.last) = (0, None);
            }
        }
        Ok(true)
    }

    /// Everything that a program has on the server gets a number out of the same range.
    fn program(&self, w: Window) -> u32 {
        w & !self.conn.setup().resource_id_mask
    }

    fn write(&mut self, keys: &[(Keycode, bool)]) -> Result<bool> {
        // For so long the server listens to nobody else. A click of the user's may be about to
        // take the keyboard to another window, and ours would go there as well.
        self.conn.grab_server()?;
        let r = self.write_now(keys);
        self.conn.ungrab_server()?;
        self.conn.flush()?;
        r
    }

    fn write_now(&mut self, keys: &[(Keycode, bool)]) -> Result<bool> {
        self.hear()?;
        let taps = keys.iter().any(|k| k.1);
        if taps && self.keep_off.enabled() {
            // We have grabbed the server. Its other connections cannot answer.
            self.keep_off.owner(windows::focused(&self.conn)?)?;
        }
        if taps && (self.stop.is_some() || !self.stays()?) {
            return Ok(false);
        }
        self.missed = false;
        let guarded = !self.guarded.is_empty();
        let mark = self.mark.filter(|_| guarded);
        for &(code, down) in keys {
            match (code, down) {
                (UPPER, true) => self.upper(true)?,
                (UPPER, false) => {
                    if let Some(mark) = mark {
                        self.send((mark, true))?;
                        self.send((mark, false))?;
                    }
                }
                // None of ours is down that did not get through.
                (_, false) if !taps && !self.held.contains(&code) => {}
                key => self.send(key)?,
            }
        }
        if let Some(l) = &mut self.letterbox {
            l.owed += self.sent.iter().filter(|k| Some(k.0) != mark).count() as u32;
        }
        // The guard stops at ours as well, and lets each of them pass. What the user types in
        // the meantime waits behind them all.
        let comes = |k: &(Keycode, bool)| k.1 || Some(k.0) == mark;
        while guarded && (self.sent.iter().any(comes) || self.again.is_some()) {
            self.conn.sync()?;
            // Nothing is heard of them if a menu has the keyboard.
            if !self.hear()? {
                break;
            }
        }
        self.again = None;
        if self.upper {
            self.upper(false)?;
        }
        if guarded && keys.iter().any(|k| !k.1 && self.held.contains(&k.0)) {
            // One that we have held may have repeated itself at the last moment, and stopped at
            // the guard. It must not go on to where the keyboard goes next.
            self.conn.sync()?;
            while self.hear()? {
                self.conn.sync()?;
            }
        }
        for &(code, down) in keys {
            self.held.retain(|k| *k != code);
            if down && !self.missed {
                self.held.push(code);
                self.typed += 1;
            } else if down && !keys.contains(&(code, false)) {
                self.fake_key((code, false))?;
                self.late.push((code, false));
            }
        }
        // Nothing is heard of keys that go up again.
        self.sent.clear();
        self.conn.flush()?;
        Ok(!self.missed)
    }

    /// Lets the server go through everything that waits. What the user typed is for the window
    /// that has the keyboard, ours is for none.
    fn play(&mut self) -> Result<()> {
        loop {
            if self.stop.take().is_some() {
                self.go_on(EventMode::REPLAY_DEVICE)?;
            }
            self.conn.sync()?;
            if !self.hear()? {
                return Ok(());
            }
        }
    }

    /// Guards these windows, too.
    fn watch(&mut self, all: &[Window]) -> Result<()> {
        let mut asked = Vec::new();
        for w in all.iter().filter(|w| !self.guarded.contains(w)) {
            if let Some(keyboard) = self.keyboard {
                asked.push((*w, grab(&self.conn, keyboard, *w)?));
            }
        }
        for (w, on) in asked {
            if on.reply().is_ok_and(|r| r.modifiers.is_empty()) {
                self.guarded.push(w);
            }
        }
        self.conn.flush()?;
        Ok(())
    }

    /// The input methods that run. Those that are gone may still be on the list.
    fn methods(&self) -> Result<Vec<ime::Kind>> {
        let mut all = Vec::new();
        for name in self.list(self.root, self.servers, AtomEnum::ATOM)? {
            let kind = ime::Kind::of(&self.conn.get_atom_name(name)?.reply()?.name);
            let lives = || anyhow::Ok(self.conn.get_selection_owner(name)?.reply()?.owner != NONE);
            if let Some(kind) = kind.filter(|k| !all.contains(k)) {
                if lives()? {
                    all.push(kind);
                }
            }
        }
        Ok(all)
    }

    /// Whether a window belongs to an input method.
    fn is_method(&self, w: Window) -> Result<bool> {
        let (name, kind) = (AtomEnum::WM_CLASS, AtomEnum::STRING);
        let p = self.conn.get_property(false, w, name, kind, 0, 64)?;
        let p = p.reply()?.value;
        let mut both = p.split(|c| *c == 0);
        Ok(both.any(|c| ime::CLASSES.iter().any(|m| m.as_bytes() == c)))
    }

    /// The windows on the screen that no window manager has a say in.
    fn loose(&self) -> Result<Vec<Window>> {
        let all = self.conn.query_tree(self.root)?.reply()?.children;
        let asked: Result<Vec<_>, _> = all
            .iter()
            .map(|w| self.conn.get_window_attributes(*w))
            .collect();
        let shown = |c: Cookie<_, GetWindowAttributesReply>| {
            let a = c.reply().ok();
            a.is_some_and(|a| a.override_redirect && a.map_state == MapState::VIEWABLE)
        };
        let all = all.into_iter().zip(asked?);
        Ok(all.filter_map(|(w, c)| shown(c).then_some(w)).collect())
    }

    fn watch_menus(&mut self, on: bool) -> Result<()> {
        if self.listens != on {
            self.listen(on)?;
            self.listens = on;
        }
        Ok(())
    }

    /// What happens to windows is of interest.
    fn listen(&self, on: bool) -> Result<()> {
        let what = if on {
            // Answers to pings are for the window manager. Qt sends them to those who want to
            // know of the root window itself.
            EventMask::SUBSTRUCTURE_NOTIFY | EventMask::STRUCTURE_NOTIFY
        } else {
            EventMask::NO_EVENT
        };
        let aux = ChangeWindowAttributesAux::new().event_mask(what);
        self.conn.change_window_attributes(self.root, &aux)?;
        self.conn.flush()?;
        Ok(())
    }

    /// Waits until the program that has the keyboard has gone through all that came until now:
    /// it answers our question when it comes to it. One that knows no answers gets `else_` to do
    /// so.
    fn catch_up(&mut self, else_: Duration) -> Result<()> {
        let typed = std::mem::take(&mut self.typed);
        self.ask(self.front, else_ + EACH * typed.min(100), HANGS)?;
        Ok(())
    }

    /// Presses a key that means nothing to any program, and waits until it is through with it. If
    /// it uses an input method, that has seen it as well.
    fn knock(&mut self) -> Result<()> {
        if let Some(code) = self.keys()?.blank {
            self.write(&[(code, true), (code, false)])?;
            self.catch_up(match self.letterbox {
                Some(_) => SLOW,
                None => LEARN,
            })?;
        }
        Ok(())
    }

    /// Asks a program something that it answers when it comes to it. Not all of them know how.
    fn question(&mut self, whom: Option<Place>) -> Result<bool> {
        let w = whom.map_or(NONE, |f| f.window);
        // It may be gone.
        let knows = |all: Vec<u32>| all.contains(&self.ping);
        if w == NONE
            || !self
                .list(w, self.protocols, AtomEnum::ATOM)
                .is_ok_and(knows)
        {
            return Ok(false);
        }
        self.asked += 1;
        self.listen(true)?;
        let ask = [self.ping, self.asked, w, 0, 0];
        let ask = ClientMessageEvent::new(32, w, self.protocols, ask);
        self.conn.send_event(false, w, EventMask::NO_EVENT, ask)?;
        self.conn.flush()?;
        Ok(true)
    }

    /// Returns whether it has answered.
    fn ask(&mut self, whom: Option<Place>, else_: Duration, most: Duration) -> Result<bool> {
        if !self.question(whom)? {
            match self.letterbox {
                Some(_) => self.emptied(else_, most)?,
                None => sleep(else_),
            }
            return Ok(false);
        }
        let start = Instant::now();
        while self.answered != self.asked && start.elapsed() < most {
            sleep(Duration::from_millis(1));
            self.hear()?;
        }
        let answers = self.answered == self.asked;
        if !answers {
            tracing::debug!("the program does not answer");
        }
        self.listen(self.listens)?;
        // It may answer us before it has heard of them all.
        self.emptied(CALM.max(start.elapsed() * SLOWER), most)?;
        Ok(answers)
    }
}

type Connected = RustConnection;

type Grabbed<'a> = Cookie<'a, Connected, XIPassiveGrabDeviceReply>;

/// Has the server stop the keyboard when the user presses a key in a window. It has to be named:
/// for "all shared ones" the server would stop the cursor instead.
fn grab(c: &Connected, keyboard: DeviceId, w: Window) -> Result<Grabbed<'_>> {
    let mask = u32::from(XIEventMask::KEY_PRESS) | u32::from(XIEventMask::KEY_RELEASE);
    Ok(c.xinput_xi_passive_grab_device(
        CURRENT_TIME,
        w,
        NONE,
        ANY_KEY,
        keyboard,
        GrabType::KEYCODE,
        GrabMode22::SYNC,
        GrabMode::ASYNC,
        GrabOwner::NO_OWNER,
        &[mask],
        &[ModifierMask::ANY.into()],
    )?)
}

fn ungrab(c: &Connected, keyboard: DeviceId, w: Window) -> Result<VoidCookie<'_, Connected>> {
    let (kind, any) = (GrabType::KEYCODE, [ModifierMask::ANY.into()]);
    Ok(c.xinput_xi_passive_ungrab_device(w, ANY_KEY, keyboard, kind, &any)?)
}

const ALL: DeviceId = 0;
/// The cursors and keyboards that windows know of, one of each as a rule.
const ALL_SHARED: DeviceId = 1;
const ANY_KEY: u32 = 0;
/// Stands for upper case. No key has this number.
const UPPER: Keycode = 0;
/// What XKB calls the keyboard that all windows know.
const SHARED_KEYBOARD: DeviceSpec = 0x100;
/// What XTEST calls a movement to a place, and one from wherever the cursor is.
const ABSOLUTE: u8 = 0;
const RELATIVE: u8 = 1;

/// Not a device, but what programs inject.
fn is_xtest(d: &XIDeviceInfo) -> bool {
    String::from_utf8_lossy(&d.name).contains("XTEST")
}

impl Seat for Desk {
    type Window = Place;
    type Key = Keycode;
    // It hears about the keyboard first.
    const DEAF: Duration = Duration::ZERO;
    const ON_ITS_WAY: Duration = Duration::ZERO;
    // One that comes up later takes the keyboard back.
    const OPENS: Duration = MENU;

    fn protect(&mut self, keep_off: KeepOff) {
        self.keep_off = keep_off;
    }

    fn cursor(&mut self) -> Result<Way> {
        self.at()
    }

    fn holding(&mut self) -> Result<bool> {
        let any = KeyButMask::BUTTON1 | KeyButMask::BUTTON2 | KeyButMask::BUTTON3;
        Ok(self.state()? & u16::from(any) != 0 || self.is_pressed()?.0)
    }

    fn bent(&mut self) -> Result<bool> {
        let any = KeyButMask::SHIFT | KeyButMask::CONTROL | KeyButMask::MOD1 | KeyButMask::MOD4;
        Ok(self.state()? & u16::from(any) != 0)
    }

    fn act(&mut self, what: &[Act], with: &[Keycode]) -> Result<Way> {
        let (mut way, mut back) = ((0, 0), false);
        self.hear()?;
        super::check_mouse(what, &self.keep_off)?;
        let first = self.away.is_none() && matches!(what, [Act::Go(_), ..]);
        if first {
            self.set_out()?;
        }
        let mods = match with {
            [] => None,
            _ => Some(self.modifiers(with)?),
        };
        // What the user types in the meantime must not become a shortcut.
        let hushed = mods.is_some() && self.hush()?;
        if let Some(mods) = mods {
            self.lock(mods, true)?;
        }
        // Lefties have two of them the other way round, and some a wheel.
        let map = self.buttons()?;
        let real = |n: u8| map.iter().position(|b| *b == n).map_or(n, |i| i as u8 + 1);
        self.placed = false;
        let right = what.contains(&Act::Down(MouseButton::Right));
        if what.iter().any(|a| matches!(a, Act::Down(_))) {
            self.menus.clear();
            self.watch_menus(true)?;
            self.hit = self.found;
            self.may_come(if right { SLOW_MENU } else { MENU });
        }
        let number = |b| match b {
            MouseButton::Left => real(1),
            MouseButton::Middle => real(2),
            MouseButton::Right => real(3),
        };
        let mut allowed = Ok(());
        for a in what {
            self.up = None;
            if self.keep_off.enabled() && matches!(a, Act::Down(_) | Act::Wheel(..)) {
                // Moving may have taken several attempts. Check the actual cursor.
                allowed = self.at().and_then(|at| self.keep_off.mouse(at));
                if allowed.is_err() {
                    break;
                }
            }
            match *a {
                Act::Go(to) => way = plus(way, self.go(to)?),
                Act::Back(so_far) => {
                    let now = self.settled()?;
                    self.hear()?;
                    // Else they have put it somewhere themselves.
                    if !self.is_placed(now) {
                        self.turn_back()?;
                        self.bring_back(now, plus(so_far, way))?;
                    }
                    (way, back) = ((0, 0), true);
                }
                Act::Down(b) => self.fake_button(number(b), true)?,
                Act::Up(b) => {
                    self.fake_button(number(b), false)?;
                    self.clicked = true;
                    way = plus(way, self.finish(number(b))?);
                }
                Act::Wheel(dx, dy) => {
                    for (n, back, on) in [(dy, 4, 5), (dx, 6, 7)] {
                        let notch = real(if n < 0 { back } else { on });
                        for _ in 0..n.unsigned_abs() {
                            self.fake_button(notch, true)?;
                            self.fake_button(notch, false)?;
                        }
                        if n != 0 {
                            self.finish(notch)?;
                        }
                    }
                }
            }
        }
        if let Some(mods) = mods {
            self.lock(mods, false)?;
            if let Some(keyboard) = self.keyboard.filter(|_| hushed) {
                self.conn.xinput_xi_ungrab_device(CURRENT_TIME, keyboard)?;
            }
        }
        if allowed.is_err() && first {
            self.turn_back()?;
            self.bring_back(self.at()?, way)?;
            self.press_again()?;
        }
        allowed?;
        if first && self.is_beaten()? {
            if !back {
                for a in what {
                    if let Act::Down(b) = a {
                        self.fake_button(number(*b), false)?;
                    }
                }
                let now = self.settled()?;
                self.bring_back(now, way)?;
            }
            (self.away, self.stray, self.clicked) = (None, None, false);
            bail!(BUSY);
        }
        if back {
            self.press_again()?;
        }
        self.conn.flush()?;
        Ok(way)
    }

    fn placed(&mut self) -> Result<bool> {
        let now = self.at()?;
        self.hear()?;
        Ok(self.is_placed(now))
    }

    fn menu(&mut self) -> Result<bool> {
        self.hear()?;
        self.count_menus();
        self.see_to_menus()?;
        Ok(!self.menus.is_empty())
    }

    fn brace(&mut self) -> Result<()> {
        self.may_come(MENU);
        self.raise()
    }

    fn dismiss(&mut self) -> Result<()> {
        self.close_late_menus()
    }

    fn chooses(&mut self, _word: bool) -> Result<bool> {
        let ours = self.menu()?;
        for w in self.loose()? {
            let kind = self.list(w, self.kind, AtomEnum::ATOM)?;
            let menu = !ours && kind.iter().any(|k| self.offers.contains(k));
            // Those of an input method are never ours.
            if menu && !self.menus.contains(&w) || self.is_method(w)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn plain(&mut self, on: bool) -> Result<()> {
        if !on {
            if self.methods.are_off() {
                // Otherwise it would get the last keys.
                if let Some(l) = &mut self.letterbox {
                    l.owed += std::mem::take(&mut l.lost);
                }
                self.catch_up(FORGET)?;
                sleep(ARRIVES);
                self.methods.turn_on();
            }
            return self.close_letterbox();
        }
        let all = self.methods()?;
        self.sorts = all.contains(&ime::Kind::Ibus);
        if all.is_empty() {
            return Ok(());
        }
        // Until this window has told it that it has the keyboard, it means another one.
        self.open_letterbox()?;
        let answers = self.letterbox.is_some();
        if answers {
            // Some hand on a key before they look at what else has happened. The next one comes
            // after that.
            self.knock()?;
            self.knock()?;
        } else {
            self.catch_up(LEARN)?;
            sleep(ARRIVES);
            if !self.methods.see(&all) {
                self.knock()?;
                sleep(ARRIVES);
            }
        }
        let display = std::env::var("DISPLAY").unwrap_or_default();
        // The number is between the computer and the screen, as in `:0.0`.
        let number = display.rsplit(':').next().and_then(|n| n.split('.').next());
        let number = number.unwrap_or("0");
        if self.stop.is_none() {
            self.methods.turn_off(&all, number);
        }
        if answers && all.contains(&ime::Kind::Fcitx) {
            // Each window has a state of its own there. If it was another one's, it is not by now.
            self.knock()?;
            if self.stop.is_none() {
                self.methods.turn_off(&all, number);
            }
        }
        Ok(())
    }

    fn find(&mut self, key: &str) -> Result<Keycode> {
        let sym = named(key).with_context(|| format!("no key for {key:?}"))?;
        let (layout, _) = self.layout()?;
        // Programs do without Caps Lock in shortcuts.
        let plain = |k: &Keys, s| matches!(k.find(s, layout, false), Some((_, false)));
        // One that takes Shift or is on none gets a key where it does not.
        self.lend(&[sym], true, plain)?;
        let found = self.keys()?.find(sym, layout, false);
        let (code, _) = found.with_context(|| format!("no spare key for {key:?}"))?;
        Ok(code)
    }

    fn spell(&mut self, text: &str, most: usize) -> Result<Vec<Strokes<Keycode>>> {
        let all: Vec<Option<Keysym>> = text.chars().map(keysym).collect();
        let wanted: Vec<Keysym> = all.iter().copied().flatten().collect();
        let (layout, lock) = self.layout()?;
        let there = |k: &Keys, s| k.find(s, layout, lock).is_some();
        self.lend(&wanted, false, there)?;
        let mut out = Vec::new();
        for sym in all.into_iter().take(most) {
            let Some(sym) = sym else {
                out.push(Vec::new());
                continue;
            };
            let mut key = self.keys()?.find(sym, layout, lock);
            if key.is_none() {
                // All spare keys are lent.
                if !out.is_empty() {
                    break;
                }
                self.give_back_keys()?;
                self.lend(&wanted, false, there)?;
                key = self.keys()?.find(sym, layout, lock);
            }
            let (code, upper) = key.context("no spare key")?;
            let tap = [(code, true), (code, false)];
            out.push(match upper {
                true => vec![(UPPER, true), tap[0], tap[1], (UPPER, false)],
                false => tap.to_vec(),
            });
        }
        Ok(out)
    }

    // The keyboard stands still as soon as a key of the user's waits, so theirs always goes first.
    fn strike(&mut self, keys: &[(Keycode, bool)], _first: bool) -> Result<bool> {
        let first = keys.iter().find(|k| k.1 && k.0 != UPPER);
        if first.is_some() {
            self.watch_menus(true)?;
            self.may_come(MENU);
        }
        if let (true, Some((code, _)), Some(all)) = (self.sorts, first, &self.keys) {
            let lent = all.is_lent(*code);
            if self.letterbox.is_some() {
                return self.post(keys, lent);
            }
            if std::mem::replace(&mut self.lent, lent) != lent {
                self.catch_up(Duration::ZERO)?;
                sleep(SORT);
            }
        }
        let done = match self.letterbox {
            Some(_) if self.methods.are_off() => self.post(keys, false)?,
            _ => self.write(keys)?,
        };
        for (code, down) in keys.iter().filter(|_| done) {
            self.holds.retain(|k| k != code);
            self.holds.extend(down.then_some(*code));
        }
        Ok(done)
    }

    fn pressed(&mut self) -> Result<Set> {
        let down = self.conn.query_keymap()?.reply()?.keys;
        let is_down = |key: &u16| down[usize::from(key / 8)] >> (key % 8) & 1 != 0;
        Ok((0..256).filter(is_down).collect())
    }

    fn focus(&mut self) -> Result<Option<Place>> {
        let mut p = self.place()?;
        // The window manager says a little later than the server which window it is.
        let start = Instant::now();
        while self.managed
            && !self.inside(p.focus, p.window).unwrap_or(false)
            && start.elapsed() < AGREE
        {
            sleep(Duration::from_millis(3));
            p = self.place()?;
        }
        self.see_to_menus()?;
        // None is active on the bare desktop. A focus of 1 is whatever is under the pointer.
        let any = if self.managed { p.window } else { p.focus };
        self.front = (any > 1).then_some(p);
        Ok(self.front)
    }

    fn activate(&mut self, w: Place, raise: bool) -> Result<()> {
        self.from = self.front.filter(|f| *f != w).or(self.from);
        // What the user types there waits until it is theirs. See `returned`.
        self.watch(&[w.focus])?;
        // The window manager goes along with this one, but it does not raise the window.
        if !raise || w.window == NONE {
            self.conn
                .set_input_focus(InputFocus::POINTER_ROOT, w.focus, CURRENT_TIME)?;
            self.conn.flush()?;
            return Ok(());
        }
        // 2: at the user's request, like a click in the task bar.
        let ask = ClientMessageEvent::new(32, w.window, self.active, [2, CURRENT_TIME, 0, 0, 0]);
        self.conn.send_event(
            false,
            self.root,
            EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
            ask,
        )?;
        self.conn.flush()?;
        Ok(())
    }

    fn under(&mut self, (x, y): Way) -> Result<Option<Place>> {
        self.found = None;
        if !self.managed {
            return Ok(None);
        }
        let mut w = self.root;
        // From the outside in, as far as the window that a program opened.
        loop {
            let at = (x as i16, y as i16);
            let there = self.conn.translate_coordinates(self.root, w, at.0, at.1)?;
            w = there.reply()?.child;
            if w == NONE {
                return Ok(None);
            }
            if self.list(w, self.state, AtomEnum::ANY)?.is_empty() {
                continue;
            }
            let kind = self.list(w, self.kind, AtomEnum::ATOM)?;
            let furniture = kind.iter().any(|k| self.furniture.contains(k));
            let place = Place {
                window: w,
                focus: w,
            };
            self.found = Some(place);
            return Ok((!furniture).then_some(place));
        }
    }

    fn visible(&mut self, w: Place) -> Result<bool> {
        let window = if w.window == NONE { w.focus } else { w.window };
        let Ok(rect) = self.rect(window) else {
            return Ok(false);
        };
        let all = self.list(self.root, self.stack, AtomEnum::WINDOW)?;
        let above = all.iter().skip_while(|x| **x != window).skip(1);
        let above: Vec<Rect> = above.filter_map(|x| self.rect(*x).ok()).collect();
        Ok(shows(rect, &above))
    }

    fn akin(&mut self, a: Place, b: Place) -> Result<bool> {
        // Its dialogs may be another one's. That one says where they belong.
        let parent = AtomEnum::WM_TRANSIENT_FOR.into();
        let parent = self.list(b.window, parent, AtomEnum::WINDOW)?;
        let all = [b.window, b.focus].into_iter().chain(parent);
        let whose = self.program(a.window);
        Ok(all.filter(|w| *w > 1).any(|w| self.program(w) == whose))
    }

    // Every program tells an input method itself when it gets the keyboard, and when it loses it.
    // Browsers take their time for that, and change their mind in between. If the user has begun a
    // word by then, it falls apart.
    fn returned(&mut self) -> Result<()> {
        let (from, all) = (self.from.take(), self.methods()?);
        if from.is_none() || all.is_empty() {
            return Ok(());
        }
        self.guard(&Vec::from_iter(self.front))?;
        let start = Instant::now();
        let calm = match self.ask(from, LEARN, SLOW)? {
            true => CALM.max(start.elapsed() * SLOWER),
            false => CALM,
        };
        let (mut focus, mut since) = (self.methods.focus(&all), Instant::now());
        while since.elapsed() < calm && start.elapsed() < SLOW {
            sleep(Duration::from_millis(3));
            let now = self.methods.focus(&all);
            if now != focus {
                (focus, since) = (now, Instant::now());
            }
        }
        tracing::debug!("the input method is calm after {:?}", start.elapsed());
        Ok(())
    }

    fn guard(&mut self, places: &[Place]) -> Result<bool> {
        let Some(keyboard) = self.keyboard else {
            return Ok(false);
        };
        let mut wanted = Vec::new();
        for p in places {
            let w = self.ear(*p)?;
            if !wanted.contains(&w) {
                wanted.push(w);
            }
        }
        for w in &self.guarded {
            if !wanted.contains(w) {
                ungrab(&self.conn, keyboard, *w)?;
            }
        }
        self.guarded.retain(|w| wanted.contains(w));
        self.loose &= wanted.is_empty();
        self.watch(&wanted)?;
        Ok(self.guarded.len() == wanted.len())
    }

    fn caught(&mut self) -> Result<Caught> {
        self.hear()?;
        self.see_to_menus()?;
        self.conn.flush()?;
        let Some(code) = self.stop.or(self.shield.first()) else {
            return Ok(Caught::Nothing);
        };
        let is = self.keys().map(|k| k.plain(code, 0)).ok();
        Ok(match is.is_some_and(|is| Some(is) == named("escape")) {
            true => Caught::Esc,
            false => Caught::Something,
        })
    }

    fn forget(&mut self) -> Result<()> {
        if self.shield.first().is_some() {
            // It was for the menu as well.
            self.shield.forget();
            self.close_menus()?;
        }
        if self.stop.is_none() {
            return Ok(());
        }
        self.dropped = self.stop.take();
        self.go_on(EventMode::SYNC_DEVICE)?;
        // Ours that wait go the same way. The next one of the user's is another matter.
        loop {
            self.conn.sync()?;
            if !self.hear()? || self.stop.is_some() {
                return Ok(());
            }
        }
    }

    fn pass_on(&mut self) -> Result<()> {
        self.hear()?;
        if self.stop.is_some() && !self.late.is_empty() {
            // Ours that wait behind it must not get there as well.
            let now = self.place()?;
            self.guard(&[now])?;
            self.play()?;
            self.guard(&[])?;
        }
        self.late.clear();
        self.play()?;
        self.lower()?;
        self.loose = true;
        Ok(())
    }

    fn tidy(&mut self) -> Result<bool> {
        self.menu()?;
        if self.shield.is_up() {
            return Ok(false);
        }
        self.watch_menus(false)?;
        self.give_back_keys()?;
        // The user may choose another layout in the meantime.
        self.keys = None;
        // They may press something as long as the cursor is with us.
        let back = self.away.is_none();
        if back {
            self.watch_buttons(false)?;
        }
        Ok(back)
    }
}
