//! What the user presses in the very moment in which the cursor is with us.
//!
//! It goes to the model's window. The moment is a short one, but window managers stop the cursor
//! at a click, to have a look, and some of them take their time. And browsers hold on to the mouse
//! from when they hear of a click until they are through with it. What the user presses by then is
//! theirs, wherever the cursor is.
//!
//! So we let go of the button for the user, and press it again once the cursor is back with them
//! and nobody holds on to it. They have their finger on it all the while and notice nothing:
//! whatever they click or begin to drag is where they are.

use std::thread::sleep;
use std::time::{Duration, Instant};

use anyhow::{ensure, Result};
use x11rb::connection::SequenceNumber;
use x11rb::protocol::xinput::{
    ConnectionExt as _, DeviceClassData, DeviceId, DeviceType, EventMask, RawButtonPressEvent,
    XIDeviceInfo, XIEventMask, DEVICE_BUTTON_PRESS_EVENT, DEVICE_BUTTON_RELEASE_EVENT,
};
use x11rb::protocol::xproto::{
    ConnectionExt as _, EventMask as CoreEvents, GrabMode, GrabStatus, MOTION_NOTIFY_EVENT,
};
use x11rb::protocol::xtest::ConnectionExt as _;
use x11rb::wrapper::ConnectionExt as _;
use x11rb::{CURRENT_TIME, NONE};

use super::{off, plus, Desk, Seat, Way, ALL, BUSY, LOOKS, RELATIVE, SLOW};

/// A program is through with a click by then, if it cannot tell us.
const CLICKS: Duration = Duration::from_millis(5);
/// If it still holds on to the mouse by then, it does not wait for us.
const SURELY: Duration = Duration::from_millis(50);
/// We wait no longer than this for one that can, if the user presses nothing.
const SOON: Duration = Duration::from_millis(15);
/// A click of theirs that is over for longer than this comes too late.
const FRESH: Duration = Duration::from_millis(300);

/// The time for which the cursor is with us, in the numbers that the server gives to what we ask
/// of it. What it tells us bears the number of the last one that it has come to.
pub struct Away {
    /// At this one, no button was down.
    clear: SequenceNumber,
    /// This one took the cursor away,
    out: SequenceNumber,
    /// and this one back.
    back: SequenceNumber,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum When {
    /// We were too late: it is down in their window, and ours has not counted.
    Before,
    There,
    /// The cursor was back already.
    After,
}

/// A button of the user's that has gone down in the meantime.
pub struct Stray {
    mouse: DeviceId,
    button: u8,
    when: When,
    number: SequenceNumber,
    at: Instant,
    /// What has become of it: down (true) and up again.
    log: Vec<bool>,
    /// So often it went up because of us, and whether we have touched it at all.
    ours: usize,
    touched: bool,
}

impl Stray {
    fn holds(&self) -> bool {
        self.log.last() == Some(&true)
    }

    /// Whether the user had let go of it by the time it was last pressed.
    fn over(&self) -> bool {
        let last = self.log.iter().rposition(|d| *d).unwrap_or(0);
        self.log[..last].iter().filter(|d| !**d).count() > self.ours
    }
}

impl Desk {
    /// Whether we want to hear of the user's buttons.
    pub fn watch_buttons(&mut self, on: bool) -> Result<()> {
        if self.mouse.is_some() && self.sees != on {
            let what = match on {
                true => XIEventMask::RAW_BUTTON_PRESS | XIEventMask::RAW_BUTTON_RELEASE,
                false => XIEventMask::from(0u32),
            };
            let events = EventMask {
                deviceid: ALL,
                mask: vec![what],
            };
            self.conn.xinput_xi_select_events(self.root, &[events])?;
            self.sees = on;
        }
        Ok(())
    }

    /// Whether the user holds a button, and the number of that question. Their mouse knows before
    /// the shared one, which may stand still.
    pub fn is_pressed(&self) -> Result<(bool, SequenceNumber)> {
        if self.mouse.is_none() {
            return Ok((false, 0));
        }
        let ask = self.conn.xinput_xi_query_device(ALL)?;
        let number = ask.sequence_number();
        let theirs = |d: &&XIDeviceInfo| {
            d.type_ == DeviceType::SLAVE_POINTER && !self.injected.contains(&d.deviceid)
        };
        let all = ask.reply()?.infos;
        let down = all.iter().filter(theirs).flat_map(|d| &d.classes).any(|c| {
            // Wheels are buttons, too.
            matches!(&c.data, DeviceClassData::Button(b)
                if b.state.first().is_some_and(|s| s & 0b1110 != 0))
        });
        Ok((down, number))
    }

