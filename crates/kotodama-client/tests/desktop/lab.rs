//! TEMPORARY: what input methods and browsers do on the real thing.

use crate::desk::*;

pub fn main(d: &mut Desk) {
    system::prepare();
    with_words(d, |d| {
        d.run(&[("measure", system::measure)]);
        for _ in 0..if cfg!(windows) { 1 } else { 6 } {
            d.run(CHINESE);
        }
    });
    for _ in 0..5 {
        with_words(d, |_| {});
        d.run(&[("afterwards", |d| {
            d.hands("type Mine still.");
            d.join();
            d.note.reads("Mine still.");
            if d.note.text() != "Mine still." {
                crate::system::inventory();
            }
        })]);
    }
}

pub use system::watch;

#[cfg(windows)]
mod system {
    use std::fmt::Write;
    use std::mem::{size_of, zeroed};
    use std::ptr::{null, null_mut};
    use std::time::{Duration, Instant};

    use windows_sys::core::w;
    use windows_sys::Win32::Foundation::*;
    use windows_sys::Win32::UI::Input::Ime::ImmGetDefaultIMEWnd;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
    use windows_sys::Win32::UI::WindowsAndMessaging::*;

    use crate::desk::*;
    use crate::system::{name, press, right, thread, title};

    fn nap(ms: u64) {
        rest(ms);
    }

    fn find(what: &str) -> HWND {
        let what: Vec<u16> = what.encode_utf16().chain([0]).collect();
        unsafe { FindWindowW(w!("all"), what.as_ptr()) }
    }

    fn front() -> HWND {
        unsafe { GetForegroundWindow() }
    }

    fn bring(w: HWND) {
        crate::system::push((0, 0));
        unsafe { SetForegroundWindow(w) };
    }

    fn info(w: HWND) -> GUITHREADINFO {
        let mut info: GUITHREADINFO = unsafe { zeroed() };
        info.cbSize = size_of::<GUITHREADINFO>() as u32;
        unsafe { GetGUIThreadInfo(thread(w).0, &mut info) };
        info
    }

    fn ask(part: HWND, what: usize) -> Option<usize> {
        let mut r = 0;
        let ok = unsafe {
            let ime = ImmGetDefaultIMEWnd(part);
            SendMessageTimeoutW(ime, 0x283, what, 0, SMTO_ABORTIFHUNG, 200, &mut r)
        };
        (ok != 0).then_some(r)
    }

    /// What can be known of the window in front.
    fn state(what: &str) {
        let w = front();
        let i = info(w);
        println!(
            "  {what}: front {:?} {:?} {:?}, flags {:x}, focus {:?}, capture {:?}, menu {:?}, \
             caret {:?} {:?} at {} {} {} {}, open {:x?} conversion {:x?}; \
             by the window: open {:x?} conversion {:x?}",
            w,
            name(w),
            title(w),
            i.flags,
            name(i.hwndFocus),
            name(i.hwndCapture),
            name(i.hwndMenuOwner),
            i.hwndCaret,
            name(i.hwndCaret),
            i.rcCaret.left,
            i.rcCaret.top,
            i.rcCaret.right,
            i.rcCaret.bottom,
            ask(i.hwndFocus, 5),
            ask(i.hwndFocus, 1),
            ask(w, 5),
            ask(w, 1),
        );
    }

    fn burst(keys: &[(u16, bool)]) {
        let all: Vec<INPUT> = keys
            .iter()
            .map(|&(vk, down)| unsafe {
                let mut input: INPUT = zeroed();
                input.r#type = INPUT_KEYBOARD;
                input.Anonymous.ki.wVk = vk;
                input.Anonymous.ki.wScan = MapVirtualKeyW(vk.into(), MAPVK_VK_TO_VSC) as u16;
                input.Anonymous.ki.dwFlags = if down { 0 } else { KEYEVENTF_KEYUP };
                input
            })
            .collect();
        unsafe { SendInput(all.len() as u32, all.as_ptr(), size_of::<INPUT>() as i32) };
    }

