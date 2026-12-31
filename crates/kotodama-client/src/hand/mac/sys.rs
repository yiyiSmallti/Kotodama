//! What the bindings leave out: which program has the keyboard, and giving it to a window.
//!
//! macOS has no public way to do the latter without bringing the window to the front. This one is
//! what window managers use. Where it is gone, the window comes to the front.

use std::ffi::{c_void, CStr};
use std::mem::transmute;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::OnceLock;
use std::thread::sleep;
use std::time::Duration;

use objc2_core_foundation::{
    CFArray, CFBoolean, CFDictionary, CFPreferencesAppSynchronize, CFPreferencesCopyAppValue,
    CFRetained, CFString, CFType,
};

/// The other number of a program.
#[repr(C)]
#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Serial {
    high: u32,
    low: u32,
}

/// Part of another program, as screen readers see it.
pub(super) type Part = CFType;

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C-unwind" {
    fn GetFrontProcess(to: *mut Serial) -> i16;
    fn GetProcessPID(of: *const Serial, to: *mut i32) -> i32;
    fn GetProcessForPID(pid: i32, to: *mut Serial) -> i32;

    fn AXIsProcessTrustedWithOptions(options: Option<&CFDictionary>) -> u8;
    fn AXUIElementCreateApplication(pid: i32) -> Option<NonNull<Part>>;
    fn AXUIElementCreateSystemWide() -> Option<NonNull<Part>>;
    pub(super) fn AXUIElementGetPid(of: &Part, to: *mut i32) -> i32;
    pub(super) fn AXUIElementSetMessagingTimeout(of: &Part, seconds: f32) -> i32;
    fn AXUIElementCopyAttributeValue(
        of: &Part,
        name: &CFString,
        to: *mut Option<NonNull<CFType>>,
    ) -> i32;
    pub(super) fn AXUIElementSetAttributeValue(of: &Part, name: &CFString, value: &CFType) -> i32;
    fn AXUIElementPerformAction(on: &Part, name: &CFString) -> i32;
    pub(super) fn _AXUIElementGetWindow(of: &Part, to: *mut u32) -> i32;
}

#[link(name = "Carbon", kind = "framework")]
unsafe extern "C-unwind" {
    fn IsSecureEventInputEnabled() -> u8;
}

/// Whether the user lets us press keys. If not, the system tells them where they can, once.
pub fn trusted() -> bool {
    static ASKED: AtomicBool = AtomicBool::new(false);
    let ask = CFBoolean::new(!ASKED.swap(true, SeqCst));
    let name = CFString::from_static_str("AXTrustedCheckOptionPrompt");
    let options = CFDictionary::from_slices(&[&*name], &[ask]);
    unsafe { AXIsProcessTrustedWithOptions(Some(options.as_opaque())) != 0 }
}

/// Whether a window can have the keyboard without coming to the front.
pub fn discreet() -> bool {
    sky().is_some()
}

/// Other programs may hang. We do not wait for them.
pub fn be_impatient() {
    if let Some(all) = unsafe { AXUIElementCreateSystemWide() } {
        let all = unsafe { CFRetained::from_raw(all) };
        unsafe { AXUIElementSetMessagingTimeout(&all, 0.1) };
    }
}

/// Somebody types a password. Then nobody else hears of it.
pub fn secret() -> bool {
    unsafe { IsSecureEventInputEnabled() != 0 }
}

/// The user has chosen an input method, which makes words of the letters that are typed. The
/// system tells that only on the main thread, but it writes it down.
pub fn composes() -> bool {
    type Source = CFDictionary<CFString, CFType>;
    let name = CFString::from_static_str;
    let of = name("com.apple.HIToolbox");
    CFPreferencesAppSynchronize(&of);
    let chosen = CFPreferencesCopyAppValue(&name("AppleSelectedInputSources"), &of);
    let Some(all) = chosen.and_then(|v| v.downcast::<CFArray>().ok()) else {
        return false;
    };
    let all: CFRetained<CFArray<CFType>> = unsafe { CFRetained::cast_unchecked(all) };
    all.iter().any(|source| {
        let Ok(source) = source.downcast::<CFDictionary>() else {
            return false;
        };
        let source: CFRetained<Source> = unsafe { CFRetained::cast_unchecked(source) };
        let kind = source.get(&name("InputSourceKind"));
        let kind = kind.and_then(|k| k.downcast::<CFString>().ok());
        kind.is_some_and(|k| ["Input Mode", "Keyboard Input Method"].contains(&&*k.to_string()))
    })
}

