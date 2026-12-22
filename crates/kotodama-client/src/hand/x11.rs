//! X11: input through XTEST, windows through the window manager.
//!
//! X11 could give the model a second pointer and a second keyboard. But programs are not used to
//! those coming and going: GTK 3 ones die of it now and then, and Chromium does not listen to the
//! user's keyboard as long as there is another.

use std::thread::sleep;
use std::time::{Duration, Instant};

use anyhow::{ensure, Context, Result};
use kotodama_proto::MouseButton;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ClientMessageEvent, ConnectionExt as _, EventMask, InputFocus, KeyButMask,
    Keycode, Keysym, Window, BUTTON_PRESS_EVENT, BUTTON_RELEASE_EVENT, KEY_PRESS_EVENT,
    KEY_RELEASE_EVENT, MOTION_NOTIFY_EVENT,
};
use x11rb::protocol::xtest::ConnectionExt as _;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;
use x11rb::{CURRENT_TIME, NONE};

use super::Seat;
use crate::input::Dir;

const AGREE: Duration = Duration::from_millis(30);
/// Between two keys, or two notches of the wheel.
const KEY: Duration = Duration::from_millis(2);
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
    keys: Option<Keys>,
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

/// What the keys mean.
struct Keys {
    first: Keycode,
    per: usize,
    syms: Vec<Keysym>,
    /// Keys without a meaning, to lend one to.
    spare: Vec<Keycode>,
    lent: Vec<(Keysym, Keycode)>,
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
        let can = conn
            .get_property(false, root, supported, AtomEnum::ATOM, 0, 1024)?
            .reply()?;
        let managed = can.value32().is_some_and(|mut v| v.any(|a| a == active));
        Ok(Self {
            root,
            conn,
            active,
            managed,
            keys: None,
        })
    }

    fn fake(&self, kind: u8, detail: u8, (x, y): (i32, i32)) -> Result<()> {
        self.conn
            .xtest_fake_input(kind, detail, CURRENT_TIME, self.root, x as i16, y as i16, 0)?;
        self.conn.flush()?;
        Ok(())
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
            let s = self.conn.setup();
            let (first, count) = (s.min_keycode, s.max_keycode - s.min_keycode + 1);
            let map = self.conn.get_keyboard_mapping(first, count)?.reply()?;
            self.keys = Some(Keys::new(first, map.keysyms_per_keycode, map.keysyms));
        }
        Ok(self.keys.as_mut().expect("just loaded"))
    }

    /// Lends spare keys to the characters that are on none, as far as they go round.
    fn lend(&mut self, wanted: &[Keysym], find: impl Fn(&Keys, Keysym) -> bool) -> Result<()> {
        let keys = self.keys()?;
        let mut fresh = Vec::new();
        for &sym in wanted {
            if keys.lent(sym).is_none() && !find(keys, sym) {
                let Some(code) = keys.spare.pop() else { break };
                keys.lent.push((sym, code));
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
            for (_, code) in keys.lent.drain(..) {
                self.conn.change_keyboard_mapping(1, code, 1, &[0])?;
                keys.spare.push(code);
            }
            self.conn.sync()?;
        }
        Ok(())
    }

    fn stroke(&self, code: Keycode, dir: Dir) -> Result<()> {
        if dir != Dir::Release {
            self.fake(KEY_PRESS_EVENT, code, (0, 0))?;
        }
        if dir != Dir::Press {
            self.fake(KEY_RELEASE_EVENT, code, (0, 0))?;
        }
        Ok(())
    }

    fn click(&self, button: u8) -> Result<()> {
        self.fake(BUTTON_PRESS_EVENT, button, (0, 0))?;
        self.fake(BUTTON_RELEASE_EVENT, button, (0, 0))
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
        let p = self
            .conn
            .get_property(false, self.root, self.active, AtomEnum::WINDOW, 0, 1)?
            .reply()?;
        let first = p.value32().and_then(|mut v| v.next());
        Ok(first.unwrap_or(NONE))
    }
}

impl Seat for Desk {
    type Window = Place;

