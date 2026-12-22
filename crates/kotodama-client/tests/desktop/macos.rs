//! macOS: a program with a button and a text field, and the user's hands.

use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::thread::sleep;
use std::time::{Duration, Instant};

use objc2::rc::{autoreleasepool, Retained};
use objc2::runtime::AnyObject;
use objc2::{define_class, msg_send, sel, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::*;
use objc2_core_foundation::{
    CFArray, CFDictionary, CFNumber, CFRetained, CFString, CFType, CGPoint, CGRect,
};
use objc2_core_graphics::*;
use objc2_foundation::{
    ns_string, NSDate, NSDefaultRunLoopMode, NSObject, NSPoint, NSRect, NSSize, NSString,
};

/// The key for shortcuts. With Control, a click is a right click here.
pub const MAIN: &str = "cmd";

/// What a user can switch off, too: a key that is held shows accents instead of repeating itself.
pub fn prepare(c: &mut Command) {
    c.args(["-ApplePressAndHoldEnabled", "NO"]);
}

pub fn cursor() -> (i32, i32) {
    let e = CGEvent::new(None).unwrap();
    let at = CGEvent::location(Some(&e));
    (at.x.round() as i32, at.y.round() as i32)
}

/// As if it came from the devices.
fn send(e: &CGEvent) {
    CGEvent::post(CGEventTapLocation::HIDEventTap, Some(e));
}

static HOLDS: AtomicBool = AtomicBool::new(false);
static SHIFT: AtomicBool = AtomicBool::new(false);

fn mouse(what: CGEventType, at: (i32, i32)) {
    let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState);
    let at = CGPoint::new(at.0.into(), at.1.into());
    let e = CGEvent::new_mouse_event(source.as_deref(), what, at, CGMouseButton::Left).unwrap();
    send(&e);
}

pub fn push(by: (i32, i32)) {
    let at = cursor();
    let to = (at.0 + by.0, at.1 + by.1);
    let what = match HOLDS.load(SeqCst) {
        true => CGEventType::LeftMouseDragged,
        false => CGEventType::MouseMoved,
    };
    mouse(what, to);
    let start = Instant::now();
    while cursor() == at && start.elapsed() < Duration::from_millis(20) {
        sleep(Duration::from_micros(200));
    }
}

pub fn button(down: bool) {
    HOLDS.store(down, SeqCst);
    let what = match down {
        true => CGEventType::LeftMouseDown,
        false => CGEventType::LeftMouseUp,
    };
    mouse(what, cursor());
}

/// What the keys write, by their number.
const KEYS: &str = "asdfhgzxcv\u{a7}bqweryt123465=97-80]ou[ip\nlj'k;\\,/nm.\t ";

pub fn press(key: &str, down: bool) {
    let code = match key {
        "shift" => 0x38,
        "ctrl" => 0x3b,
        "escape" => 0x35,
        "space" => 0x31,
        c => KEYS.chars().position(|k| c == k.to_string()).unwrap() as u16,
    };
    let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState);
    let e = CGEvent::new_keyboard_event(source.as_deref(), code, down).unwrap();
    if key == "shift" {
        SHIFT.store(down, SeqCst);
    }
    // The system may not have noticed yet.
    let shift = CGEventFlags(CGEventFlags::MaskShift.0 | 2);
    let mut flags = CGEvent::flags(Some(&e));
    flags.remove(shift);
    if SHIFT.load(SeqCst) {
        flags |= shift;
    }
    CGEvent::set_flags(Some(&e), flags);
    send(&e);
}

