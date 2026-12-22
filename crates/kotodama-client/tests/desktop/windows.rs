//! Windows: a program with a button and a text field, and the user's hands.

use std::fmt::Write;
use std::mem::{size_of, zeroed};
use std::os::windows::process::CommandExt;
use std::process::Command;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, Ordering::SeqCst};
use std::sync::Mutex;
use std::time::Duration;

use windows_sys::core::w;
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::*;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

/// The key for shortcuts.
pub const MAIN: &str = "ctrl";

pub fn prepare(c: &mut Command) {
    c.creation_flags(CREATE_NO_WINDOW);
}

pub fn cursor() -> (i32, i32) {
    let mut at = POINT { x: 0, y: 0 };
    unsafe { GetCursorPos(&mut at) };
    (at.x, at.y)
}

fn send(input: INPUT) {
    let n = unsafe { SendInput(1, &input, size_of::<INPUT>() as i32) };
    assert_eq!(n, 1, "{}", std::io::Error::last_os_error());
}

fn mouse(flags: MOUSE_EVENT_FLAGS, (dx, dy): (i32, i32)) {
    let mut input: INPUT = unsafe { zeroed() };
    input.r#type = INPUT_MOUSE;
    input.Anonymous.mi.dwFlags = flags;
    input.Anonymous.mi.dx = dx;
    input.Anonymous.mi.dy = dy;
    send(input);
}

pub fn push(by: (i32, i32)) {
    mouse(MOUSEEVENTF_MOVE, by);
}

pub fn button(down: bool) {
    let flag = [MOUSEEVENTF_LEFTUP, MOUSEEVENTF_LEFTDOWN][usize::from(down)];
    mouse(flag, (0, 0));
}

pub fn press(key: &str, down: bool) {
    let vk = match key {
        "shift" => VK_LSHIFT,
        "ctrl" => VK_LCONTROL,
        "escape" => VK_ESCAPE,
        "space" => VK_SPACE,
        c => unsafe { VkKeyScanW(c.encode_utf16().next().unwrap()) as u16 & 0xff },
    };
    let mut input: INPUT = unsafe { zeroed() };
    input.r#type = INPUT_KEYBOARD;
    input.Anonymous.ki.wVk = vk;
    input.Anonymous.ki.wScan = unsafe { MapVirtualKeyW(vk.into(), MAPVK_VK_TO_VSC) as u16 };
    input.Anonymous.ki.dwFlags = if down { 0 } else { KEYEVENTF_KEYUP };
    send(input);
}

/// What there is on the screen, for those who have only the log.
pub fn inventory() {
    unsafe extern "system" fn one(w: HWND, _: LPARAM) -> windows_sys::core::BOOL {
        unsafe {
            if IsWindowVisible(w) != 0 {
                let mut r = RECT::default();
                GetWindowRect(w, &mut r);
                let (thread, pid) = thread(w);
                println!(
                    "  {:?} {:?} {:?} thread {thread} program {pid} style {:x} at {} {} size {} {}",
                    w,
                    name(w),
                    title(w),
                    GetWindowLongW(w, GWL_EXSTYLE),
                    r.left,
                    r.top,
                    r.right - r.left,
                    r.bottom - r.top
                );
            }
        }
        1
    }
    unsafe { EnumWindows(Some(one), 0) };
    state();
}

fn thread(w: HWND) -> (u32, u32) {
    let mut pid = 0;
    let t = unsafe { GetWindowThreadProcessId(w, &mut pid) };
    (t, pid)
}

fn name(w: HWND) -> String {
    let mut t = [0; 200];
    let n = unsafe { GetClassNameW(w, t.as_mut_ptr(), 200) };
    String::from_utf16_lossy(&t[..n as usize])
}

fn title(w: HWND) -> String {
    let mut t = [0; 200];
    let n = unsafe { GetWindowTextW(w, t.as_mut_ptr(), 200) };
    String::from_utf16_lossy(&t[..n as usize])
}

/// TEMPORARY: what can be known of the input method of the window in front.
fn state() {
    use windows_sys::Win32::UI::Input::Ime::ImmGetDefaultIMEWnd;
    unsafe {
        let front = GetForegroundWindow();
        let (t, _) = thread(front);
        let mut info: GUITHREADINFO = zeroed();
        info.cbSize = size_of::<GUITHREADINFO>() as u32;
        GetGUIThreadInfo(t, &mut info);
        let ime = ImmGetDefaultIMEWnd(front);
        let ask = |what: usize| {
            let mut r = 0;
            let ok = SendMessageTimeoutW(ime, 0x283, what, 0, SMTO_ABORTIFHUNG, 200, &mut r);
            (ok != 0).then_some(r)
        };
        println!(
            "  front {:?} {:?} layout {:?} flags {:x} focus {:?} {:?} caret {:?} ime {:?} {:?} \
             conversion {:x?} sentence {:x?} open {:x?}",
            front,
            title(front),
            GetKeyboardLayout(t),
            info.flags,
            info.hwndFocus,
            name(info.hwndFocus),
            info.hwndCaret,
            ime,
            name(ime),
            ask(1),
            ask(3),
            ask(5),
        );
    }
}