    fn cursor(&mut self) -> Result<(i32, i32)> {
        let p = self.conn.query_pointer(self.root)?.reply()?;
        Ok((p.root_x as i32, p.root_y as i32))
    }

    fn go(&mut self, to: (i32, i32)) -> Result<()> {
        self.fake(MOTION_NOTIFY_EVENT, 0, to)
    }

    fn holding(&mut self) -> Result<bool> {
        let any = KeyButMask::BUTTON1 | KeyButMask::BUTTON2 | KeyButMask::BUTTON3;
        Ok(self.state()? & u16::from(any) != 0)
    }

    fn button(&mut self, b: MouseButton, down: bool) -> Result<()> {
        let b = match b {
            MouseButton::Left => 1,
            MouseButton::Middle => 2,
            MouseButton::Right => 3,
        };
        let kind = if down {
            BUTTON_PRESS_EVENT
        } else {
            BUTTON_RELEASE_EVENT
        };
        self.fake(kind, b, (0, 0))
    }

    fn wheel(&mut self, dx: i32, dy: i32) -> Result<()> {
        for (n, back, on) in [(dy, 4, 5), (dx, 6, 7)] {
            for _ in 0..n.unsigned_abs() {
                self.click(if n < 0 { back } else { on })?;
                sleep(KEY);
            }
        }
        Ok(())
    }

    fn key(&mut self, key: &str, dir: Dir) -> Result<()> {
        let sym = named(key).with_context(|| format!("no key for {key:?}"))?;
        let (layout, _) = self.layout()?;
        let plain = |k: &Keys, s| matches!(k.find(s, layout), Some((_, false)));
        // One that takes Shift or is on none gets a key where it does not.
        self.lend(&[sym], plain)?;
        let keys = self.keys()?;
        let code = keys
            .lent(sym)
            .or_else(|| keys.find(sym, layout).map(|(code, _)| code))
            .with_context(|| format!("no spare key for {key:?}"))?;
        self.stroke(code, dir)?;
        sleep(KEY);
        Ok(())
    }

    fn text(&mut self, s: &str) -> Result<()> {
        let all: Vec<Keysym> = s.chars().filter_map(keysym).collect();
        let (layout, lock) = self.layout()?;
        let there = |k: &Keys, s| k.find(s, layout).is_some();
        let shift = self.keys()?.find(SHIFT, 0).context("no Shift key")?.0;
        for (i, &sym) in all.iter().enumerate() {
            let keys = self.keys()?;
            if keys.lent(sym).is_none() && !there(keys, sym) {
                if keys.spare.is_empty() {
                    sleep(FORGET);
                    self.give_back_keys()?;
                }
                self.lend(&all[i..], there)?;
            }
            let keys = self.keys()?;
            let (code, upper) = match keys.lent(sym) {
                Some(code) => (code, false),
                None => keys.find(sym, layout).context("no spare key")?,
            };
            // Caps Lock turns letters round.
            let letter = u8::try_from(sym).is_ok_and(|c| c.is_ascii_alphabetic());
            let upper = upper != (lock && letter);
            if upper {
                self.stroke(shift, Dir::Press)?;
            }
            self.stroke(code, Dir::Click)?;
            if upper {
                self.stroke(shift, Dir::Release)?;
            }
            sleep(KEY);
        }
        Ok(())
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

    fn tidy(&mut self) -> Result<()> {
        while self.conn.poll_for_event()?.is_some() {}
        self.give_back_keys()?;
        // The user may choose another layout in the meantime.
        self.keys = None;
        Ok(())
    }
}

impl Keys {
    fn new(first: Keycode, per: u8, syms: Vec<Keysym>) -> Self {
        let per = (per as usize).max(1);
        let spare = syms
            .chunks(per)
            .enumerate()
            .filter(|(_, s)| s.iter().all(|x| *x == 0))
            .map(|(i, _)| first + i as u8)
            .collect();
        Self {
            first,
            per,
            syms,
            spare,
            lent: Vec::new(),
        }
    }

    /// The spare key that has this character for now.
    fn lent(&self, sym: Keysym) -> Option<Keycode> {
        self.lent.iter().find(|l| l.0 == sym).map(|l| l.1)
    }