/// TEMPORARY
pub fn pinyin(what: &str) {
    use objc2_core_foundation::CFBoolean;
    use std::ptr::NonNull;
    #[link(name = "Carbon", kind = "framework")]
    unsafe extern "C-unwind" {
        fn TISCreateInputSourceList(
            with: Option<&CFDictionary>,
            all: u8,
        ) -> Option<NonNull<CFArray>>;
        fn TISEnableInputSource(s: &CFType) -> i32;
        fn TISSelectInputSource(s: &CFType) -> i32;
        fn TISCopyCurrentKeyboardInputSource() -> Option<NonNull<CFType>>;
        fn TISGetInputSourceProperty(s: &CFType, name: &CFString) -> Option<NonNull<CFType>>;
        static kTISPropertyInputSourceID: &'static CFString;
        static kTISPropertyInputSourceIsEnabled: &'static CFString;
        static kTISPropertyInputSourceIsSelected: &'static CFString;
    }
    let id = |s: &CFType| {
        let p = unsafe { TISGetInputSourceProperty(s, kTISPropertyInputSourceID)?.as_ref() };
        Some(p.downcast_ref::<CFString>()?.to_string())
    };
    let is = |s: &CFType, name: &CFString| {
        let p = unsafe { TISGetInputSourceProperty(s, name) };
        let p = p.and_then(|p| unsafe { p.as_ref() }.downcast_ref::<CFBoolean>());
        p.is_some_and(|b| b.as_bool())
    };
    if what != "which" {
        let all = unsafe { TISCreateInputSourceList(None, 1) }.unwrap();
        let all: CFRetained<CFArray<CFType>> =
            unsafe { CFRetained::cast_unchecked(CFRetained::from_raw(all)) };
        let wanted: &[&str] = match what {
            "on" => &[
                "com.apple.inputmethod.SCIM",
                "com.apple.inputmethod.SCIM.ITABC",
            ],
            _ => &["com.apple.keylayout.US", "com.apple.keylayout.ABC"],
        };
        for s in all.iter() {
            let Some(name) = id(&s) else { continue };
            let (enabled, selected) = unsafe {
                (
                    is(&s, kTISPropertyInputSourceIsEnabled),
                    is(&s, kTISPropertyInputSourceIsSelected),
                )
            };
            if enabled || name.contains("SCIM") {
                println!("  source {name} enabled {enabled} selected {selected}");
            }
        }
        for want in wanted {
            for s in all.iter().filter(|s| id(s).as_deref() == Some(want)) {
                let r = unsafe { (TISEnableInputSource(&s), TISSelectInputSource(&s)) };
                println!("  {want}: enabled, selected {r:?}");
            }
        }
        sleep(Duration::from_millis(500));
    }
    let now = unsafe { CFRetained::from_raw(TISCopyCurrentKeyboardInputSource().unwrap()) };
    println!("  now it is {:?}", id(&now));
}

/// TEMPORARY: how else one could write.
pub const WAYS: &[crate::desk::Way] = &[
    ("keys of the layout, with their character", |t| {
        for c in t.chars() {
            let code = KEYS.chars().position(|k| k == c).unwrap_or(0);
            way(code as u16, &c.to_string(), CGEventFlags(0));
        }
    }),
    ("key 0, with a character", |t| {
        t.chars()
            .for_each(|c| way(0, &c.to_string(), CGEventFlags(0)));
    }),
    ("key 0xff, with a character", |t| {
        t.chars()
            .for_each(|c| way(0xff, &c.to_string(), CGEventFlags(0)));
    }),
    ("key 0x7f, with a character", |t| {
        t.chars()
            .for_each(|c| way(0x7f, &c.to_string(), CGEventFlags(0)));
    }),
    ("key 0, all at once", |t| way(0, t, CGEventFlags(0))),
    ("key 0xff, all at once", |t| way(0xff, t, CGEventFlags(0))),
    ("key 0, with a character, Fn", |t| {
        t.chars()
            .for_each(|c| way(0, &c.to_string(), CGEventFlags::MaskSecondaryFn));
    }),
    ("key 0x52 of the number pad, with a character", |t| {
        t.chars()
            .for_each(|c| way(0x52, &c.to_string(), CGEventFlags::MaskNumericPad));
    }),
];