    fn packet(c: char) {
        for flags in [KEYEVENTF_UNICODE, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP] {
            let mut input: INPUT = unsafe { zeroed() };
            input.r#type = INPUT_KEYBOARD;
            input.Anonymous.ki.wScan = c as u16;
            input.Anonymous.ki.dwFlags = flags;
            unsafe { SendInput(1, &input, size_of::<INPUT>() as i32) };
        }
    }

    fn tap(key: &str) {
        press(key, true);
        nap(30);
        press(key, false);
        nap(30);
    }

    fn all() -> Vec<HWND> {
        unsafe extern "system" fn add(w: HWND, all: LPARAM) -> windows_sys::core::BOOL {
            if unsafe { IsWindowVisible(w) } != 0 {
                unsafe { &mut *(all as *mut Vec<HWND>) }.push(w);
            }
            1
        }
        let mut all: Vec<HWND> = Vec::new();
        unsafe { EnumWindows(Some(add), &raw mut all as LPARAM) };
        all
    }

    /// What is there now, and was not before.
    fn news(what: &str, before: &[HWND]) {
        for w in all().into_iter().filter(|w| !before.contains(w)) {
            unsafe {
                let mut r = RECT::default();
                GetWindowRect(w, &mut r);
                println!(
                    "  {what}: NEW {:?} {:?} {:?} style {:x} {:x} owner {:?} {:?} same thread {} program {} at {} {} size {} {}",
                    w,
                    name(w),
                    title(w),
                    GetWindowLongW(w, GWL_STYLE),
                    GetWindowLongW(w, GWL_EXSTYLE),
                    GetWindow(w, GW_OWNER),
                    name(GetWindow(w, GW_OWNER)),
                    thread(w).0 == thread(front()).0,
                    thread(w).1 == thread(front()).1,
                    r.left,
                    r.top,
                    r.right - r.left,
                    r.bottom - r.top
                );
            }
        }
        state(what);
    }