    /// The key that has it in a layout, and whether it takes Shift.
    fn find(&self, sym: Keysym, layout: usize) -> Option<(Keycode, bool)> {
        // The list has two layouts, each without and with Shift. More are not in it.
        let on = |shift: usize| {
            let keys = self.syms.chunks(self.per);
            keys.enumerate()
                .find(|(_, s)| {
                    let one = s.iter().skip(2).all(|x| *x == 0);
                    let i = if one { shift } else { 2 * layout + shift };
                    layout < 2 && s.get(i) == Some(&sym) && !is_keypad(s[0])
                })
                .map(|(i, _)| (self.first + i as u8, shift == 1))
        };
        on(0).or_else(|| on(1))
    }
}

fn is_keypad(sym: Keysym) -> bool {
    (0xff80..=0xffbd).contains(&sym)
}

const SHIFT: Keysym = 0xffe1;

/// The name that X has for a character; `None` for control characters.
fn keysym(c: char) -> Option<Keysym> {
    Some(match c {
        '\n' => 0xff0d,
        '\t' => 0xff09,
        ' '..='~' | '\u{a0}'..='\u{ff}' => c as u32,
        c if c.is_control() => return None,
        c => 0x0100_0000 | c as u32,
    })
}

fn named(key: &str) -> Option<Keysym> {
    Some(match key {
        "ctrl" => 0xffe3,
        "alt" => 0xffe9,
        "shift" => SHIFT,
        "super" => 0xffeb,
        "return" => 0xff0d,
        "tab" => 0xff09,
        "space" => 0x20,
        "backspace" => 0xff08,
        "delete" => 0xffff,
        "escape" => 0xff1b,
        "home" => 0xff50,
        "left" => 0xff51,
        "up" => 0xff52,
        "right" => 0xff53,
        "down" => 0xff54,
        "pageup" => 0xff55,
        "pagedown" => 0xff56,
        "end" => 0xff57,
        "printscreen" => 0xff61,
        "insert" => 0xff63,
        "capslock" => 0xffe5,
        _ => {
            let f = key.strip_prefix('f').and_then(|n| n.parse::<u32>().ok());
            if let Some(n @ 1..=12) = f {
                return Some(0xffbd + n);
            }
            let mut chars = key.chars();
            return chars
                .next()
                .filter(|_| chars.next().is_none())
                .and_then(keysym);
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_keys_and_spares() {
        // Codes 10 to 14: a digit, a letter, an empty one, the keypad, one that has no layouts.
        let k = Keys::new(
            10,
            4,
            vec![
                0x31, 0x21, 0x31, 0x21, //
                0x61, 0x41, 0x6c6, 0x6e6, //
                0, 0, 0, 0, //
                0xff9c, 0x31, 0, 0, //
                0xffe1, 0, 0, 0, //
            ],
        );
        assert_eq!(k.find('1' as u32, 0), Some((10, false)));
        assert_eq!(k.find('!' as u32, 1), Some((10, true)));
        assert_eq!(k.find('A' as u32, 0), Some((11, true)));
        assert_eq!(k.find('a' as u32, 1), None);
        assert_eq!(k.find(0x6c6, 1), Some((11, false)));
        assert_eq!(k.find(0x6c6, 2), None);
        assert_eq!(k.find(SHIFT, 1), Some((14, false)));
        assert_eq!(k.spare, [12]);
    }

    #[test]
    fn names_of_characters_and_keys() {
        assert_eq!(keysym('a'), Some(0x61));
        assert_eq!(keysym('é'), Some(0xe9));
        assert_eq!(keysym('你'), Some(0x0100_4f60));
        assert_eq!(keysym('\n'), named("return"));
        assert_eq!(keysym('\u{7}'), None);
        assert_eq!(named("f12"), Some(0xffc9));
        assert_eq!(named("f"), Some(0x66));
        assert_eq!(named("ctrl"), Some(0xffe3));
        for k in crate::input::NAMED_KEYS {
            assert!(named(k).is_some(), "{k}");
        }
    }
}