/// The program in front.
pub fn front() -> Option<i32> {
    let (mut serial, mut pid) = (Serial::default(), 0);
    let ok = unsafe { GetFrontProcess(&mut serial) == 0 && GetProcessPID(&serial, &mut pid) == 0 };
    ok.then_some(pid)
}

pub(super) fn program(pid: i32) -> Option<CFRetained<Part>> {
    let p = unsafe { AXUIElementCreateApplication(pid) }?;
    Some(unsafe { CFRetained::from_raw(p) })
}

pub(super) fn get(of: &Part, name: &'static str) -> Option<CFRetained<CFType>> {
    let mut v = None;
    let name = CFString::from_static_str(name);
    let r = unsafe { AXUIElementCopyAttributeValue(of, &name, &mut v) };
    let v = v.filter(|_| r == 0)?;
    Some(unsafe { CFRetained::from_raw(v) })
}

/// The program in front and, if it tells, whoever has the element with the keyboard: a panel can
/// have it while a different program is in front.
pub fn keyboard() -> Option<(u32, Option<u32>)> {
    let all = unsafe { CFRetained::from_raw(AXUIElementCreateSystemWide()?) };
    let owner = |name| {
        let part = get(&all, name)?;
        let mut pid = 0;
        let ok = unsafe { AXUIElementGetPid(&part, &mut pid) } == 0;
        (ok && pid > 0).then_some(pid as u32)
    };
    let app = owner("AXFocusedApplication").or_else(|| front()?.try_into().ok())?;
    Some((app, owner("AXFocusedUIElement")))
}

/// Only query the current foreground control. Do not ask for permission,
/// read its value/title, traverse siblings, or expose app-specific strings.
pub(crate) fn focus_role(excluded: &[u32]) -> Option<kotodama_proto::collaboration::FocusRole> {
    use kotodama_proto::collaboration::FocusRole as Role;
    if secret() || unsafe { AXIsProcessTrustedWithOptions(None) } == 0 {
        return None;
    }
    let pid = front()?;
    if pid <= 0 || excluded.contains(&(pid as u32)) {
        return None;
    }
    let app = program(pid)?;
    let bound = |part: &Part| unsafe { AXUIElementSetMessagingTimeout(part, 0.10) == 0 };
    if !bound(&app) {
        return None;
    }
    let element = get(&app, "AXFocusedUIElement")?;
    let mut owner = 0;
    if !bound(&element) || unsafe { AXUIElementGetPid(&element, &mut owner) } != 0 || owner != pid {
        return None;
    }
    let attr = |name| {
        Some(
            get(&element, name)?
                .downcast::<CFString>()
                .ok()?
                .to_string(),
        )
    };
    let role = match attr("AXRole")?.as_str() {
        "AXTextField" => match attr("AXSubrole").as_deref() {
            Some("AXSecureTextField") => return None,
            Some("AXSearchField") => Role::SearchField,
            _ => Role::TextField,
        },
        "AXTextArea" => Role::TextArea,
        "AXComboBox" => Role::ComboBox,
        "AXButton" => Role::Button,
        "AXLink" => Role::Link,
        "AXWebArea" => Role::WebArea,
        "AXList" => Role::List,
        "AXTable" => Role::Table,
        "AXCheckBox" => Role::CheckBox,
        _ => return None,
    };
    (!secret() && front() == Some(pid)).then_some(role)
}

pub(super) fn number(window: &Part) -> Option<u32> {
    let mut id = 0;
    let r = unsafe { _AXUIElementGetWindow(window, &mut id) };
    (r == 0 && id != 0).then_some(id)
}

