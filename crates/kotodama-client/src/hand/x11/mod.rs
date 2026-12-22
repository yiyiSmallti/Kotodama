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
//! it goes on by itself. An open menu is out of reach: most take the keyboard for themselves.

use std::thread::sleep;
use std::time::{Duration, Instant};

use anyhow::{ensure, Context, Result};
use kotodama_proto::MouseButton;
use x11rb::connection::{Connection, SequenceNumber};
use x11rb::cookie::{Cookie, VoidCookie};
use x11rb::protocol::xinput::{
    ChangeReason, ConnectionExt as _, DeviceClassData, DeviceId, DeviceType,
    EventMask as DeviceEvents, EventMode, GrabMode22, GrabOwner, GrabType, KeyEventFlags,
    ModifierMask, ValuatorMode, XIDeviceInfo, XIEventMask, XIPassiveGrabDeviceReply,
};
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ChangeWindowAttributesAux, ClientMessageEvent, ConnectionExt as _, EventMask,
    GrabMode, InputFocus, KeyButMask, Keycode, Keysym, MapState, Window, BUTTON_PRESS_EVENT,
    BUTTON_RELEASE_EVENT, KEY_PRESS_EVENT, KEY_RELEASE_EVENT, MOTION_NOTIFY_EVENT,
};
use x11rb::protocol::xtest::ConnectionExt as _;
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;
use x11rb::{CURRENT_TIME, NONE};

use super::{shows, Act, Caught, Rect, Seat, Strokes, ARRIVE};
use keys::{keysym, named, Keys, SHIFT};

mod keys;
mod probe;

pub use probe::Probe;

const AGREE: Duration = Duration::from_millis(30);
/// Programs need this long to see that a key means something new.
const LEARN: Duration = Duration::from_millis(30);
/// Before a key changes its meaning, even slow programs should have looked up the old one.
const FORGET: Duration = Duration::from_millis(150);

pub struct Desk {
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
    keys: Option<Keys>,
    /// The shared cursor and keyboard, and what programs inject into them. None if the server
    /// does not tell devices apart.
    mouse: Option<DeviceId>,
    keyboard: Option<DeviceId>,
    injected: Vec<DeviceId>,
    /// The windows whose keys are caught.
    guarded: Vec<Window>,
    /// The user's key that the keyboard stands still at.
    stop: Option<Stop>,
    /// Keys of ours that the server has yet to come to, after that one.
    queued: Vec<(Keycode, bool)>,
    /// Those that we hold.
    held: Vec<Keycode>,
    /// The user may still hold one that went nowhere.
    dropped: Option<Keycode>,
    /// See [`Seat::placed`].
    placed: bool,
    /// We want to know when a menu comes up, and one has.
    menus: bool,
    menu: bool,
}