    struct Target<'a> {
        name: &'a str,
        window: HWND,
        text: Box<dyn Fn() -> String + 'a>,
        clear: Box<dyn FnMut() + 'a>,
    }

    /// How long it takes until an input method is there for a window that gets the keyboard.
    fn readiness(t: &mut Target, page: HWND) {
        println!("  -- {} --", t.name);
        bring(page);
        nap(400);
        bring(t.window);
        // What changes in the first moments.
        let start = Instant::now();
        let (mut last, mut told) = (String::new(), String::new());
        while start.elapsed() < Duration::from_millis(400) {
            let i = info(t.window);
            let now = format!(
                "front {} focus {:?} open {:x?} conversion {:x?}",
                front() == t.window,
                name(i.hwndFocus),
                ask(t.window, 5),
                ask(t.window, 1)
            );
            if now != last {
                let _ = writeln!(told, "    {:?}: {now}", start.elapsed());
                last = now;
            }
            std::thread::sleep(Duration::from_micros(500));
        }
        print!("{told}");
        // Whether it waits for the thread to say that it has the keyboard, and how long after that.
        for (focus, ms) in [(false, 0), (true, 0)] {
            let mut wrong = Vec::new();
            let mut took = Vec::new();
            for round in 0..8 {
                bring(t.window);
                nap(250);
                (t.clear)();
                nap(100);
                bring(page);
                nap(150);
                let start = Instant::now();
                bring(t.window);
                while start.elapsed() < Duration::from_millis(300)
                    && (front() != t.window || focus && info(t.window).hwndFocus.is_null())
                {
                    std::thread::sleep(Duration::from_micros(300));
                }
                took.push(start.elapsed().as_micros() / 100);
                nap(ms);
                let keys = [VK_N, VK_I, VK_H, VK_A, VK_O];
                if round % 2 == 0 {
                    let all: Vec<_> = keys
                        .iter()
                        .flat_map(|k| [(*k, true), (*k, false)])
                        .collect();
                    burst(&all);
                } else {
                    for k in keys {
                        burst(&[(k, true)]);
                        nap(20);
                        burst(&[(k, false)]);
                        nap(40);
                    }
                }
                nap(250);
                tap("space");
                nap(200);
                let text = (t.text)();
                if text != "你好" {
                    wrong.push((round, text));
                }
            }
            println!(
                "    focus {focus} + {ms} ms: {} of 8 right, there after {took:?} tenths of a ms, wrong {wrong:?}",
                8 - wrong.len()
            );
        }
    }

    pub fn watch() {}

    /// The window of whatever runs this lies over everything.
    pub fn prepare() {
        for w in all() {
            if name(w) == "CASCADIA_HOSTING_WINDOW_CLASS" || name(w) == "ConsoleWindowClass" {
                println!("  out of the way: {:?} {:?}", name(w), title(w));
                unsafe { ShowWindow(w, SW_MINIMIZE) };
            }
        }
        nap(700);
    }

    pub fn measure(d: &mut Desk) {
        let (page, note) = (find("Page"), find("Note"));
        println!("  page {page:?} note {note:?}");
        d.end();
        {
            let window = std::cell::RefCell::new(&mut d.note);
            let mut t = Target {
                name: "a plain window",
                window: note,
                text: Box::new(|| window.borrow().text()),
                clear: Box::new(|| window.borrow_mut().clear()),
            };
            readiness(&mut t, page);
        }
        // Menus of the system.
        bring(note);
        nap(300);
        let before = all();
        press("alt", true);
        tap("space");
        press("alt", false);
        nap(400);
        news("Alt+Space", &before);
        tap("escape");
        tap("escape");
        nap(300);
        notepad(page);
        explorer();
        browser(d, page);
        d.begin();
    }

    fn part(of: HWND, class: &str) -> HWND {
        struct Search<'a>(&'a str, HWND);
        unsafe extern "system" fn look(w: HWND, s: LPARAM) -> windows_sys::core::BOOL {
            let s = unsafe { &mut *(s as *mut Search) };
            if name(w).eq_ignore_ascii_case(s.0) {
                s.1 = w;
                return 0;
            }
            1
        }
        let mut s = Search(class, null_mut());
        unsafe { EnumChildWindows(of, Some(look), &raw mut s as LPARAM) };
        s.1
    }

    fn wait_for(what: &str, class: &str, start: &str) -> HWND {
        let begun = Instant::now();
        while begun.elapsed() < Duration::from_secs(20) {
            let found = all()
                .into_iter()
                .find(|w| name(*w) == class && title(*w).starts_with(start));
            if let Some(w) = found {
                println!("  {what} is there after {:?}", begun.elapsed());
                return w;
            }
            nap(100);
        }
        println!("  no {what}");
        null_mut()
    }

    fn notepad(page: HWND) {
        let Ok(mut p) = std::process::Command::new("notepad.exe").spawn() else {
            println!("  there is no notepad");
            return;
        };
        let w = wait_for("notepad", "Notepad", "");
        if !w.is_null() {
            nap(1500);
            unsafe { SetWindowPos(w, null_mut(), 500, 60, 480, 400, SWP_NOZORDER) };
            let edit = ["RichEditD2DPT", "Edit"].map(|c| part(w, c));
            let edit = edit.into_iter().find(|w| !w.is_null()).unwrap_or(w);
            println!("  it writes into {:?}", name(edit));
            let text = move || {
                let mut t = [0u16; 200];
                let mut n = 0;
                unsafe {
                    SendMessageTimeoutW(
                        edit,
                        WM_GETTEXT,
                        200,
                        t.as_mut_ptr() as LPARAM,
                        SMTO_ABORTIFHUNG,
                        500,
                        &mut n,
                    )
                };
                String::from_utf16_lossy(&t[..n.min(200)])
            };
            let empty = move || {
                let mut n = 0;
                unsafe {
                    SendMessageTimeoutW(
                        edit,
                        WM_SETTEXT,
                        0,
                        w!("") as LPARAM,
                        SMTO_ABORTIFHUNG,
                        500,
                        &mut n,
                    )
                };
            };
            let mut t = Target {
                name: "notepad",
                window: w,
                text: Box::new(text),
                clear: Box::new(empty),
            };
            readiness(&mut t, page);
            let before = all();
            crate::system::press("ctrl", true);
            press("ctrl", false);
            unsafe { SetCursorPos(700, 260) };
            right(true);
            nap(50);
            right(false);
            nap(600);
            news("notepad's menu", &before);
            tap("escape");
            nap(200);
        }
        let _ = p.kill();
        nap(300);
    }

    /// Where nothing lies over the desktop.
    fn bare() -> (i32, i32) {
        for y in (60..700).step_by(40) {
            for x in (200..1000).step_by(40) {
                let w = unsafe { GetAncestor(WindowFromPoint(POINT { x, y }), GA_ROOT) };
                if ["Progman", "WorkerW"].contains(&&*name(w)) {
                    return (x, y);
                }
            }
        }
        (500, 600)
    }

    fn explorer() {
        let before = all();
        let at = bare();
        println!("  the bare desktop is at {at:?}");
        unsafe { SetCursorPos(at.0, at.1) };
        nap(100);
        right(true);
        nap(50);
        right(false);
        nap(1500);
        news("the desktop's menu", &before);
        tap("escape");
        nap(300);
    }

    const HTML: &str = r##"<!doctype html><meta charset=utf-8><title>K:</title>
