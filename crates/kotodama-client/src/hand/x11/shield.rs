//! What the user types while a menu of the model's is open.
//!
//! Most menus take the keyboard for themselves, and nobody can take it from them. The user, who
//! types on in a window of their own, would write into the menu, where one letter is enough to
//! choose something.
//!
//! But the server has a help for those who touch more keys than they mean to: one counts only if
//! it is held for a while. With that on for the user's keyboards, no window hears of what they
//! type, and we still do. The menu is closed then, and they get all of it in their own window. If
//! we die, the server turns it off by itself.

use std::thread::sleep;
use std::time::{Duration, Instant};

use anyhow::Result;
use x11rb::connection::{Connection as _, SequenceNumber};
use x11rb::protocol::xinput::{
    ConnectionExt as _, DeviceId, DeviceType, GrabOwner, InputStateData, RawKeyPressEvent,
    XIDeviceInfo, DEVICE_KEY_PRESS_EVENT, DEVICE_KEY_RELEASE_EVENT,
};
use x11rb::protocol::xkb::{AXOption, BoolCtrl, ConnectionExt as _, Control, PerClientFlag, VMod};
use x11rb::protocol::xproto::{GrabMode, GrabStatus, Keycode, ModMask, Window, KEY_RELEASE_EVENT};
use x11rb::protocol::xtest::ConnectionExt as _;
use x11rb::wrapper::ConnectionExt as _;
use x11rb::{CURRENT_TIME, NONE};

use super::{Desk, Seat, ALL, SHARED_KEYBOARD};
use crate::hand::MENU;

/// Keys would count after so many milliseconds. We are through with them long before.
const HELD: u16 = 2000;
/// What takes the keyboard within this time after the model has done something is its doing.
const OPENS: Duration = Duration::from_secs(1);
/// Some menus have the keyboard before they can be seen. But if there is none after this time, it
/// is something else: a program that asks for a password, perhaps.
const COMES: Duration = Duration::from_millis(200);
/// One closes within this time after Esc. There may be some in others.
const CLOSES: Duration = Duration::from_millis(80);
const DEEP: usize = 6;

/// A key of the user's that has gone down (true) or up.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Stroke {
    keyboard: DeviceId,
    key: Keycode,
    down: bool,
    /// See [`super::stray::Away`].
    number: SequenceNumber,
}

/// What of the model's may have opened a menu, and how long that may take.
#[derive(Clone, Copy, Debug)]
pub struct Did {
    pub at: Instant,
    pub most: Duration,
}

/// It is up from before the model clicks until there is no menu, or none any more. And while it
/// holds a key, or that one would go on in the user's window.
#[derive(Default)]
pub struct Shield {
    up: bool,
    /// The user's keyboards that it is there for, and for how long keys had to be held if they
    /// ever needed that.
    keyboards: Vec<(DeviceId, u16)>,
    /// What was typed before this went where it always goes.
    from: SequenceNumber,
    /// When something took the keyboard for itself, whether it still has it, and whether that is
    /// a menu.
    taken: Option<Instant>,
    has_it: bool,
    sure: bool,
    /// Shift and the like, if they held it at that time.
    before: Vec<Stroke>,
    /// What they typed since.
    typed: Vec<Stroke>,
}

impl Shield {
    pub fn is_up(&self) -> bool {
        self.up
    }

    /// The first key that waits.
    pub fn first(&self) -> Option<Keycode> {
        self.typed.iter().find(|s| s.down).map(|s| s.key)
    }

    pub fn forget(&mut self) {
        self.typed.clear();
    }
}

/// Leaves out what we have done ourselves.
fn without(mut all: Vec<Stroke>, ours: &[Stroke]) -> Vec<Stroke> {
    for o in ours {
        if let Some(i) = all.iter().position(|s| s == o) {
            all.remove(i);
        }
    }
    all
}