    /// The cursor is about to come to us.
    pub fn set_out(&mut self) -> Result<()> {
        self.watch_buttons(true)?;
        let shared = self.holding()?;
        let (theirs, clear) = self.is_pressed()?;
        ensure!(!shared && !theirs, BUSY);
        self.stray = None;
        self.away = Some(Away {
            clear,
            out: SequenceNumber::MAX,
            back: SequenceNumber::MAX,
        });
        Ok(())
    }

    /// Moves nothing. What we ask for next has the number after this.
    fn mark(&self) -> Result<SequenceNumber> {
        self.fake(MOTION_NOTIFY_EVENT, RELATIVE, (0, 0))
    }

    /// It comes next.
    pub fn leave(&mut self) -> Result<()> {
        if self
            .away
            .as_ref()
            .is_some_and(|a| a.out == SequenceNumber::MAX)
        {
            let next = self.mark()? + 1;
            self.away.iter_mut().for_each(|a| a.out = next);
        }
        Ok(())
    }

    /// It goes back next.
    pub fn turn_back(&mut self) -> Result<()> {
        let next = self.mark()? + 1;
        self.away.iter_mut().for_each(|a| a.back = next);
        Ok(())
    }

    pub fn hear_button(&mut self, e: &RawButtonPressEvent, down: bool, number: SequenceNumber) {
        let (Ok(button @ 1..=3), Some(away)) = (u8::try_from(e.detail), &self.away) else {
            return;
        };
        let ours = self.injected.contains(&e.sourceid);
        // Every mouse passes it on to the shared one, which may have to wait before it comes to it.
        let shared = e.deviceid != e.sourceid;
        if ours && shared && !down {
            // While another mouse holds a button, it does not go up.
            let holds = self.stray.as_ref().is_some_and(Stray::holds);
            self.up = Some(!holds);
        }
        if ours || shared || number < away.clear {
            return;
        }
        let same = |s: &&mut Stray| (s.mouse, s.button) == (e.deviceid, button);
        match self.stray.as_mut().filter(same) {
            Some(s) if !down || s.holds() || s.touched => s.log.push(down),
            _ if down => {
                self.stray = Some(Stray {
                    mouse: e.deviceid,
                    button,
                    when: match () {
                        _ if number < away.out => When::Before,
                        _ if number < away.back => When::There,
                        _ => When::After,
                    },
                    number,
                    at: Instant::now(),
                    log: vec![true],
                    ours: 0,
                    touched: false,
                });
            }
            _ => {}
        }
    }

    /// Presses their button, or lets go of it, as if they did.
    fn for_them(&mut self, down: bool) -> Result<()> {
        let Some(s) = &mut self.stray else {
            return Ok(());
        };
        s.ours += usize::from(!down);
        s.touched = true;
        let kind = match down {
            true => DEVICE_BUTTON_PRESS_EVENT,
            false => DEVICE_BUTTON_RELEASE_EVENT,
        };
        let (kind, mouse) = (self.xinput + kind, s.mouse as u8);
        self.conn
            .xtest_fake_input(kind, s.button, CURRENT_TIME, NONE, 0, 0, mouse)?;
        self.conn.sync()?;
        self.hear()?;
        Ok(())
    }

    /// Waits until the server is through with a click of ours, whose button has just gone up. A
    /// window manager may stop it at the press, to have a look, and the rest goes to wherever the
    /// cursor is by the time it goes on. Tells how far that has moved the cursor.
    pub fn finish(&mut self, button: u8) -> Result<Way> {
        let (start, mut way) = (Instant::now(), (0, 0));
        while self.is_down(button)? && start.elapsed() < LOOKS {
            self.hear()?;
            match self.stray.as_ref().map(|s| s.when) {
                // They hold it, so that is no click yet.
                Some(When::There) if self.up == Some(false) => {
                    let at = self.settled()?;
                    let step = if at.0 > 0 { -1 } else { 1 };
                    let steps = self.feel(at, (step, 0))?;
                    (way, self.put) = (plus(way, steps), plus(self.put, steps));
                    self.for_them(false)?;
                }
                Some(When::Before) => break,
                // They have pressed it after ours.
                _ if self.up == Some(true) => break,
                _ => sleep(Duration::from_micros(100)),
            }
        }
        tracing::trace!("the click took {:?}", start.elapsed());
        Ok(way)
    }

    /// Whether a button of the shared mouse is down.
    fn is_down(&self, button: u8) -> Result<bool> {
        let Some(mouse) = self.mouse else {
            return Ok(false);
        };
        let now = self.conn.xinput_xi_query_pointer(self.root, mouse)?;
        let buttons = now.reply()?.buttons;
        Ok(buttons.first().is_some_and(|b| b & 1 << button != 0))
    }