<body style="margin:0;font:16px sans-serif">
<div id=blank style="height:120px;background:#eef">nothing here</div>
<input id=f style="position:absolute;left:10px;top:140px;width:300px;height:30px">
<select id=s style="position:absolute;left:10px;top:200px"><option>One<option>Two<option>Three</select>
<input id=p type=password style="position:absolute;left:10px;top:240px;width:300px">
<script>
let log=[];
const say=()=>document.title='K:'+log.slice(-5).join(' ')+' ['+f.value+'] '+(document.activeElement.id||'none');
for (const t of ['keydown','keypress','compositionstart','compositionend'])
  addEventListener(t,e=>{log.push(t[0]=='k'?`${t}:${e.key}/${e.code}/${e.keyCode}`:`${t}:${e.data||''}`);say()},true);
f.addEventListener('input',say);
addEventListener('focusin',say);addEventListener('focusout',()=>setTimeout(say));
addEventListener('keydown',e=>{if(e.key=='F2'){log=[];f.value='';f.focus();say()}});
say();
</script>"##;

    fn browser(d: &mut Desk, page: HWND) {
        let dir = std::env::temp_dir().join("kotodama-lab");
        let _ = std::fs::create_dir_all(&dir);
        let file = dir.join("keys.html");
        std::fs::write(&file, HTML).unwrap();
        let url = format!("file:///{}", file.display().to_string().replace('\\', "/"));
        for program in [
            r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
            r"C:\Program Files\Google\Chrome\Application\chrome.exe",
        ] {
            println!("  == {program}");
            let profile = dir.join(if program.contains("Edge") {
                "edge"
            } else {
                "chrome"
            });
            let child = std::process::Command::new(program)
                .args([
                    &format!("--user-data-dir={}", profile.display()),
                    "--no-first-run",
                    "--no-default-browser-check",
                    "--disable-sync",
                    "--window-position=500,40",
                    "--window-size=500,460",
                    &format!("--app={url}"),
                ])
                .spawn();
            let Ok(mut child) = child else {
                println!("  it is not here");
                continue;
            };
            let w = wait_for("the browser", "Chrome_WidgetWin_1", "K:");
            if !w.is_null() {
                nap(1500);
                look_at(d, w, page);
            }
            unsafe { PostMessageW(w, WM_CLOSE, 0, 0) };
            nap(800);
            let _ = child.kill();
        }
    }

    fn look_at(d: &mut Desk, w: HWND, page: HWND) {
        let inside = part(w, "Chrome_RenderWidgetHostHWND");
        let mut r = RECT::default();
        unsafe { GetWindowRect(if inside.is_null() { w } else { inside }, &mut r) };
        println!("  its page is {:?} at {} {}", inside, r.left, r.top);
        let click = |x: i32, y: i32, which: fn(bool)| {
            unsafe { SetCursorPos(r.left + x, r.top + y) };
            nap(100);
            which(true);
            nap(50);
            which(false);
            nap(500);
        };
        let left = |down| crate::system::button(down);
        let k = |real: bool| {
            match real {
                true => tap("k"),
                false => packet('k'),
            }
            nap(400);
            println!(
                "    {} gives {:?}",
                if real { "the key k" } else { "the letter k" },
                title(w)
            );
        };
        click(200, 60, left);
        state("nothing is chosen");
        k(true);
        state("after a key");
        tap("escape");
        k(false);
        click(100, 155, left);
        state("the field is chosen");
        k(true);
        state("after a key");
        tap("escape");
        tap("escape");
        nap(200);
        k(false);
        click(100, 252, left);
        state("the password is chosen");
        k(true);
        click(200, 60, left);
        let before = all();
        click(200, 60, right);
        news("its menu", &before);
        tap("escape");
        nap(300);
        let before = all();
        click(40, 210, left);
        news("a list", &before);
        tap("escape");
        nap(300);
        click(100, 155, left);
        let mut t = Target {
            name: "the browser",
            window: w,
            text: Box::new(move || {
                let t = title(w);
                let from = t.find('[').map_or(0, |i| i + 1);
                t[from..].split(']').next().unwrap_or_default().to_owned()
            }),
            clear: Box::new(|| {
                burst(&[(VK_F2, true), (VK_F2, false)]);
                nap(100);
            }),
        };
        readiness(&mut t, page);
        drop(t);
        let _ = null::<u8>();
        // Whether the model waits while they are open.
        for (what, x, y, how) in [("a menu", 200, 60, "right"), ("a list", 40, 210, "click")] {
            for round in 0..3 {
                unsafe { SetCursorPos(r.left + 200, r.top + 60) };
                nap(100);
                left(true);
                nap(50);
                left(false);
                nap(200);
                d.with_model(|d| {
                    let (x, y) = (r.left + x, r.top + y);
                    d.hands(&format!("move {x} {y}; {how}; wait 2500; key escape"));
                    nap(1300);
                    let before = Instant::now();
                    d.click(BUTTON);
                    println!(
                        "  {round}: the model clicked after {:?} beside {what} that is open for 1.2 s more or so",
                        before.elapsed()
                    );
                    d.join();
                });
            }
        }
    }
}