/// Leaves out what does nothing: keys that only go up, as they had gone down before, and all of
/// it if nothing was typed.
fn wanted(all: &[Stroke]) -> Vec<Stroke> {
    let mut out: Vec<Stroke> = Vec::new();
    for s in all {
        let same = |d: &Stroke| (d.keyboard, d.key, d.down) == (s.keyboard, s.key, true);
        if s.down || out.iter().any(same) {
            out.push(*s);
        }
    }
    // The ones without a number were down already.
    match out.iter().any(|s| s.down && s.number != 0) {
        true => out,
        false => Vec::new(),
    }
}

/// The keys that are still down after all this.
fn held(all: &[Stroke]) -> Vec<Stroke> {
    let mut down: Vec<Stroke> = Vec::new();
    for s in all {
        down.retain(|d| (d.keyboard, d.key) != (s.keyboard, s.key));
        down.extend(s.down.then_some(*s));
    }
    down
}

impl Desk {
    pub fn hear_stroke(&mut self, e: &RawKeyPressEvent, down: bool, number: SequenceNumber) {
        let key = e.detail as Keycode;
        // The shared keyboard tells of all of them once more.
        if e.deviceid != e.sourceid || self.injected.contains(&e.sourceid) || key == self.nobodys()
        {
            return;
        }
        if down {
            self.stirs = Some(Instant::now());
        }
        let keyboard = e.deviceid;
        let there = self.shield.keyboards.iter().any(|k| k.0 == keyboard);
        if there && number >= self.shield.from {
            self.shield.typed.push(Stroke {
                keyboard,
                key,
                down,
                number,
            });
        }
    }

    /// The first number that a key can have. None has it.
    fn nobodys(&self) -> Keycode {
        self.conn.setup().min_keycode
    }

    /// Whether anybody else has the keyboard for themselves. See [`Desk::is_taken`].
    fn is_listened(&self) -> Result<bool> {
        let Some(keyboard) = self.keyboard else {
            return Ok(false);
        };
        // If we ask in the way of the core protocol, our own guard is somebody else.
        let (w, mode, owner) = (self.unseen, GrabMode::ASYNC, GrabOwner::NO_OWNER);
        let c = &self.conn;
        let ask =
            c.xinput_xi_grab_device(w, CURRENT_TIME, NONE, keyboard, mode, mode, owner, &[0])?;
        Ok(ask.reply()?.status == GrabStatus::ALREADY_GRABBED)
    }

    /// Whether it is the model's doing if something has the keyboard for itself.
    fn opens(&self) -> bool {
        let Some(did) = self.did.filter(|d| d.at.elapsed() < OPENS) else {
            return false;
        };
        // If the user has done something as well, it may be theirs.
        let whose = self.hit.or(self.front).map(|p| self.program(p.window));
        let its = |w: &Window| Some(self.program(*w)) == whose;
        self.stirs.is_none_or(|t| t < did.at) || self.menus.iter().any(its)
    }

    /// Whether what the model has done may still open one, if that takes no longer than this.
    fn may_open(&self, most: Duration) -> bool {
        match self.shield.taken {
            None => (self.did).is_some_and(|d| d.at.elapsed() < d.most.min(most)),
            Some(t) => self.shield.has_it && !self.shield.sure && t.elapsed() < COMES,
        }
    }

    /// Has the shield up for as long as a menu of the model's has the keyboard.
    pub fn see_to_menus(&mut self) -> Result<()> {
        if !self.shield.up && !self.opens() {
            return Ok(());
        }
        let has_it = self.is_listened()?;
        if !self.shield.up {
            if !has_it {
                return Ok(());
            }
            self.raise()?;
        }
        if has_it && self.shield.taken.is_none() {
            tracing::debug!("something has taken the keyboard for itself");
            self.shield.taken = Some(Instant::now());
        }
        self.shield.has_it = has_it;
        self.shield.sure |= !self.menus.is_empty();
        if self.shield.first().is_some() {
            // That has to go to the right window.
            if self.loose && !self.may_open(MENU) {
                self.close_menus()?;
                self.lower()?;
            }
        } else if self.holds.is_empty()
            && !self.may_open(Duration::MAX)
            && !(has_it && self.shield.sure)
        {
            if has_it {
                // Whatever it is, it is no menu.
                self.did = None;
            }
            self.lower()?;
        }
        Ok(())
    }