/// TEMPORARY
pub fn pinyin(what: &str) {
    if what == "which" {
        return state();
    }
    let list = match what {
        "on" => "'zh-Hans-CN','en-US'",
        _ => "'en-US'",
    };
    let script = format!(
        "Set-WinUserLanguageList {list} -Force; Start-Sleep 2; \
         Get-WinUserLanguageList | Format-List LanguageTag, InputMethodTips"
    );
    let r = Command::new("powershell")
        .args(["-NoProfile", "-Command", &script])
        .output()
        .unwrap();
    println!("{}", String::from_utf8_lossy(&r.stdout));
    println!("{}", String::from_utf8_lossy(&r.stderr));
}

/// TEMPORARY: how else one could write.
pub const WAYS: &[crate::desk::Way] = &[
    ("packets", |t| {
        for unit in t.encode_utf16() {
            for flags in [KEYEVENTF_UNICODE, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP] {
                let mut input: INPUT = unsafe { zeroed() };
                input.r#type = INPUT_KEYBOARD;
                input.Anonymous.ki.wScan = unit;
                input.Anonymous.ki.dwFlags = flags;
                send(input);
            }
        }
    }),
    ("keys", |t| {
        for c in t.chars().filter(char::is_ascii) {
            press(&c.to_string(), true);
            press(&c.to_string(), false);
        }
    }),
];