fn way(code: u16, text: &str, flags: CGEventFlags) {
    let source = CGEventSource::new(CGEventSourceStateID::Private);
    for down in [true, false] {
        let e = CGEvent::new_keyboard_event(source.as_deref(), code, down).unwrap();
        CGEvent::set_flags(Some(&e), flags);
        let units: Vec<u16> = text.encode_utf16().collect();
        unsafe { CGEvent::keyboard_set_unicode_string(Some(&e), units.len() as _, units.as_ptr()) };
        CGEvent::post(CGEventTapLocation::SessionEventTap, Some(&e));
        sleep(Duration::from_millis(10));
    }
}

/// What there is on the screen, for those who have only the log.
pub fn inventory() {
    for state in [
        CGEventSourceStateID::HIDSystemState,
        CGEventSourceStateID::CombinedSessionState,
    ] {
        let keys = (0..0x80).filter(|k| CGEventSource::key_state(state, *k));
        let buttons = (0..3).filter(|b| CGEventSource::button_state(state, CGMouseButton(*b)));
        let (keys, buttons): (Vec<_>, Vec<_>) = (keys.collect(), buttons.collect());
        println!("{state:?}: keys {keys:x?}, buttons {buttons:?} are down");
    }
    let which = CGWindowListOption::OptionOnScreenOnly;
    let start = Instant::now();
    let all = CGWindowListCopyWindowInfo(which, 0).unwrap();
    println!("windows, after {:?}:", start.elapsed());
    let all: CFRetained<CFArray<CFDictionary<CFString, CFType>>> =
        unsafe { CFRetained::cast_unchecked(all) };
    for w in all.iter() {
        let number = |k| w.get(k)?.downcast::<CFNumber>().ok()?.as_f64();
        let name = |k| Some(w.get(k)?.downcast::<CFString>().ok()?.to_string());
        let mut r = CGRect::default();
        unsafe {
            let bounds = w.get(kCGWindowBounds).unwrap();
            let bounds = bounds.downcast::<CFDictionary>().unwrap();
            CGRectMakeWithDictionaryRepresentation(Some(&bounds), &mut r);
            println!(
                "  {:?} {:?} {:?} level {:?} alpha {:?} at {} {} size {} {}",
                name(kCGWindowOwnerName).unwrap_or_default(),
                name(kCGWindowName).unwrap_or_default(),
                number(kCGWindowNumber),
                number(kCGWindowLayer),
                number(kCGWindowAlpha),
                r.origin.x,
                r.origin.y,
                r.size.width,
                r.size.height
            );
        }
    }
}

/// Does something while pictures of the screen show it as the user sees it, which they always do.
#[cfg(feature = "overlay")]
pub fn as_seen<T>(f: impl FnOnce() -> T) -> T {
    f()
}

/// How long this program has kept a processor busy.
#[cfg(feature = "overlay")]
pub fn effort() -> Duration {
    let mut r = unsafe { std::mem::zeroed::<libc::rusage>() };
    unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut r) };
    let time = |t: libc::timeval| Duration::new(t.tv_sec as u64, t.tv_usec as u32 * 1000);
    time(r.ru_utime) + time(r.ru_stime)
}

static CHANGED: AtomicBool = AtomicBool::new(false);
static CLEAR: AtomicBool = AtomicBool::new(false);
static SLOW: AtomicU64 = AtomicU64::new(0);

/// The modifiers that are down.
fn with(e: &NSEvent) -> String {
    let now = e.modifierFlags();
    let all = [
        (NSEventModifierFlags::Control, " ctrl"),
        (NSEventModifierFlags::Command, " cmd"),
        (NSEventModifierFlags::Shift, " shift"),
    ];
    all.into_iter()
        .filter(|m| now.contains(m.0))
        .map(|m| m.1)
        .collect()
}