#[cfg(target_os = "macos")]
mod system {
    use std::ffi::c_void;
    use std::ptr::{null_mut, NonNull};
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    use objc2_core_foundation::*;
    use objc2_core_graphics::*;

    use crate::desk::*;
    use crate::system::press;

    pub fn prepare() {}

    fn clock() -> String {
        let t = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        let s = t.as_secs();
        format!(
            "{:02}:{:02}:{:02}.{:03}",
            s / 3600 % 24,
            s / 60 % 60,
            s % 60,
            t.subsec_millis()
        )
    }

    /// Tells who presses Fn, and when it counts as held.
    pub fn watch() {
        for place in [
            CGEventTapLocation::HIDEventTap,
            CGEventTapLocation::SessionEventTap,
        ] {
            std::thread::spawn(move || {
                let mask = [
                    CGEventType::KeyDown,
                    CGEventType::KeyUp,
                    CGEventType::FlagsChanged,
                ]
                .iter()
                .fold(0, |all, t| all | 1 << t.0);
                let name: &'static str = match place {
                    CGEventTapLocation::HIDEventTap => "devices",
                    _ => "session",
                };
                let about = Box::leak(Box::new(name));
                let port = unsafe {
                    CGEvent::tap_create(
                        place,
                        CGEventTapPlacement::HeadInsertEventTap,
                        CGEventTapOptions::ListenOnly,
                        mask,
                        Some(hear),
                        (&raw mut *about).cast(),
                    )
                };
                let Some(port) = port else {
                    return println!("  no way to watch {name}");
                };
                let source = CFMachPort::new_run_loop_source(None, Some(&port), 0).unwrap();
                let here = CFRunLoop::current().unwrap();
                here.add_source(Some(&source), unsafe { kCFRunLoopDefaultMode });
                CGEvent::tap_enable(&port, true);
                CFRunLoop::run();
            });
        }
        std::thread::spawn(|| {
            let mut last = String::new();
            loop {
                let states = [
                    CGEventSourceStateID::HIDSystemState,
                    CGEventSourceStateID::CombinedSessionState,
                ];
                let now = states.map(|s| {
                    let down = (0x36..=0x3f).filter(|k| CGEventSource::key_state(s, *k));
                    let down: Vec<u16> = down.collect();
                    let flags = CGEventSource::flags_state(s).0;
                    (
                        down.contains(&0x3f),
                        flags & CGEventFlags::MaskSecondaryFn.0 != 0,
                    )
                });
                let now = format!("{now:?}");
                if now != last {
                    println!(
                        "  ## {} Fn is (down, in the flags): devices, session {now}",
                        clock()
                    );
                    last = now;
                }
                std::thread::sleep(Duration::from_millis(3));
            }
        });
    }

    unsafe extern "C-unwind" fn hear(
        _: CGEventTapProxy,
        kind: CGEventType,
        event: NonNull<CGEvent>,
        about: *mut c_void,
    ) -> *mut CGEvent {
        let e = unsafe { event.as_ref() };
        let name = unsafe { *about.cast::<&'static str>() };
        let get = |f| CGEvent::integer_value_field(Some(e), f);
        let code = get(CGEventField::KeyboardEventKeycode);
        let flags = CGEvent::flags(Some(e));
        // Arrows and the like say that by themselves.
        let known = (0x72..=0x7e).contains(&code);
        if code == 0x3f || flags.contains(CGEventFlags::MaskSecondaryFn) && !known {
            println!(
                "  ## {} {name}: kind {} key {code:x} flags {:x} from program {} state {} mark {:x}",
                clock(),
                kind.0,
                flags.0,
                get(CGEventField::EventSourceUnixProcessID),
                get(CGEventField::EventSourceStateID),
                get(CGEventField::EventSourceUserData)
            );
        }
        let _ = null_mut::<u8>();
        event.as_ptr()
    }

    unsafe extern "C-unwind" fn lets_pass(
        _: CGEventTapProxy,
        _: CGEventType,
        event: NonNull<CGEvent>,
        _: *mut c_void,
    ) -> *mut CGEvent {
        event.as_ptr()
    }

    /// Whether keys get lost when something that listens to them comes or goes.
    pub fn measure(d: &mut Desk) {
        use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
        d.end();
        const KEY: u16 = 0x69;
        let states = [
            CGEventSourceStateID::HIDSystemState,
            CGEventSourceStateID::CombinedSessionState,
        ];
        let count = move || {
            states.map(|s| {
                [CGEventType::KeyDown, CGEventType::KeyUp]
                    .map(|k| CGEventSource::counter_for_event_type(s, k))
            })
        };
        for (what, how) in [
            ("nobody listens", 0),
            ("one that stays", 1),
            ("comes and goes", 2),
            ("comes, is asked to stop by another thread, and goes", 3),
            ("comes, is turned off, hears what is left, and goes", 4),
            ("is turned on and off", 5),
        ] {
            d.note.clear();
            let (before, ends) = (count(), std::sync::Arc::new(AtomicBool::new(false)));
            let over = ends.clone();
            let ear = std::thread::spawn(move || {
                let mode = unsafe { kCFRunLoopDefaultMode }.unwrap();
                let open = || {
                    let mask = 1 << CGEventType::KeyDown.0 | 1 << CGEventType::KeyUp.0;
                    let port = unsafe {
                        CGEvent::tap_create(
                            CGEventTapLocation::SessionEventTap,
                            CGEventTapPlacement::HeadInsertEventTap,
                            CGEventTapOptions::Default,
                            mask,
                            Some(lets_pass),
                            null_mut(),
                        )
                    }
                    .unwrap();
                    let source = CFMachPort::new_run_loop_source(None, Some(&port), 0).unwrap();
                    CFRunLoop::current()
                        .unwrap()
                        .add_source(Some(&source), Some(mode));
                    CGEvent::tap_enable(&port, true);
                    (port, source)
                };
                let hear = |ms: f64| {
                    let start = Instant::now();
                    while start.elapsed().as_secs_f64() * 1000.0 < ms {
                        CFRunLoop::run_in_mode(Some(mode), 0.0005, true);
                    }
                };
                let close =
                    |(port, source): (CFRetained<CFMachPort>, CFRetained<CFRunLoopSource>)| {
                        CGEvent::tap_enable(&port, false);
                        if how == 4 {
                            hear(1.5);
                        }
                        CFRunLoop::current()
                            .unwrap()
                            .remove_source(Some(&source), Some(mode));
                        port.invalidate();
                    };
                let mut n = 0;
                let mut one = (how == 1 || how == 5).then(open);
                while !over.load(SeqCst) {
                    let ms = 1.0 + f64::from(n * 7 % 10) * 0.4;
                    n += 1;
                    match how {
                        0 => rest(5),
                        1 => hear(5.0),
                        5 => {
                            let port = &one.as_ref().unwrap().0;
                            CGEvent::tap_enable(port, false);
                            hear(0.5);
                            CGEvent::tap_enable(port, true);
                            hear(ms);
                        }
                        3 => {
                            let all = open();
                            struct Here(CFRetained<CFRunLoop>);
                            unsafe impl Send for Here {}
                            let here = Here(CFRunLoop::current().unwrap());
                            let stop = std::thread::spawn(move || {
                                let here = here;
                                std::thread::sleep(Duration::from_micros((ms * 1000.0) as u64));
                                here.0.stop();
                            });
                            CFRunLoop::run_in_mode(Some(mode), 0.1, false);
                            close(all);
                            stop.join().unwrap();
                        }
                        _ => {
                            let all = open();
                            hear(ms);
                            close(all);
                        }
                    }
                }
                one.take().map(close);
                n
            });
            let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState);
            let (start, mut posted) = (Instant::now(), 0);
            while start.elapsed() < Duration::from_secs(5) {
                for down in [true, false] {
                    let e = CGEvent::new_keyboard_event(source.as_deref(), KEY, down).unwrap();
                    CGEvent::post(CGEventTapLocation::HIDEventTap, Some(&e));
                    std::thread::sleep(Duration::from_micros(700));
                }
                posted += 1;
            }
            rest(300);
            ends.store(true, SeqCst);
            let n = ear.join().unwrap();
            rest(300);
            let now = count();
            let by = [0, 1].map(|s| [0, 1].map(|k| now[s][k].wrapping_sub(before[s][k])));
            let down = states.map(|s| CGEventSource::key_state(s, KEY));
            println!(
                "  {what} ({n} times): {posted} pressed; down and up for the devices {:?}, for the \
                 session {:?}; the window heard {}; still down: {down:?}",
                by[0],
                by[1],
                d.note.count("key 0x69"),
            );
        }
        // Whatever is left down goes up.
        press("a", true);
        press("a", false);
        d.begin();
    }
}