    /// Whether they were quicker than us, and what we did has not counted.
    pub fn is_beaten(&mut self) -> Result<bool> {
        self.at()?;
        self.hear()?;
        let is = |s: &Stray| s.when == When::Before;
        Ok(self.stray.as_ref().is_some_and(is))
    }

    /// Whether anybody holds on to the shared mouse, and the number of that question. We ask for it
    /// with a window that is not on the screen: we would not get it either way, and the server
    /// tells us why.
    pub fn is_taken(&self) -> Result<(bool, SequenceNumber)> {
        let (w, mode) = (self.unseen, GrabMode::ASYNC);
        let none = CoreEvents::NO_EVENT;
        let ask = self
            .conn
            .grab_pointer(false, w, none, mode, mode, NONE, NONE, CURRENT_TIME)?;
        let number = ask.sequence_number();
        Ok((ask.reply()?.status == GrabStatus::ALREADY_GRABBED, number))
    }

    /// The cursor is back. What the user has pressed elsewhere they press here.
    pub fn press_again(&mut self) -> Result<()> {
        let clicked = std::mem::take(&mut self.clicked);
        let r = match self.sees {
            true => self.try_press_again(clicked),
            false => Ok(()),
        };
        (self.away, self.stray) = (None, None);
        r
    }

    fn try_press_again(&mut self, clicked: bool) -> Result<()> {
        self.at()?;
        self.hear()?;
        let there = self.stray.as_ref().filter(|s| s.when == When::There);
        let (there, holds) = (there.is_some(), there.is_some_and(Stray::holds));
        if holds {
            self.for_them(false)?;
        }
        // Whoever has got that, or our click.
        let whom = match clicked {
            true => self.hit,
            false if there => self.under(self.put)?,
            false => None,
        };
        let answers = self.question(whom)?;
        let (start, mut poked) = (Instant::now(), false);
        let again = loop {
            self.hear()?;
            let time = start.elapsed();
            let through = match answers {
                true => self.answered == self.asked,
                false => !clicked && !there || time > CLICKS,
            };
            let (taken, asked) = self.is_taken()?;
            self.hear()?;
            match &self.stray {
                None if through || time > SOON => break false,
                Some(s) if s.when == When::There && (through && !taken || time > SLOW) => {
                    break s.touched || s.at.elapsed() < FRESH;
                }
                Some(s)
                    if s.when == When::There && through && !poked && (answers || time > SURELY) =>
                {
                    // Nothing is down, and yet somebody holds on to it. It may be a menu. Or it is
                    // a browser that has taken this press for a part of our click, has let go too
                    // early, and waits in vain. Both are done with it after another one.
                    self.for_them(true)?;
                    self.for_them(false)?;
                    poked = true;
                }
                // Whoever has got it holds on to it for as long as it is down. If nobody does, it
                // was the model's window, and that is through with it.
                Some(s)
                    if s.when == When::After && s.number < asked && (through || time > SLOW) =>
                {
                    break !taken && s.holds();
                }
                _ => sleep(Duration::from_micros(200)),
            }
        };
        if again {
            tracing::debug!(
                "the user presses once more after {:?}: {:?}",
                start.elapsed(),
                self.stray.as_ref().map(|s| (s.when, s.button, &s.log))
            );
            if self.stray.as_ref().is_some_and(Stray::holds) {
                self.for_them(false)?;
            }
            self.for_them(true)?;
            if self.stray.as_ref().is_some_and(Stray::over) {
                self.for_them(false)?;
            }
        }
        Ok(())
    }

    /// Whether they have put the cursor there themselves, see [`Seat::placed`]. A button of such a
    /// device is not enough for that. If so, what they pressed was meant for that place.
    pub fn is_placed(&mut self, now: Way) -> bool {
        let is = self.placed && off(self.put, now);
        if is {
            (self.away, self.stray) = (None, None);
        }
        is
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn knows_when_the_user_lets_go() {
        let stray = |log: &[bool], ours| Stray {
            mouse: 9,
            button: 1,
            when: When::There,
            number: 0,
            at: Instant::now(),
            log: log.to_vec(),
            ours,
            touched: true,
        };
        // They hold it all the time.
        let s = stray(&[true, false, true], 1);
        assert!(s.holds() && !s.over());
        // They let go before we pressed it again, so nobody else will,
        let s = stray(&[true, false, false, true], 1);
        assert!(s.holds() && s.over());
        let s = stray(&[true, false, true], 0);
        assert!(s.holds() && s.over());
        // or after it.
        let s = stray(&[true, false, true, false], 1);
        assert!(!s.holds() && !s.over());
    }
}