/// Does something while pictures of the screen show it as the user sees it.
#[cfg(feature = "overlay")]
pub fn as_seen<T>(f: impl FnOnce() -> T) -> T {
    let mark = |all: u32| {
        let mut w = null_mut();
        loop {
            w = unsafe { FindWindowExW(null_mut(), w, w!("kotodama"), null()) };
            if w.is_null() {
                break;
            }
            unsafe { SetWindowDisplayAffinity(w, all) };
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    mark(WDA_NONE);
    let r = f();
    mark(WDA_EXCLUDEFROMCAPTURE);
    r
}

/// How long this program has kept a processor busy.
#[cfg(feature = "overlay")]
pub fn effort() -> Duration {
    let mut t: [FILETIME; 4] = unsafe { zeroed() };
    let [a, b, c, d] = &mut t;
    unsafe { GetProcessTimes(GetCurrentProcess(), a, b, c, d) };
    let ticks = |t: &FILETIME| u64::from(t.dwHighDateTime) << 32 | u64::from(t.dwLowDateTime);
    Duration::from_nanos(100 * (ticks(&t[2]) + ticks(&t[3])))
}

static FIELD: AtomicPtr<core::ffi::c_void> = AtomicPtr::new(null_mut());
static TEXT: Mutex<Vec<u16>> = Mutex::new(Vec::new());
/// All of the text is selected.
static ALL: AtomicBool = AtomicBool::new(false);
static CHANGED: AtomicBool = AtomicBool::new(false);
static SLOW: AtomicU64 = AtomicU64::new(0);
const CLEAR: u32 = WM_APP;

fn told() -> String {
    let t = String::from_utf16_lossy(&TEXT.lock().unwrap());
    format!("text {}", t.replace('\n', "\\n"))
}

/// The modifiers that are down.
fn with(ctrl: bool, shift: bool) -> String {
    let mut s = String::new();
    for (on, name) in [(ctrl, "ctrl"), (shift, "shift")] {
        if on {
            let _ = write!(s, " {name}");
        }
    }
    s
}

fn tell(m: u32, w: WPARAM, l: LPARAM) {
    let what = match m {
        WM_LBUTTONDOWN => "down",
        WM_LBUTTONUP => "up",
        WM_LBUTTONDBLCLK => "double",
        WM_RBUTTONDOWN => "right down",
        WM_RBUTTONUP => "right up",
        WM_MOUSEMOVE if w & 1 != 0 => "drag",
        WM_MOUSEWHEEL => return println!("wheel {}", -i32::from((w >> 16) as i16) / 120),
        WM_KEYDOWN | WM_SYSKEYDOWN if w != VK_PACKET as usize => {
            let name = match w as u16 {
                VK_ESCAPE => "escape".into(),
                vk => format!("{vk:#x}"),
            };
            let again = if l >> 30 & 1 != 0 { " again" } else { "" };
            let down = |vk: u16| unsafe { GetKeyState(vk.into()) } < 0;
            let with = with(down(VK_CONTROL), down(VK_SHIFT));
            return println!("key {name}{with}{again}");
        }
        _ => return,
    };
    let with = with(w & 8 != 0, w & 4 != 0);
    println!("{what} {} {}{with}", l as i16, (l >> 16) as i16);
}

unsafe extern "system" fn field(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    // Its own places are of no interest.
    if matches!(m, WM_KEYDOWN | WM_SYSKEYDOWN) {
        tell(m, w, l);
    }
    unsafe {
        match m {
            WM_LBUTTONDOWN => {
                SetFocus(h);
                ALL.store(false, SeqCst);
            }
            WM_CHAR => {
                let all = ALL.swap(w == 1, SeqCst);
                let mut t = TEXT.lock().unwrap();
                match w as u16 {
                    1 => {}
                    c => {
                        if all {
                            t.clear();
                        }
                        match c {
                            8 if !all => drop(t.pop()),
                            13 => t.push(10),
                            c if c >= 32 => t.push(c),
                            _ => {}
                        }
                        CHANGED.store(true, SeqCst);
                    }
                }
                drop(t);
                std::thread::sleep(Duration::from_millis(SLOW.load(SeqCst)));
                InvalidateRect(h, null(), 1);
                return 0;
            }
            WM_PAINT => {
                let mut t: Vec<u16> = {
                    let t = TEXT.lock().unwrap();
                    t[t.len().saturating_sub(300)..].to_vec()
                };
                t.push(0);
                let mut p = zeroed();
                let mut r = zeroed();
                let dc = BeginPaint(h, &mut p);
                GetClientRect(h, &mut r);
                DrawTextW(dc, t.as_mut_ptr(), -1, &mut r, DT_WORDBREAK | DT_NOPREFIX);
                EndPaint(h, &p);
                return 0;
            }
            _ => {}
        }
        DefWindowProcW(h, m, w, l)
    }
}

unsafe extern "system" fn all(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    tell(m, w, l);
    unsafe {
        match m {
            WM_ACTIVATE => {
                let on = w & 0xffff != 0;
                println!("{}", if on { "front" } else { "back" });
                if on {
                    SetFocus(FIELD.load(SeqCst));
                }
                return 0;
            }
            WM_COMMAND => match w & 0xffff {
                1 => println!("pressed"),
                n if n > 100 => println!("chosen {}", n - 100),
                _ => {}
            },
            WM_CONTEXTMENU => {
                println!("menu");
                let menu = CreatePopupMenu();
                for (i, name) in [w!("One"), w!("Two"), w!("Three")].into_iter().enumerate() {
                    AppendMenuW(menu, MF_STRING, 101 + i, name);
                }
                let (x, y) = (l as i16, (l >> 16) as i16);
                TrackPopupMenu(menu, TPM_RIGHTBUTTON, x.into(), y.into(), 0, h, null());
                DestroyMenu(menu);
                return 0;
            }
            CLEAR => {
                TEXT.lock().unwrap().clear();
                ALL.store(false, SeqCst);
                InvalidateRect(FIELD.load(SeqCst), null(), 1);
                println!("clear");
                return 0;
            }
            WM_DESTROY => PostQuitMessage(0),
            _ => {}
        }
        DefWindowProcW(h, m, w, l)
    }
}

/// Opens a window, and tells what happens to it.
pub fn window(args: &[String]) {
    let n: Vec<i32> = args[1..].iter().map(|a| a.parse().unwrap()).collect();
    SLOW.store(n[2] as u64, SeqCst);
    kotodama_client::hand::prepare();
    let title: Vec<u16> = args[0].encode_utf16().chain([0]).collect();
    unsafe {
        let me = GetModuleHandleW(null());
        for (name, proc) in [(w!("all"), all as _), (w!("field"), field as _)] {
            let class = WNDCLASSW {
                style: CS_DBLCLKS,
                lpfnWndProc: Some(proc),
                hInstance: me,
                hCursor: LoadCursorW(null_mut(), IDC_ARROW),
                hbrBackground: GetSysColorBrush(COLOR_WINDOW),
                lpszClassName: name,
                ..zeroed()
            };
            assert_ne!(RegisterClassW(&class), 0);
        }
        let open = |class, title, style, x, y, w, h, parent, id: usize| {
            let id = id as HMENU;
            CreateWindowExW(0, class, title, style, x, y, w, h, parent, id, me, null())
        };
        let style = WS_OVERLAPPEDWINDOW;
        let none = null_mut();
        let window = open(
            w!("all"),
            title.as_ptr(),
            style,
            n[0],
            n[1],
            460,
            400,
            none,
            0,
        );
        let style = WS_CHILD | WS_VISIBLE;
        let button = w!("BUTTON");
        open(button, w!("Press"), style, 10, 10, 80, 28, window, 1);
        let style = style | WS_BORDER;
        let f = open(w!("field"), null(), style, 10, 50, 420, 150, window, 2);
        FIELD.store(f, SeqCst);
        ShowWindow(window, SW_SHOW);
        UpdateWindow(window);

        let to = window as usize;
        std::thread::spawn(move || {
            for _ in std::io::stdin().lines().map_while(Result::ok) {
                PostMessageW(to as HWND, CLEAR, 0, 0);
            }
        });
        let mut at = POINT { x: 0, y: 0 };
        ClientToScreen(window, &mut at);
        println!("at {} {}", at.x, at.y);
        let mut m = zeroed();
        loop {
            // All that has come is written.
            if PeekMessageW(&mut m, null_mut(), 0, 0, PM_NOREMOVE) == 0
                && CHANGED.swap(false, SeqCst)
            {
                println!("{}", told());
            }
            if GetMessageW(&mut m, null_mut(), 0, 0) <= 0 {
                return;
            }
            TranslateMessage(&m);
            DispatchMessageW(&m);
        }
    }
}