    /// What the user types from now on waits.
    pub fn raise(&mut self) -> Result<()> {
        if self.shield.up {
            return Ok(());
        }
        self.shield = Shield {
            up: true,
            keyboards: self.theirs()?,
            ..Shield::default()
        };
        self.listen_to_devices()?;
        let mut asked = Vec::new();
        for (d, _) in &self.shield.keyboards {
            asked.push((*d, self.conn.xinput_query_device_state(*d as u8)?));
        }
        let from = self.slow_down()?;
        let (mut before, mut known) = (Vec::new(), Vec::new());
        for (keyboard, now) in asked {
            known.push((keyboard, now.sequence_number()));
            for class in now.reply().map(|now| now.classes).unwrap_or_default() {
                let InputStateData::Key(k) = class.data else {
                    continue;
                };
                let is_down = |key: &Keycode| k.keys[usize::from(key / 8)] >> (key % 8) & 1 != 0;
                before.extend((0..=Keycode::MAX).filter(is_down).map(|key| Stroke {
                    keyboard,
                    key,
                    down: true,
                    number: 0,
                }));
            }
        }
        self.conn.sync()?;
        self.hear()?;
        // Some of what they typed in the meantime still went where it always goes.
        let all = std::mem::take(&mut self.shield.typed);
        let (went, typed): (Vec<_>, _) = all.into_iter().partition(|s| s.number < from);
        // The server has told of the older ones already.
        let new = |s: &Stroke| known.iter().any(|k| k.0 == s.keyboard && k.1 <= s.number);
        before.extend(went.into_iter().filter(new));
        (self.shield.typed, self.shield.from) = (typed, from);
        self.shield.before = self.modifiers_of(held(&before))?;
        Ok(())
    }

    /// The user's keyboards, and for how long a key has to be held if they ever need that. From
    /// now on the server puts them back by itself if we die.
    fn theirs(&self) -> Result<Vec<(DeviceId, u16)>> {
        let c = &self.conn;
        let all = c.xinput_xi_query_device(ALL)?.reply()?.infos;
        let theirs = |d: &&XIDeviceInfo| {
            d.type_ == DeviceType::SLAVE_KEYBOARD
                && Some(d.attachment) == self.keyboard
                && !self.injected.contains(&d.deviceid)
        };
        let ids = all.iter().filter(theirs).map(|d| d.deviceid);
        let mut asked = Vec::new();
        for d in ids.filter(|d| u8::try_from(*d).is_ok()) {
            asked.push((d, c.xkb_get_controls(d)?));
        }
        let (slow, off) = (BoolCtrl::SLOW_KEYS, BoolCtrl::from(0u32));
        let mut out = Vec::new();
        for (keyboard, controls) in asked {
            // One may be gone by now, and those who need it have it on already.
            let Ok(now) = controls.reply() else {
                continue;
            };
            if u32::from(now.enabled_controls) & u32::from(slow) == 0 {
                out.push((keyboard, now.slow_keys_delay.max(1)));
            }
        }
        // The shared keyboard has what the last one had that was used.
        let mut asked = Vec::new();
        for d in out.iter().map(|k| k.0).chain([SHARED_KEYBOARD]) {
            let flag = PerClientFlag::AUTO_RESET_CONTROLS;
            asked.push(c.xkb_per_client_flags(d, flag, flag, slow, slow, off)?);
        }
        for r in asked {
            r.reply()?;
        }
        Ok(out)
    }

    /// Shift and the like, as those that were down before anything was typed.
    fn modifiers_of(&self, all: Vec<Stroke>) -> Result<Vec<Stroke>> {
        let mut out = Vec::new();
        for s in all {
            if self.is_modifier(s.key)? {
                out.push(Stroke { number: 0, ..s });
            }
        }
        Ok(out)
    }

