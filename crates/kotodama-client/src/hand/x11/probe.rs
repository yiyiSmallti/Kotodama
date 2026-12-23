//! What the user does with keyboard and mouse, asked of their own devices.
//!
//! What programs inject, we among them, comes from other ones. A user far away, whose input a
//! program injects as well, is seen only there.

use anyhow::{ensure, Context, Result};
use x11rb::connection::Connection;
use x11rb::protocol::xinput::{
    ConnectionExt as _, DeviceType, EventMask, InputStateData, RawKeyPressEvent, XIEventMask,
};
use x11rb::protocol::xkb::ConnectionExt as _;
use x11rb::protocol::xproto::{ConnectionExt as _, KeyButMask, Keycode, Window};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

use super::keys::{is_chord, is_end, is_letter, named, Keys, Set};
use super::{is_xtest, ALL, SHARED_KEYBOARD};
use crate::takeover::{Held, InputProbe, InputSample};

pub struct Probe {
    conn: RustConnection,
    root: Window,
    /// The user's keyboards and mice. They come and go.
    devices: Option<Vec<u8>>,
    /// The keys that have gone down there. While they are kept from a menu of the model's, see
    /// [`super::shield`], the server itself does not say so.
    down: Vec<(u8, Keycode)>,
    kinds: Option<Kinds>,
    theirs: Held,
}

/// Which keys are which.
struct Kinds {
    escape: Set,
    letters: Set,
    ends: Set,
    chords: Set,
}

impl Kinds {
    fn held(&self, keys: &Set, button: bool) -> Held {
        let any = |of: &Set| keys.iter().zip(of).any(|(a, b)| a & b != 0);
        Held {
            escape: any(&self.escape),
            key: any(&[0xff; 32]),
            letter: any(&self.letters),
            end: any(&self.ends),
            chord: any(&self.chords),
            button,
        }
    }
}

impl Probe {
    pub fn open() -> Result<Self> {
        let (conn, screen) = x11rb::connect(None).context("connecting to the X server")?;
        let root = conn.setup().roots[screen].root;
        conn.xkb_use_extension(1, 0)?.reply()?;
        // Raw events come even while a program has grabbed the devices, from 2.1 on.
        let v = conn.xinput_xi_query_version(2, 2)?.reply()?;
        ensure!(
            (v.major_version, v.minor_version) >= (2, 1),
            "the X server is too old"
        );
        let what = [
            XIEventMask::RAW_KEY_PRESS,
            XIEventMask::RAW_KEY_RELEASE,
            XIEventMask::RAW_BUTTON_PRESS,
            XIEventMask::RAW_BUTTON_RELEASE,
            XIEventMask::HIERARCHY,
        ];
        let mask = what.iter().fold(0, |m, e| m | u32::from(*e));
        let events = EventMask {
            deviceid: ALL,
            mask: vec![mask.into()],
        };
        conn.xinput_xi_select_events(root, &[events])?.check()?;
        Ok(Self {
            conn,
            root,
            devices: None,
            down: Vec::new(),
            kinds: None,
            theirs: Held::default(),
        })
    }

    fn kinds(&mut self) -> Result<&Kinds> {
        if self.kinds.is_none() {
            let keys = Keys::read(&self.conn, SHARED_KEYBOARD)?;
            self.kinds = Some(Kinds {
                escape: keys.all(|k| Some(k) == named("escape")),
                letters: keys.all(is_letter),
                ends: keys.all(is_end),
                chords: keys.all(is_chord),
            });
        }
        Ok(self.kinds.as_ref().expect("just loaded"))
    }

    fn meet_devices(&mut self) -> Result<()> {
        if self.devices.is_none() {
            let all = self.conn.xinput_xi_query_device(ALL)?.reply()?.infos;
            // The shared cursor and keyboard are none of their own.
            let theirs = all
                .iter()
                .filter(|d| u16::from(d.type_) > u16::from(DeviceType::MASTER_KEYBOARD));
            let theirs = theirs.filter(|d| !is_xtest(d));
            let ids = theirs.filter_map(|d| u8::try_from(d.deviceid).ok());
            self.devices = Some(ids.collect());
        }
        Ok(())
    }

    /// What is down on the user's devices.
    fn ask(&mut self) -> Result<Held> {
        self.meet_devices()?;
        let mut asked = Vec::new();
        for id in self.devices.iter().flatten() {
            asked.push(self.conn.xinput_query_device_state(*id)?);
        }
        let (mut keys, mut button) = (Set::default(), false);
        for (_, key) in &self.down {
            keys[usize::from(key / 8)] |= 1 << (key % 8);
        }
        for r in asked {
            // One may be gone by now.
            for class in r.reply().map(|r| r.classes).unwrap_or_default() {
                match class.data {
                    InputStateData::Key(k) => {
                        keys.iter_mut().zip(k.keys).for_each(|(a, b)| *a |= b);
                    }
                    InputStateData::Button(b) => button |= b.buttons[0] & 0b1110 != 0,
                    _ => {}
                }
            }
        }
        Ok(self.kinds()?.held(&keys, button))
    }

    /// One of the user's keys has gone down or up.
    fn goes(&mut self, e: &RawKeyPressEvent, down: bool) {
        let (Ok(id), Ok(key)) = (u8::try_from(e.deviceid), Keycode::try_from(e.detail)) else {
            return;
        };
        self.down.retain(|k| *k != (id, key));
        let theirs = self.devices.as_ref().is_some_and(|d| d.contains(&id));
        if down && theirs {
            self.down.push((id, key));
        }
    }

    fn look(&mut self) -> Result<InputSample> {
        let at = self.conn.query_pointer(self.root)?;
        let keys = self.conn.query_keymap()?;
        let (at, keys) = (at.reply()?, keys.reply()?.keys);
        self.meet_devices()?;
        let mut stirred = self.theirs != Held::default();
        while let Some(event) = self.conn.poll_for_event()? {
            stirred = true;
            match event {
                Event::MappingNotify(_) => self.kinds = None,
                Event::XinputHierarchy(_) => (self.devices, self.down) = (None, Vec::new()),
                Event::XinputRawKeyPress(e) => self.goes(&e, true),
                Event::XinputRawKeyRelease(e) => self.goes(&e, false),
                _ => {}
            }
        }
        if stirred {
            self.theirs = self.ask()?;
        }
        let any = KeyButMask::BUTTON1 | KeyButMask::BUTTON2 | KeyButMask::BUTTON3;
        let button = u16::from(at.mask) & u16::from(any) != 0;
        Ok(InputSample {
            cursor: (at.root_x.into(), at.root_y.into()),
            any: self.kinds()?.held(&keys, button),
            theirs: self.theirs,
        })
    }
}

impl InputProbe for Probe {
    fn sample(&mut self) -> Option<InputSample> {
        self.look().ok()
    }
}
