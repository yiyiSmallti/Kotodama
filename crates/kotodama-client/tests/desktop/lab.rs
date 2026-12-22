//! TEMPORARY: what input methods and browsers do on the real thing.

use crate::desk::*;

pub fn main(d: &mut Desk) {
    with_words(d, |d| {
        d.run(&[("measure", system::measure)]);
        for _ in 0..3 {
            d.run(CHINESE);
        }
    });
}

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
            "  {what}: front {:?} {:?} {:?}, flags {:x}, focus {:?}, capture {:?}, menu {:?}, open {:x?} \
             conversion {:x?}; by the window: open {:x?} conversion {:x?}",
            w,
            name(w),
            title(w),
            i.flags,
            name(i.hwndFocus),
            name(i.hwndCapture),
            name(i.hwndMenuOwner),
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
        for (focus, ms) in [
            (false, 0),
            (true, 0),
            (true, 5),
            (true, 10),
            (true, 20),
            (true, 40),
            (true, 80),
            (true, 160),
        ] {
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
        browser(page);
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

    fn explorer() {
        let before = all();
        unsafe { SetCursorPos(500, 600) };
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

    fn browser(page: HWND) {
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
                look_at(w, page);
            }
            unsafe { PostMessageW(w, WM_CLOSE, 0, 0) };
            nap(800);
            let _ = child.kill();
        }
    }

    fn look_at(w: HWND, page: HWND) {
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
        let _ = null::<u8>();
    }
}

#[cfg(target_os = "macos")]
mod system {
    use std::time::{Duration, Instant};

    use objc2_core_foundation::*;

    use crate::desk::*;

    /// What the client believes.
    fn composes() -> bool {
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

    pub fn measure(d: &mut Desk) {
        d.end();
        // A thread that has nothing to do with the main one, as in the client.
        let watch = std::thread::spawn(|| {
            let start = Instant::now();
            let mut last = None;
            let (mut n, mut longest) = (0, Duration::ZERO);
            while start.elapsed() < Duration::from_secs(12) {
                let begun = Instant::now();
                let now = composes();
                longest = longest.max(begun.elapsed());
                n += 1;
                if last != Some(now) {
                    println!("  {:?}: it composes: {now}", start.elapsed());
                    last = Some(now);
                }
                rest(20);
            }
            println!("  asked {n} times, {longest:?} at most");
        });
        rest(1000);
        for (what, script) in [
            ("off", "com.apple.keylayout.US"),
            ("on", "com.apple.inputmethod.SCIM.ITABC"),
        ] {
            let begun = Instant::now();
            let r = again(&["select", script]).output().unwrap();
            println!(
                "  switched {what} within {:?}: {}",
                begun.elapsed(),
                String::from_utf8_lossy(&r.stdout)
            );
            rest(3000);
        }
        watch.join().unwrap();
        d.begin();
    }
}