    /// Has the server keep what they type, from the request on that this tells.
    fn slow_down(&self) -> Result<SequenceNumber> {
        for (d, _) in &self.shield.keyboards {
            self.slow(*d, HELD, true)?;
        }
        self.pass_the_keyboard()
    }

    /// From now on a keyboard's keys count only if they are held for so long, or no longer.
    fn slow(&self, keyboard: DeviceId, held: u16, on: bool) -> Result<SequenceNumber> {
        let (m, v) = (ModMask::from(0u16), VMod::from(0u16));
        let (a, b) = (AXOption::from(0u16), BoolCtrl::from(0u32));
        let slow = BoolCtrl::SLOW_KEYS;
        let what = Control::from(u32::from(slow));
        let now = if on { slow } else { b };
        // Everything but these two stays as it is.
        let sent = self.conn.xkb_set_controls(
            keyboard, m, m, m, m, v, v, v, v, 1, 0, a, slow, now, what, 1, 1, held, 1, 1, 1, 1, 1,
            0, 1, b, b, a, a, &[0; 32],
        )?;
        Ok(sent.sequence_number())
    }

    /// The shared keyboard has a look at how one is set when it is that one's turn. So this makes
    /// it another one's.
    fn pass_the_keyboard(&self) -> Result<SequenceNumber> {
        self.fake(KEY_RELEASE_EVENT, self.nobodys(), (0, 0))
    }

    /// Presses a key of the user's keyboard, or lets go of it, as if they did.
    fn stroke(&self, keyboard: DeviceId, key: Keycode, down: bool) -> Result<Stroke> {
        let kind = match down {
            true => DEVICE_KEY_PRESS_EVENT,
            false => DEVICE_KEY_RELEASE_EVENT,
        };
        let kind = self.xinput + kind;
        let sent =
            self.conn
                .xtest_fake_input(kind, key, CURRENT_TIME, NONE, 0, 0, keyboard as u8)?;
        Ok(Stroke {
            keyboard,
            key,
            down,
            number: sent.sequence_number(),
        })
    }

    /// The user's keyboards are as before, and what waits goes to the window that has the
    /// keyboard.
    pub fn lower(&mut self) -> Result<()> {
        if !self.shield.up {
            return Ok(());
        }
        while !self.shield.keyboards.is_empty() && !self.try_lower()? {}
        self.shield = Shield::default();
        self.listen_to_devices()
    }