/// The window that has the keyboard when this program is in front.
pub fn focused(pid: i32) -> Option<u32> {
    let program = program(pid)?;
    number(&*get(&program, "AXFocusedWindow")?)
}

fn raise(pid: i32, id: u32) -> Option<()> {
    let program = program(pid)?;
    let all = get(&program, "AXWindows")?;
    let all: CFRetained<CFArray<CFType>> = unsafe { CFRetained::cast_unchecked(all) };
    let window = all.iter().find(|w| number(w) == Some(id))?;
    let name = CFString::from_static_str("AXRaise");
    unsafe { AXUIElementPerformAction(&window, &name) };
    Some(())
}

/// An event as the window server sends it to a program.
type Record = [u8; 0xf8];
type SetFront = unsafe extern "C-unwind" fn(*const Serial, u32, u32) -> i32;
type Tell = unsafe extern "C-unwind" fn(*const Serial, *const Record) -> i32;

/// What only the window server's friends know of.
struct Sky {
    set_front: SetFront,
    tell: Tell,
}

/// As if the user had clicked it; or the program without any window of it.
const BY_USER: u32 = 0x200;
const ALONE: u32 = 0x400;

fn sky() -> Option<&'static Sky> {
    static SKY: OnceLock<Option<Sky>> = OnceLock::new();
    let find = |name: &CStr| {
        const PLACE: &CStr = c"/System/Library/PrivateFrameworks/SkyLight.framework/SkyLight";
        let lib = unsafe { libc::dlopen(PLACE.as_ptr(), libc::RTLD_LAZY) };
        NonNull::new(unsafe { libc::dlsym(lib, name.as_ptr()) })
    };
    let open = || {
        let set_front = find(c"_SLPSSetFrontProcessWithOptions")?;
        let tell = find(c"SLPSPostEventRecordTo")?;
        Some(unsafe {
            Sky {
                set_front: transmute::<NonNull<c_void>, SetFront>(set_front),
                tell: transmute::<NonNull<c_void>, Tell>(tell),
            }
        })
    };
    SKY.get_or_init(open).as_ref()
}

/// Something that happens to a window.
fn record(kind: u8, window: u32, more: &[(usize, u8)]) -> Record {
    let mut r = [0; 0xf8];
    (r[4], r[8]) = (0xf8, kind);
    r[0x3c..0x40].copy_from_slice(&window.to_ne_bytes());
    for (at, v) in more {
        r[*at] = *v;
    }
    r
}

/// Gives a window the keyboard. It does not come to the front unless it `raise`s. `was`: the one
/// that has it now.
pub fn activate(pid: i32, id: u32, was: Option<(i32, u32)>, up: bool) {
    let mut serial = Serial::default();
    let known = unsafe { GetProcessForPID(pid, &mut serial) } == 0;
    match sky().filter(|_| known) {
        Some(sky) if id == 0 => {
            unsafe { (sky.set_front)(&serial, 0, ALONE) };
        }
        Some(sky) => {
            let tell = |r: &Record| unsafe { (sky.tell)(&serial, r) };
            if let Some((_, old)) = was.filter(|w| w.0 == pid && w.1 != id) {
                // Programs that are in front already do not look which window it is.
                tell(&record(0x0d, old, &[(0x8a, 2)]));
                sleep(Duration::from_millis(10));
                tell(&record(0x0d, id, &[(0x8a, 1)]));
            }
            unsafe { (sky.set_front)(&serial, id, BY_USER) };
            for kind in [1, 2] {
                let mut r = record(kind, id, &[(0x3a, 0x10)]);
                r[0x20..0x30].fill(0xff);
                tell(&r);
            }
        }
        None => {
            let name = CFString::from_static_str("AXFrontmost");
            if let Some(p) = program(pid) {
                unsafe { AXUIElementSetAttributeValue(&p, &name, CFBoolean::new(true)) };
            }
        }
    }
    if up || sky().is_none() {
        raise(pid, id);
    }
}