struct Stop {
    code: Keycode,
    /// How far the server was with our requests.
    at: SequenceNumber,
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
        let can = conn
            .get_property(false, root, supported, AtomEnum::ATOM, 0, 1024)?
            .reply()?;
        let managed = can.value32().is_some_and(|mut v| v.any(|a| a == active));
        let mut desk = Self {
            root,
            conn,
            active,
            managed,
            stack,
            state,
            kind,
            furniture,
            keys: None,
            mouse: None,
            keyboard: None,
            injected: Vec::new(),
            guarded: Vec::new(),
            stop: None,
            queued: Vec::new(),
            held: Vec::new(),
            dropped: None,
            placed: false,
            menus: false,
            menu: false,
        };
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
        Ok(())
    }

    /// Injects something, when it is sent.
    fn fake(&self, kind: u8, detail: u8, (x, y): (i32, i32)) -> Result<()> {
        self.conn
            .xtest_fake_input(kind, detail, CURRENT_TIME, self.root, x as i16, y as i16, 0)?;
        Ok(())
    }

    fn fake_key(&self, (code, down): (Keycode, bool)) -> Result<()> {
        let kind = if down {
            KEY_PRESS_EVENT
        } else {
            KEY_RELEASE_EVENT
        };
        self.fake(kind, code, (0, 0))
    }

    fn fake_button(&self, button: u8, down: bool) -> Result<()> {
        let kind = if down {
            BUTTON_PRESS_EVENT
        } else {
            BUTTON_RELEASE_EVENT
        };
        self.fake(kind, button, (0, 0))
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
            self.keys = Some(self.load_keys()?);
        }
        Ok(self.keys.as_mut().expect("just loaded"))
    }

    fn load_keys(&self) -> Result<Keys> {
        let s = self.conn.setup();
        let (first, count) = (s.min_keycode, s.max_keycode - s.min_keycode + 1);
        // The user's keyboard may have another layout than the one that we type on.
        for id in self.injected.iter().filter_map(|id| u8::try_from(*id).ok()) {
            let map = self.conn.xinput_get_device_key_mapping(id, first, count)?;
            if let Ok(map) = map.reply() {
                return Ok(Keys::new(first, map.keysyms_per_keycode, map.keysyms));
            }
        }
        let map = self.conn.get_keyboard_mapping(first, count)?.reply()?;
        Ok(Keys::new(first, map.keysyms_per_keycode, map.keysyms))
    }

    /// Lends spare keys to the characters that are on none, as far as they go round.
    fn lend(&mut self, wanted: &[Keysym], find: impl Fn(&Keys, Keysym) -> bool) -> Result<()> {
        let keys = self.keys()?;
        let mut fresh = Vec::new();
        for &sym in wanted {
            if keys.lent(sym).is_none() && !find(keys, sym) {
                let Some(code) = keys.spare.pop() else { break };
                keys.borrowed.push((sym, code));
                fresh.push((sym, code));
            }
        }
        for &(sym, code) in &fresh {
            self.conn.change_keyboard_mapping(1, code, 2, &[sym, sym])?;
        }
        if !fresh.is_empty() {
            self.conn.sync()?;
            sleep(LEARN);
        }
        Ok(())
    }

    fn give_back_keys(&mut self) -> Result<()> {
        if let Some(keys) = &mut self.keys {
            for (_, code) in keys.borrowed.drain(..) {
                self.conn.change_keyboard_mapping(1, code, 1, &[0])?;
                keys.spare.push(code);
            }
            self.conn.sync()?;
        }
        Ok(())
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

    /// Waits until the server is through with the clicks that it got. A window manager may stop
    /// it at the first, to have a look. Then the others go to wherever the cursor is by the time
    /// it goes on.
    fn arrive(&self) -> Result<()> {
        let start = Instant::now();
        let Some(mouse) = self.mouse else {
            return Ok(());
        };
        loop {
            let now = self.conn.xinput_xi_query_pointer(self.root, mouse)?;
            if now.reply()?.buttons.iter().all(|b| *b == 0) || start.elapsed() > ARRIVE {
                tracing::trace!("the click took {:?}", start.elapsed());
                return Ok(());
            }
            sleep(Duration::from_micros(100));
        }
    }

    /// The keyboard goes on from where it stands still.
    fn go_on(&self, how: EventMode) -> Result<()> {
        if let Some(k) = self.keyboard {
            let c = &self.conn;
            c.xinput_xi_allow_events(CURRENT_TIME, k, how, 0, NONE)?;
        }
        Ok(())
    }

    /// Takes in what the server has to say. Returns whether it was anything about keys.
    fn hear(&mut self) -> Result<bool> {
        let mut any = false;
        while let Some((event, at)) = self.conn.poll_for_event_with_sequence()? {
            let (e, down) = match event {
                Event::XinputKeyPress(e) => (e, true),
                Event::XinputKeyRelease(e) => (e, false),
                Event::XinputDeviceChanged(e) => {
                    if e.reason == ChangeReason::SLAVE_SWITCH {
                        self.placed = e.classes.iter().any(|c| match &c.data {
                            DeviceClassData::Valuator(v) => v.mode == ValuatorMode::ABSOLUTE,
                            _ => false,
                        });
                    }
                    continue;
                }
                Event::MapNotify(e) => {
                    self.menu |= e.override_redirect;
                    continue;
                }
                _ => continue,
            };
            any = true;
            let code = e.detail as u8;
            let queued = self.queued.iter().position(|k| *k == (code, down));
            if let Some(i) = queued.filter(|_| self.injected.contains(&e.sourceid)) {
                // One of ours that comes too late.
                self.queued.drain(..=i);
            } else if down {
                let again = e.flags.contains(KeyEventFlags::KEY_REPEAT);
                // With a modifier of ours it would do something that nobody wants.
                let crossed = !self.held.is_empty() && e.mods.base != 0;
                if crossed {
                    self.dropped = Some(code);
                } else if !again || self.dropped != Some(code) {
                    self.stop = Some(Stop { code, at });
                    continue;
                }
            }
            self.go_on(EventMode::SYNC_DEVICE)?;
        }
        Ok(any)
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

    fn watch_menus(&mut self, on: bool) -> Result<()> {
        if self.menus != on {
            let what = if on {
                EventMask::SUBSTRUCTURE_NOTIFY
            } else {
                EventMask::NO_EVENT
            };
            let aux = ChangeWindowAttributesAux::new().event_mask(what);
            self.conn.change_window_attributes(self.root, &aux)?;
            self.conn.flush()?;
            self.menus = on;
        }
        Ok(())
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
/// What XTEST calls a movement that starts from where the cursor is.
const RELATIVE: u8 = 1;

/// Not a device, but what programs inject.
fn is_xtest(d: &XIDeviceInfo) -> bool {
    String::from_utf8_lossy(&d.name).contains("XTEST")
}

impl Seat for Desk {
    type Window = Place;
    type Key = Keycode;

    fn cursor(&mut self) -> Result<(i32, i32)> {
        let p = self.conn.query_pointer(self.root)?.reply()?;
        Ok((p.root_x as i32, p.root_y as i32))
    }

    fn holding(&mut self) -> Result<bool> {
        let any = KeyButMask::BUTTON1 | KeyButMask::BUTTON2 | KeyButMask::BUTTON3;
        Ok(self.state()? & u16::from(any) != 0)
    }

    fn act(&mut self, what: &[Act]) -> Result<()> {
        let mut clicked = false;
        self.hear()?;
        (self.placed, self.menu) = (false, false);
        self.watch_menus(what.contains(&Act::Up(MouseButton::Right)))?;
        let number = |b| match b {
            MouseButton::Left => 1,
            MouseButton::Middle => 2,
            MouseButton::Right => 3,
        };
        for a in what {
            match *a {
                Act::Go(to) => self.fake(MOTION_NOTIFY_EVENT, 0, to)?,
                Act::Shift(by) => {
                    if clicked {
                        self.arrive()?;
                    }
                    self.fake(MOTION_NOTIFY_EVENT, RELATIVE, by)?;
                }
                Act::Down(b) => self.fake_button(number(b), true)?,
                Act::Up(b) => self.fake_button(number(b), false)?,
                Act::Wheel(dx, dy) => {
                    for (n, back, on) in [(dy, 4, 5), (dx, 6, 7)] {
                        let notch = if n < 0 { back } else { on };
                        for _ in 0..n.unsigned_abs() {
                            self.fake_button(notch, true)?;
                            self.fake_button(notch, false)?;
                        }
                    }
                }
            }
            clicked |= matches!(a, Act::Up(_) | Act::Wheel(..));
        }
        self.conn.flush()?;
        Ok(())
    }

    fn placed(&mut self) -> Result<bool> {
        self.conn.sync()?;
        self.hear()?;
        Ok(self.placed)
    }

    fn menu(&mut self) -> Result<bool> {
        self.hear()?;
        Ok(self.menu)
    }

    fn find(&mut self, key: &str) -> Result<Keycode> {
        let sym = named(key).with_context(|| format!("no key for {key:?}"))?;
        let (layout, _) = self.layout()?;
        let plain = |k: &Keys, s| matches!(k.find(s, layout), Some((_, false)));
        // One that takes Shift or is on none gets a key where it does not.
        self.lend(&[sym], plain)?;
        let keys = self.keys()?;
        keys.lent(sym)
            .or_else(|| keys.find(sym, layout).map(|(code, _)| code))
            .with_context(|| format!("no spare key for {key:?}"))
    }

    fn spell(&mut self, text: &str, most: usize) -> Result<(usize, Strokes<Keycode>)> {
        let all: Vec<Option<Keysym>> = text.chars().map(keysym).collect();
        let wanted: Vec<Keysym> = all.iter().copied().flatten().collect();
        let (layout, lock) = self.layout()?;
        let there = |k: &Keys, s| k.find(s, layout).is_some();
        let shift = self.keys()?.find(SHIFT, 0).context("no Shift key")?.0;
        self.lend(&wanted, there)?;
        let mut out = Vec::new();
        for (i, sym) in all.iter().enumerate().take(most) {
            let Some(sym) = *sym else { continue };
            let find = |k: &Keys| {
                let lent = k.lent(sym).map(|code| (code, false));
                lent.or_else(|| k.find(sym, layout))
            };
            let mut key = find(self.keys()?);
            if key.is_none() {
                // All spare keys are lent.
                if !out.is_empty() {
                    return Ok((i, out));
                }
                sleep(FORGET);
                self.give_back_keys()?;
                self.lend(&wanted, there)?;
                key = find(self.keys()?);
            }
            let (code, upper) = key.context("no spare key")?;
            // Caps Lock turns letters round.
            let letter = u8::try_from(sym).is_ok_and(|c| c.is_ascii_alphabetic());
            let tap = [(code, true), (code, false)];
            match upper != (lock && letter) {
                true => out.extend([(shift, true), tap[0], tap[1], (shift, false)]),
                false => out.extend(tap),
            }
        }
        Ok((all.len().min(most), out))
    }

    fn strike(&mut self, keys: &[(Keycode, bool)]) -> Result<bool> {
        self.hear()?;
        if self.stop.is_some() && keys.iter().any(|k| k.1) {
            return Ok(false);
        }
        // The guard would catch ours, too, so it is off for as long as it takes the server to
        // press them. All that is one piece.
        let guarded = std::mem::take(&mut self.guarded);
        let keyboard = self.keyboard.unwrap_or(ALL);
        let mut off = None;
        for w in &guarded {
            let at = ungrab(&self.conn, keyboard, *w)?.sequence_number();
            off.get_or_insert(at);
        }
        for k in keys {
            self.fake_key(*k)?;
        }
        let mut again = Vec::new();
        for w in &guarded {
            again.push((*w, grab(&self.conn, keyboard, *w)?));
        }
        self.conn.sync()?;
        for (w, on) in again {
            if on.reply().is_ok_and(|r| r.modifiers.is_empty()) {
                self.guarded.push(w);
            }
        }
        for (code, down) in keys {
            self.held.retain(|k| k != code);
            if *down {
                self.held.push(*code);
            }
        }
        self.hear()?;
        let quicker = |s: &Stop| off.is_none_or(|off| s.at < off);
        if !self.stop.as_ref().is_some_and(quicker) {
            return Ok(true);
        }
        // Ours wait behind it. None that is only down must stay so.
        self.queued.extend(keys);
        for code in std::mem::take(&mut self.held) {
            if keys.contains(&(code, true)) {
                self.fake_key((code, false))?;
                self.queued.push((code, false));
            } else {
                self.held.push(code);
            }
        }
        self.conn.flush()?;
        Ok(false)
    }

    fn pressed(&mut self) -> Result<bool> {
        Ok(self.conn.query_keymap()?.reply()?.keys != [0; 32])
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
        // None is active on the bare desktop. A focus of 1 is whatever is under the pointer.
        let any = if self.managed { p.window } else { p.focus };
        Ok((any > 1).then_some(p))
    }

    fn activate(&mut self, w: Place, raise: bool) -> Result<()> {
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

    fn under(&mut self, (x, y): (i32, i32)) -> Result<Option<Place>> {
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
        // Everything that a program has on the server gets a number out of the same range.
        let of = |w: Window| w & !self.conn.setup().resource_id_mask;
        // Its dialogs may be another one's. That one says where they belong.
        let parent = AtomEnum::WM_TRANSIENT_FOR.into();
        let parent = self.list(b.window, parent, AtomEnum::WINDOW)?;
        let all = [b.window, b.focus].into_iter().chain(parent);
        Ok(all.filter(|w| *w > 1).any(|w| of(w) == of(a.window)))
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
        let mut asked = Vec::new();
        for w in &wanted {
            if !self.guarded.contains(w) {
                asked.push((*w, grab(&self.conn, keyboard, *w)?));
            }
        }
        for (w, on) in asked {
            if on.reply().is_ok_and(|r| r.modifiers.is_empty()) {
                self.guarded.push(w);
            }
        }
        self.conn.flush()?;
        Ok(self.guarded.len() == wanted.len())
    }

    fn caught(&mut self) -> Result<Caught> {
        self.hear()?;
        self.conn.flush()?;
        let Some(code) = self.stop.as_ref().map(|s| s.code) else {
            return Ok(Caught::Nothing);
        };
        let esc = named("escape").and_then(|esc| self.keys().ok()?.find(esc, 0));
        Ok(match esc.is_some_and(|(esc, _)| esc == code) {
            true => Caught::Esc,
            false => Caught::Something,
        })
    }

    fn forget(&mut self) -> Result<()> {
        let Some(stop) = self.stop.take() else {
            return Ok(());
        };
        self.dropped = Some(stop.code);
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
        if self.stop.is_some() && !self.queued.is_empty() {
            // Ours that wait behind it must not get there as well.
            let now = self.place()?;
            self.guard(&[now])?;
            self.play()?;
            self.guard(&[])?;
        }
        self.queued.clear();
        self.play()
    }

    fn tidy(&mut self) -> Result<()> {
        self.hear()?;
        self.watch_menus(false)?;
        self.give_back_keys()?;
        // The user may choose another layout in the meantime.
        self.keys = None;
        Ok(())
    }
}