    /// False if they have typed something else in the meantime, which waits now.
    fn try_lower(&mut self) -> Result<bool> {
        self.hear()?;
        let typed = std::mem::take(&mut self.shield.typed);
        let before = std::mem::take(&mut self.shield.before);
        let all = Vec::from_iter(before.iter().chain(&typed).copied());
        let (goes, holds) = (wanted(&all), held(&all));
        let again = held(&goes);
        // The server listens to them between any two of our requests. So their next key must not
        // find the way free until the first of those that wait is about to go there, or it would
        // be in front of them.
        let used = |d: DeviceId| typed.iter().any(|s| s.keyboard == d);
        self.shield.keyboards.sort_by_key(|k| used(k.0));
        let mut ours = Vec::new();
        // Even if they have only let go of a key, the shared keyboard is as theirs was then. Else
        // it is still ours, and programs do not like it to change hands.
        let mut passed = 0;
        if !typed.is_empty() {
            for s in &again {
                // One that is down does not go down.
                ours.push(self.stroke(s.keyboard, s.key, false)?);
            }
            for (d, _) in self.shield.keyboards.iter().filter(|k| used(k.0)) {
                // The server waits for the last key that went down, and would press it when its
                // time has come, even after this. It forgets that one for another.
                for down in [true, false] {
                    self.stroke(*d, self.nobodys(), down)?;
                }
            }
            passed = self.pass_the_keyboard()?;
        }
        let mut free = Vec::new();
        for (d, held) in &self.shield.keyboards {
            free.push((*d, self.slow(*d, *held, false)?));
        }
        for s in &goes {
            ours.push(self.stroke(s.keyboard, s.key, s.down)?);
        }
        self.conn.sync()?;
        self.hear()?;
        let mut late = without(std::mem::take(&mut self.shield.typed), &ours);
        let waits = |s: &Stroke| free.iter().any(|f| f.0 == s.keyboard && s.number < f.1);
        if late.iter().any(|s| waits(s) && s.number >= passed) {
            // That has made the shared keyboard like theirs was, and nobody got any of this.
            tracing::debug!("the user was quicker, once more");
            let from = self.slow_down()?;
            self.conn.sync()?;
            self.hear()?;
            let more = std::mem::take(&mut self.shield.typed);
            self.shield.typed = typed.into_iter().chain(late).chain(more).collect();
            (self.shield.before, self.shield.from) = (before, from);
            return Ok(false);
        }
        if !goes.is_empty() {
            tracing::debug!("{} strokes go where they belong", goes.len());
        }
        for h in &again {
            // By now they may have let go of one that we have pressed only after that.
            let up = |s: &Stroke| (s.keyboard, s.key, s.down) == (h.keyboard, h.key, false);
            if late.iter().any(up) {
                self.stroke(h.keyboard, h.key, false)?;
            }
        }
        late.retain(waits);
        if !late.iter().any(|s| s.down) {
            return Ok(true);
        }
        tracing::debug!("the user was quicker");
        self.shield.from = self.slow_down()?;
        (self.shield.before, self.shield.typed) = (self.modifiers_of(holds)?, late);
        Ok(false)
    }

    /// Closes the menu that has the keyboard, and those that it came from.
    pub fn close_menus(&mut self) -> Result<()> {
        for _ in 0..DEEP {
            if !self.shield.sure || !self.is_listened()? {
                break;
            }
            self.hear()?;
            let (many, esc) = (self.menus.len(), self.find("escape")?);
            self.write(&[(esc, true), (esc, false)])?;
            let start = Instant::now();
            while start.elapsed() < CLOSES && self.is_listened()? && self.menus.len() >= many {
                sleep(Duration::from_millis(1));
                self.hear()?;
                self.count_menus();
            }
            tracing::trace!("Esc took {:?}, {many} menus", start.elapsed());
        }
        Ok(())
    }

    /// The user wants their keyboard back. A menu that is about to come up would take it again.
    pub fn close_late_menus(&mut self) -> Result<()> {
        while self.shield.up && self.shield.first().is_some() && self.may_open(MENU) {
            sleep(Duration::from_millis(1));
            self.menu()?;
        }
        match self.shield.up {
            true => self.close_menus(),
            false => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stroke(key: Keycode, down: bool) -> Stroke {
        Stroke {
            keyboard: 9,
            key,
            down,
            number: 0,
        }
    }

    #[test]
    fn types_only_what_went_down() {
        let new = |key, down| Stroke {
            number: 5,
            ..stroke(key, down)
        };
        // Shift was down before, so nobody needs it if there is nothing else.
        assert_eq!(wanted(&[stroke(50, true), new(50, false)]), []);
        let all = [
            stroke(50, true),
            new(24, false),
            new(26, true),
            new(50, false),
        ];
        assert_eq!(wanted(&all), [all[0], all[2], all[3]]);
    }

    #[test]
    fn tells_what_the_user_still_holds() {
        let all = [
            stroke(50, true),
            stroke(38, true),
            stroke(38, false),
            stroke(39, true),
        ];
        assert_eq!(held(&all), [stroke(50, true), stroke(39, true)]);
        // What we have pressed for them looks as if they did.
        let ours = [stroke(39, false), stroke(39, true)];
        let heard = vec![stroke(39, false), stroke(39, false), stroke(39, true)];
        assert_eq!(without(heard, &ours), [stroke(39, false)]);
        assert_eq!(without(ours.to_vec(), &ours), []);
    }
}