define_class!(
    /// All that is in the window.
    #[unsafe(super(NSView, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    struct All;

    impl All {
        #[unsafe(method(isFlipped))]
        fn is_flipped(&self) -> bool {
            true
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, e: &NSEvent) {
            self.tell(if e.clickCount() == 2 { "double" } else { "down" }, e);
        }

        #[unsafe(method(mouseUp:))]
        fn mouse_up(&self, e: &NSEvent) {
            self.tell("up", e);
        }

        #[unsafe(method(mouseDragged:))]
        fn mouse_dragged(&self, e: &NSEvent) {
            self.tell("drag", e);
        }

        #[unsafe(method(rightMouseDown:))]
        fn right_mouse_down(&self, e: &NSEvent) {
            self.tell("right down", e);
            unsafe { msg_send![super(self), rightMouseDown: e] }
        }

        #[unsafe(method(rightMouseUp:))]
        fn right_mouse_up(&self, e: &NSEvent) {
            self.tell("right up", e);
        }

        #[unsafe(method(scrollWheel:))]
        fn scroll_wheel(&self, e: &NSEvent) {
            println!("wheel {}", (-e.deltaY() / 3.0).round());
        }

        #[unsafe(method_id(menuForEvent:))]
        fn menu_for_event(&self, _: &NSEvent) -> Option<Retained<NSMenu>> {
            println!("menu");
            let menu = NSMenu::new(self.mtm());
            for (i, name) in ["One", "Two", "Three"].into_iter().enumerate() {
                let item = entry(&menu, name, sel!(choose:), "");
                item.setTag(i as isize + 1);
                unsafe { item.setTarget(Some(self)) };
            }
            Some(menu)
        }

        #[unsafe(method(choose:))]
        fn choose(&self, item: &NSMenuItem) {
            println!("chosen {}", item.tag());
        }

        #[unsafe(method(press:))]
        fn press(&self, _: Option<&AnyObject>) {
            println!("pressed");
        }
    }
);

impl All {
    fn tell(&self, what: &str, e: &NSEvent) {
        let at = self.convertPoint_fromView(e.locationInWindow(), None);
        println!("{what} {} {}{}", at.x.round(), at.y.round(), with(e));
    }
}

define_class!(
    #[unsafe(super(NSTextView, NSText, NSView, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    struct Field;

    impl Field {
        #[unsafe(method(keyDown:))]
        fn key_down(&self, e: &NSEvent) {
            let again = if e.isARepeat() { " again" } else { "" };
            let name = match e.keyCode() {
                0x35 => "escape".into(),
                code => format!("{code:#x}"),
            };
            println!("key {name}{}{again}", with(e));
            sleep(Duration::from_millis(SLOW.load(SeqCst)));
            // It would offer words.
            if name != "escape" {
                unsafe { msg_send![super(self), keyDown: e] }
            }
        }

        #[unsafe(method(didChangeText))]
        fn did_change_text(&self) {
            CHANGED.store(true, SeqCst);
            unsafe { msg_send![super(self), didChangeText] }
        }
    }
);

define_class!(
    #[unsafe(super(NSWindow, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    struct Window;

    impl Window {
        #[unsafe(method(becomeKeyWindow))]
        fn become_key_window(&self) {
            println!("front");
            unsafe { msg_send![super(self), becomeKeyWindow] }
        }

        #[unsafe(method(resignKeyWindow))]
        fn resign_key_window(&self) {
            println!("back");
            unsafe { msg_send![super(self), resignKeyWindow] }
        }
    }
);

fn entry(menu: &NSMenu, name: &str, does: objc2::runtime::Sel, key: &str) -> Retained<NSMenuItem> {
    let (name, key) = (NSString::from_str(name), NSString::from_str(key));
    unsafe { menu.addItemWithTitle_action_keyEquivalent(&name, Some(does), &key) }
}

/// Shortcuts belong to the menu.
fn main_menu(mtm: MainThreadMarker) -> Retained<NSMenu> {
    let all = NSMenu::new(mtm);
    for (name, key, does) in [
        ("Desktop", "q", sel!(terminate:)),
        ("Edit", "a", sel!(selectAll:)),
    ] {
        let part = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str(name));
        entry(&part, name, does, key);
        let item = NSMenuItem::new(mtm);
        item.setSubmenu(Some(&part));
        all.addItem(&item);
    }
    all
}

fn frame(x: f64, y: f64, w: f64, h: f64) -> NSRect {
    NSRect::new(NSPoint::new(x, y), NSSize::new(w, h))
}

/// Opens a window, and tells what happens to it.
pub fn window(args: &[String]) {
    let n: Vec<i32> = args[1..4].iter().map(|a| a.parse().unwrap()).collect();
    SLOW.store(n[2] as u64, SeqCst);
    let mtm = MainThreadMarker::new().unwrap();
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Regular);
    app.setMainMenu(Some(&main_menu(mtm)));

    let screen = NSScreen::screens(mtm).firstObject().unwrap().frame().size;
    let (w, h) = (444.0, 361.0);
    let place = frame(
        n[0].into(),
        screen.height - f64::from(n[1]) - h - 28.0,
        w,
        h,
    );
    let style = NSWindowStyleMask::Titled | NSWindowStyleMask::Closable;
    let window: Retained<Window> = unsafe {
        msg_send![
            Window::alloc(mtm),
            initWithContentRect: place,
            styleMask: style,
            backing: NSBackingStoreType::Buffered,
            defer: false,
        ]
    };
    unsafe { window.setReleasedWhenClosed(false) };
    window.setTitle(&NSString::from_str(&args[0]));

    let size = frame(0.0, 0.0, w, h);
    let all: Retained<All> = unsafe { msg_send![All::alloc(mtm), initWithFrame: size] };
    window.setContentView(Some(&all));
    let press = Some(sel!(press:));
    let button = unsafe {
        NSButton::buttonWithTitle_target_action(ns_string!("Press"), Some(&all), press, mtm)
    };
    button.setFrame(frame(10.0, 10.0, 80.0, 28.0));
    all.addSubview(&button);
    let place = frame(10.0, 50.0, 420.0, 150.0);
    let field: Retained<Field> = unsafe { msg_send![Field::alloc(mtm), initWithFrame: place] };
    field.setRichText(false);
    field.setVerticallyResizable(false);
    field.setContinuousSpellCheckingEnabled(false);
    field.setGrammarCheckingEnabled(false);
    field.setAutomaticQuoteSubstitutionEnabled(false);
    field.setAutomaticDashSubstitutionEnabled(false);
    field.setAutomaticTextReplacementEnabled(false);
    field.setAutomaticSpellingCorrectionEnabled(false);
    field.setAutomaticTextCompletionEnabled(false);
    all.addSubview(&field);
    window.makeFirstResponder(Some(&field));

    app.finishLaunching();
    window.makeKeyAndOrderFront(None);
    window.orderFrontRegardless();

    std::thread::spawn(|| {
        for _ in std::io::stdin().lines().map_while(Result::ok) {
            CLEAR.store(true, SeqCst);
        }
    });
    let on_screen = window.convertRectToScreen(all.convertRect_toView(size, None));
    let top = screen.height - on_screen.origin.y - on_screen.size.height;
    println!("at {} {}", on_screen.origin.x.round(), top.round());

    let mode = unsafe { NSDefaultRunLoopMode };
    let next = |until: Option<&NSDate>| {
        let any = NSEventMask::Any;
        app.nextEventMatchingMask_untilDate_inMode_dequeue(any, until, mode, true)
    };
    loop {
        autoreleasepool(|_| {
            let event = next(None).or_else(|| {
                // All that has come is written.
                if CHANGED.swap(false, SeqCst) {
                    let text = field.string().to_string();
                    println!("text {}", text.replace('\n', "\\n"));
                }
                if CLEAR.swap(false, SeqCst) {
                    field.setString(ns_string!(""));
                    println!("clear");
                }
                next(Some(&NSDate::dateWithTimeIntervalSinceNow(0.01)))
            });
            if let Some(e) = event {
                app.sendEvent(&e);
            }
        });
    }
}
