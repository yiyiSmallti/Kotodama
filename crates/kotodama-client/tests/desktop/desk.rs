//! What the two of them do, and what must come of it.

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::thread::sleep;
use std::time::{Duration, Instant};

use kotodama_client::capture::{NativeScreen, ScreenSource};
use kotodama_client::executor::{Executor, FrameHint, Rig};
use kotodama_client::hand::{self, Realm};
use kotodama_client::input::{InputDriver, NativeDriver};
use kotodama_client::keep_off::KeepOff;
use kotodama_client::takeover::{spawn_poller, Takeover, TakeoverConfig, Trip};
use kotodama_client::watch::{Unwatched, Watch};
use kotodama_media::{encode_jpeg, RawFrame, SessionClock};
use kotodama_proto::{
    Action, ActionResult, ActionStatus, CropInfo, MouseButton, Point, ScrollDirection, Size,
    StreamGeometry,
};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver};

use crate::system;

/// What there is in each window, and where: a button, a field to write in, and nothing.
pub const BUTTON: (i32, i32) = (50, 24);
pub const FIELD: (i32, i32) = (200, 100);
pub const BLANK: (i32, i32) = (120, 280);

pub type Test = fn(&mut Desk);
pub const TESTS: &[(&str, Test)] = &[
    ("a click", a_click),
    ("a click with a key", a_click_with_a_key),
    ("a double click, a drag and the wheel", more_of_the_mouse),
    ("all kinds of letters", letters),
    ("keys", keys),
    ("a menu", a_menu),
    ("a menu while the user writes", a_menu_and_a_writer),
    ("a watcher begins to write", a_watcher_writes),
    ("somebody who writes all the time", a_writer),
    ("a slow program", a_slow_program),
    ("the user drags something", the_user_drags),
    ("the user holds shift", the_user_holds_shift),
    ("a watcher presses Esc", a_watcher_stops_it),
    ("a writer presses Esc", a_writer_goes_on),
    ("the user has a menu open", the_user_has_a_menu),
    ("windows to keep off", windows_to_keep_off),
];

pub fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("window") => return system::window(&args[1..]),
        Some("hands") => return hands(&args[1]),
        Some("pinyin") => return system::pinyin(),
        _ => {}
    }
    if std::env::var_os("KOTODAMA_DESKTOP").is_none() {
        println!("skipped: this takes mouse and keyboard; KOTODAMA_DESKTOP=1 lets it");
        return;
    }
    tracing_subscriber::fmt()
        .with_env_filter(std::env::var("RUST_LOG").unwrap_or("warn".into()))
        .init();
    hand::prepare();
    let (page, note) = windows();
    let mut d = Desk {
        page,
        note,
        watch: Arc::new(Unwatched),
        glide: false,
        model: None,
        hands: None,
    };
    d.run(TESTS);
    println!("--- with an input method ---");
    with_words(&mut d, |d| d.run(CHINESE));
    #[cfg(feature = "overlay")]
    let d = crate::shown::main(d);
    let n = WRONG.load(SeqCst);
    println!("{n} things went wrong");
    if n > 0 {
        system::inventory();
        match NativeScreen::open(None).and_then(|mut s| s.capture()) {
            Ok(f) => print("all", &f, 2),
            Err(e) => println!("no picture: {e:#}"),
        }
    }
    drop(d);
    std::process::exit(i32::from(n > 0));
}

/// The mouse of the model comes and goes within a moment, and it clicks where it should.
fn a_click(d: &mut Desk) {
    let was = system::cursor();
    d.click(BLANK);
    d.page.expect(&format!("down {} {}", BLANK.0, BLANK.1));
    d.page.expect(&format!("up {} {}", BLANK.0, BLANK.1));
    is_at(was);
    d.click(BUTTON);
    d.page.expect("pressed");
    is_at(was);
}

fn a_click_with_a_key(d: &mut Desk) {
    const MAIN: &str = system::MAIN;
    d.act(click(d.page.at(BLANK), MouseButton::Left, 1, &[MAIN]));
    d.page
        .expect(&format!("down {} {} {MAIN}", BLANK.0, BLANK.1));
    check(!d.note.has("key"), "the user's window hears of no key");
}

fn more_of_the_mouse(d: &mut Desk) {
    let was = system::cursor();
    d.act(click(d.page.at(BLANK), MouseButton::Left, 2, &[]));
    d.page.expect(&format!("double {} {}", BLANK.0, BLANK.1));
    let to = (BLANK.0 + 150, BLANK.1 + 40);
    d.act(Action::Drag {
        from: d.page.at(BLANK),
        to: d.page.at(to),
        modifiers: vec![],
    });
    d.page.expect("drag");
    d.page.expect(&format!("up {} {}", to.0, to.1));
    d.act(Action::Scroll {
        at: Some(d.page.at(BLANK)),
        direction: ScrollDirection::Down,
        amount: 3,
    });
    rest(200);
    let all = d.page.heard();
    let turned = all.iter().filter_map(|l| l.strip_prefix("wheel "));
    let n: i32 = turned.map(|n| n.parse::<i32>().unwrap()).sum();
    check(n == 3, &format!("{n} notches down"));
    if n != 3 {
        d.page.tell();
        d.note.tell();
    }
    is_at(was);
}

fn letters(d: &mut Desk) {
    const ALL: &str = "Grüße, 世界！😀 (a_B) {x} \"q\" ~ é\nñ";
    d.click(FIELD);
    d.write(ALL);
    d.page.reads(ALL);
}

fn keys(d: &mut Desk) {
    d.click(FIELD);
    d.write("This goes.");
    d.key(&format!("{}+a", system::MAIN));
    d.write("abc");
    d.key("backspace");
    d.key("shift+d");
    d.act(Action::HoldKey {
        combo: "x".into(),
        duration_ms: 1000,
    });
    rest(300);
    let text = d.page.text();
    let held = text.strip_prefix("abD").unwrap_or_default();
    check(
        held.len() > 5 && held.chars().all(|c| c == 'x'),
        &format!("a key that is held repeats itself: {text:?}"),
    );
}

fn a_menu(d: &mut Desk) {
    d.menu();
    d.key("down");
    d.key("down");
    d.key("return");
    d.page.expect("chosen 2");
}

fn a_menu_and_a_writer(d: &mut Desk) {
    d.hands("type I write");
    d.join();
    // It stays open while they think about how to go on.
    d.menu();
    d.key("down");
    d.key("return");
    d.page.expect("chosen 1");
    d.hands("type  and go on.");
    d.join();
    d.note.reads("I write and go on.");
}

const MODEL: &str = "The model writes this, and it takes its time to get it done. ";

fn a_watcher_writes(d: &mut Desk) {
    d.click(FIELD);
    d.hands("wait 200; type Mine; wait 300; type  and MORE.");
    d.write(&MODEL.repeat(12));
    d.join();
    d.page.reads(&MODEL.repeat(12));
    d.note.reads("Mine and MORE.");
    check(!d.note.has("again"), "none of the keys seems to be held");
}

fn a_writer(d: &mut Desk) {
    const TEXT: &str = "I have a letter to write, and do not look at the Model at all.";
    d.hands(&format!("type {TEXT}"));
    rest(500);
    for _ in 0..4 {
        d.click(FIELD);
        d.write(MODEL);
        d.click(BUTTON);
    }
    d.join();
    d.page.reads(&MODEL.repeat(4));
    check(d.page.count("pressed") == 4, "the button, four times");
    d.note.reads(TEXT);
}

fn a_slow_program(d: &mut Desk) {
    let slow = Window::open("Slow", (20, 30), 8);
    let page = std::mem::replace(&mut d.page, slow);
    // It came to the front.
    d.begin();
    a_writer(d);
    d.page = page;
}

fn the_user_drags(d: &mut Desk) {
    let (from, to) = (d.note.on((40, 260)), d.note.on((300, 300)));
    d.hands(&format!(
        "move {} {}; down; move {} {}; wait 500; up",
        from.0, from.1, to.0, to.1
    ));
    rest(400);
    d.click(BUTTON);
    d.join();
    d.page.expect("pressed");
    check(d.note.count("up ") == 1, "they let go when they want to");
    is_at(to);
}

fn the_user_holds_shift(d: &mut Desk) {
    d.hands("press shift; wait 900; release shift");
    rest(200);
    d.click(BLANK);
    d.join();
    d.page.expect(&format!("down {} {}", BLANK.0, BLANK.1));
    check(!d.page.has("shift"), "the model clicks without it");
}

fn a_watcher_stops_it(d: &mut Desk) {
    d.click(FIELD);
    d.hands("wait 300; key escape");
    let all = MODEL.repeat(40);
    let result = d.model().submit(text(&all), None);
    d.join();
    let trip = d.model().trips.try_recv().ok();
    println!(
        "  typing ended with {:?} {:?}, trip {trip:?}",
        result.status, result.error
    );
    check(
        result.status == ActionStatus::Cancelled,
        "Esc stops the model",
    );
    check(trip == Some(Trip::Escape), "the local kill switch saw Esc");
    check(!d.page.has("key escape"), "its window hears of no Esc");
    check(!d.note.has("key escape"), "nor does the user's");
}

fn a_writer_goes_on(d: &mut Desk) {
    d.click(FIELD);
    d.hands("type I write; key escape; type  more");
    d.write(&MODEL.repeat(8));
    d.join();
    d.note.expect("key escape");
    d.note.reads("I write more");
}

fn the_user_has_a_menu(d: &mut Desk) {
    let at = d.note.on(BLANK);
    d.hands(&format!(
        "move {} {}; right; wait 1500; key down; key return",
        at.0, at.1
    ));
    rest(1000);
    d.click(BUTTON);
    // It had to wait until they were done.
    d.note.expect("chosen 1");
    d.join();
    d.page.expect("pressed");
}

/// Nothing gets into a protected window, whichever mouse the model has, and all else still works.
fn windows_to_keep_off(d: &mut Desk) {
    for real in [false, true] {
        println!("  {} mouse", if real { "the user's" } else { "its own" });
        d.guard(d.page.program.id(), real);
        let (page, note) = (d.page.at(BLANK), d.note.at(BLANK));
        d.refused(click(d.page.at(BUTTON), MouseButton::Left, 1, &[]));
        d.refused(click(page, MouseButton::Right, 1, &[]));
        d.refused(Action::Scroll {
            at: Some(page),
            direction: ScrollDirection::Down,
            amount: 1,
        });
        d.refused(Action::Drag {
            from: note,
            to: page,
            modifiers: vec![],
        });
        rest(300);
        let news = |l: &String| !l.starts_with("clear") && !l.starts_with("text");
        let heard: Vec<_> = d.page.heard().into_iter().filter(news).collect();
        check(heard.is_empty(), &format!("Page hears nothing: {heard:?}"));
        d.act(click(note, MouseButton::Left, 1, &[]));
        d.note.expect(&format!("down {} {}", BLANK.0, BLANK.1));

        // Now the keyboard is in the protected window: the user is there.
        let at = d.note.on(FIELD);
        d.hands(&format!("move {} {}; click", at.0, at.1));
        d.join();
        d.page.clear();
        d.note.clear();
        d.guard(d.note.program.id(), real);
        d.refused(text("no"));
        d.refused(Action::Key {
            combo: "return".into(),
            repeat: 1,
        });
        // With a window of its own it can write, though the user stays there.
        d.click(FIELD);
        d.write("yes");
        d.page.reads("yes");
        d.act(click(page, MouseButton::Left, 2, &[]));
        d.page.expect(&format!("double {} {}", BLANK.0, BLANK.1));
        check(d.note.text().is_empty(), "nothing is written in Note");
        let at = d.note.on(FIELD);
        d.hands(&format!("move {} {}; click", at.0, at.1));
        d.join();
        d.page.clear();
        d.note.clear();
    }
}

/// Where letters become words.
pub const CHINESE: &[(&str, Test)] = &[
    ("the model writes among words", the_model_among_words),
    ("the user looks for a word", the_user_looks_for_a_word),
    (
        "a watcher begins to write Chinese",
        a_watcher_writes_chinese,
    ),
    ("somebody who writes Chinese", a_writer_of_chinese),
];

/// The one that the model works with, and the user's.
fn windows() -> (Window, Window) {
    let page = Window::open("Page", (20, 30), 0);
    let note = Window::open("Note", (520, 60), 0);
    // It may take a moment until they can be clicked.
    rest(500);
    (page, note)
}

/// Turns an input method on for as long as this takes. It takes letters from the keyboard, and
/// writes the words that they stand for.
pub fn with_words(d: &mut Desk, f: impl FnOnce(&mut Desk)) {
    let mut helper = again(&["pinyin"]).spawn().unwrap();
    let mut told = BufReader::new(helper.stdout.take().unwrap()).lines();
    let on = told.by_ref().map_while(Result::ok).find(|l| {
        println!("  {l}");
        l == "on" || l.starts_with("none")
    });
    if on.as_deref() == Some("on") {
        let works = (0..6).any(|_| {
            // Programs may get to know of it only when they start, and on macOS not even all of
            // them do. And it may take its time to start itself.
            (d.page, d.note) = windows();
            d.begin();
            d.hands("type nihao; key space");
            d.end();
            let is = d.note.text();
            println!("  nihao is {is:?}");
            is == "你好"
        });
        match works {
            true => f(d),
            false => println!("skipped: it does nothing"),
        }
    }
    // It goes when there is nobody left to talk to.
    drop(helper.stdin.take());
    told.map_while(Result::ok).for_each(|l| println!("  {l}"));
    let _ = helper.wait();
    (d.page, d.note) = windows();
}

fn the_model_among_words(d: &mut Desk) {
    d.click(FIELD);
    d.write("hello, world. 世界 ok");
    d.key("a");
    d.key("shift+b");
    d.key("b");
    d.key("backspace");
    d.write("!");
    d.page.reads("hello, world. 世界 okaB!");
}

fn the_user_looks_for_a_word(d: &mut Desk) {
    d.hands("type nihao; wait 2500; key space; wait 200; type shijie; key space");
    rest(1200);
    d.click(BUTTON);
    // Otherwise the letters would have stayed what they are.
    check(d.note.text().starts_with("你好"), "the model waits for it");
    d.join();
    d.page.expect("pressed");
    d.note.reads("你好世界");
}

fn a_watcher_writes_chinese(d: &mut Desk) {
    d.click(FIELD);
    d.hands("wait 300; type nihao; key space; wait 200; type shijie; key space");
    d.write(&MODEL.repeat(10));
    d.join();
    d.page.reads(&MODEL.repeat(10));
    d.note.reads("你好世界");
}

fn a_writer_of_chinese(d: &mut Desk) {
    // They take a breath after every word, and never a break.
    const WORDS: &str = "type nihao; key space; wait 120; type shijie; key space; wait 120; ";
    d.hands(WORDS.repeat(12).trim_end_matches("; "));
    rest(300);
    let mut beside = 0;
    for _ in 0..3 {
        d.click(FIELD);
        d.write(MODEL);
        d.click(BUTTON);
        beside += usize::from(d.is_at_it());
    }
    check(
        beside > 0,
        &format!("{beside} of 3 rounds beside somebody who writes"),
    );
    d.join();
    d.page.reads(&MODEL.repeat(3));
    check(d.page.count("pressed") == 3, "the button, three times");
    d.note.reads(&"你好世界".repeat(12));
}

/// Prints a picture, for those who have only the log. `less`: how much smaller.
pub fn print(name: &str, frame: &RawFrame, less: u32) {
    let s = frame.size();
    let size = Size::new(s.width / less, s.height / less);
    let quality = if less > 1 { 50 } else { 90 };
    let jpeg = encode_jpeg(&frame.to_rgb_scaled(size), quality);
    const ALL: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let base64: String = jpeg
        .chunks(3)
        .flat_map(|c| {
            let n = (0..3).fold(0, |n, i| n << 8 | usize::from(*c.get(i).unwrap_or(&0)));
            let at = move |i: usize| char::from(ALL[n >> (18 - 6 * i) & 63]);
            (0..4).map(move |i| if i > c.len() { '=' } else { at(i) })
        })
        .collect();
    for l in base64.as_bytes().chunks(120) {
        println!("jpeg {name} {}", String::from_utf8_lossy(l));
    }
}

static WRONG: AtomicUsize = AtomicUsize::new(0);

pub fn check(right: bool, what: &str) {
    println!("  {} {what}", if right { "ok   " } else { "WRONG" });
    WRONG.fetch_add(usize::from(!right), SeqCst);
}

fn is_at(place: (i32, i32)) {
    // Wine takes its time to notice.
    rest(150);
    let at = system::cursor();
    check(at == place, &format!("the user's cursor is at {at:?}"));
}

pub fn rest(ms: u64) {
    sleep(Duration::from_millis(ms));
}

fn text(text: &str) -> Action {
    Action::TypeText { text: text.into() }
}

pub fn click(at: Point, button: MouseButton, count: u32, keys: &[&str]) -> Action {
    Action::Click {
        at: Some(at),
        button,
        count,
        modifiers: keys.iter().map(|k| (*k).into()).collect(),
    }
}

/// Everything that is there.
pub struct Desk {
    pub page: Window,
    pub note: Window,
    pub watch: Arc<dyn Watch>,
    pub glide: bool,
    model: Option<Model>,
    hands: Option<Child>,
}

impl Desk {
    pub fn run(&mut self, tests: &[(&str, Test)]) {
        let only = std::env::var("ONLY").unwrap_or_default();
        for (name, test) in tests.iter().filter(|(name, _)| name.contains(&only)) {
            println!("{name}");
            self.begin();
            test(self);
            self.end();
        }
    }

    /// The user is at the note, and has written nothing yet.
    pub fn begin(&mut self) {
        let at = self.note.on(FIELD);
        self.hands(&format!("move {} {}; click", at.0, at.1));
        self.join();
        self.page.clear();
        self.note.clear();
        self.model = Some(Model::new(
            self.watch.clone(),
            self.glide,
            KeepOff::default(),
            false,
        ));
    }

    pub fn end(&mut self) {
        self.join();
        self.model = None;
        rest(100);
        let held = system::held();
        if !held.is_empty() {
            check(false, &format!("the keys {held:x?} are still down"));
        }
    }

    /// Another model, which has to keep off this program.
    fn guard(&mut self, pid: u32, real: bool) {
        self.model = None;
        // What the user has just done would hold it up.
        rest(2000);
        let keep_off = KeepOff::new(vec![pid]);
        self.model = Some(Model::new(self.watch.clone(), self.glide, keep_off, real));
    }

    fn refused(&mut self, a: Action) {
        let what = format!("{a:?}");
        let r = self.model().act(a);
        let right = matches!(&r, Err(e) if e.contains("protected"));
        check(right, &format!("refused: {what}: {r:?}"));
    }

    fn model(&mut self) -> &mut Model {
        self.model.as_mut().unwrap()
    }

    pub fn act(&mut self, a: Action) {
        let what = format!("{a:?}");
        if let Err(e) = self.model().act(a) {
            check(false, &format!("{what}: {e}"));
        }
    }

    /// The Mac virtual hand must yield this window to the user until it
    /// receives a decision based on a capture taken after the intervention.
    #[cfg(all(target_os = "macos", feature = "overlay"))]
    pub fn click_after_user(&mut self, capture: impl FnOnce() -> RawFrame) {
        use kotodama_proto::{Rect, ACTION_TARGET_BUSY};

        let down = format!("down {} {}", BLANK.0, BLANK.1);
        let old = click(self.page.at(BLANK), MouseButton::Left, 1, &[]);
        let r = self.model().submit(old, None);
        check(
            r.status == ActionStatus::Stale && r.error.as_deref() == Some(ACTION_TARGET_BUSY),
            &format!("refused a click without a fresh frame after user input: {r:?}"),
        );
        check(self.page.count(&down) == 0, "no input from the stale click");

        // No stream runs in this test. Use a full-size crop and the same
        // session clock as the input observer. Timestamp capture start.
        let ts_us = self.model().clock.now_us();
        let frame = capture();
        let rect = Rect::new(0, 0, frame.width, frame.height);
        let crop = CropInfo {
            req_id: "after-user".into(),
            crop_seq: 0,
            rect,
            screen_rect: rect,
            width: frame.width,
            height: frame.height,
            scale: 1.0,
            frame_seq: None,
            changed_since_request: false,
            ts_us,
        };
        let at = self.page.at(BLANK);
        assert!(crop.contains(at));
        let next = click(at, MouseButton::Left, 1, &[]);
        let r = self.model().submit(next, Some(crop));
        check(
            r.status == ActionStatus::Done,
            &format!("fresh click: {r:?}"),
        );
        self.page.expect(&down);
        self.page.expect(&format!("up {} {}", BLANK.0, BLANK.1));
        check(self.page.count(&down) == 1, "only the fresh click landed");
    }

    pub fn click(&mut self, at: (i32, i32)) {
        self.act(click(self.page.at(at), MouseButton::Left, 1, &[]));
    }

    fn menu(&mut self) {
        self.act(click(self.page.at(BLANK), MouseButton::Right, 1, &[]));
        self.page.expect("menu");
        rest(200);
    }

    pub fn write(&mut self, t: &str) {
        self.act(text(t));
    }

    pub fn key(&mut self, combo: &str) {
        self.act(Action::Key {
            combo: combo.into(),
            repeat: 1,
        });
    }

    /// The user does this while we go on.
    pub fn hands(&mut self, script: &str) {
        self.join();
        self.hands = Some(again(&["hands", script]).spawn().unwrap());
    }

    /// Whether the user has more to do.
    fn is_at_it(&mut self) -> bool {
        let done = |h: &mut Child| h.try_wait().unwrap().is_some();
        self.hands.as_mut().is_some_and(|h| !done(h))
    }

    pub fn join(&mut self) {
        if let Some(mut h) = self.hands.take() {
            assert!(h.wait().unwrap().success(), "the user has stumbled");
            rest(300);
        }
    }
}

/// This program once more, in another role.
pub fn again(args: &[&str]) -> Command {
    let mut c = Command::new(std::env::current_exe().unwrap());
    c.args(args).stdin(Stdio::piped()).stdout(Stdio::piped());
    system::prepare(&mut c);
    c
}

/// A program that tells what happens to it.
pub struct Window {
    name: String,
    program: Child,
    heard: Arc<Mutex<Vec<String>>>,
    /// The top left corner of what is in it, on the screen.
    corner: (i32, i32),
}

impl Window {
    /// `slow`: how many milliseconds it takes for every letter.
    pub fn open(name: &str, (x, y): (i32, i32), slow: u32) -> Self {
        let (x, y, slow) = (x.to_string(), y.to_string(), slow.to_string());
        let mut program = again(&["window", name, &x, &y, &slow]).spawn().unwrap();
        let lines = BufReader::new(program.stdout.take().unwrap()).lines();
        let heard: Arc<Mutex<Vec<String>>> = Arc::default();
        let all = heard.clone();
        std::thread::spawn(move || {
            for l in lines.map_while(Result::ok) {
                all.lock().unwrap().push(l);
            }
        });
        let mut w = Self {
            name: name.into(),
            program,
            heard,
            corner: (0, 0),
        };
        let at = w.wait_for("at ").expect("the window does not open");
        let mut n = at.split(' ').skip(1).map(|n| n.parse().unwrap());
        w.corner = (n.next().unwrap(), n.next().unwrap());
        w
    }

    pub fn on(&self, at: (i32, i32)) -> (i32, i32) {
        (self.corner.0 + at.0, self.corner.1 + at.1)
    }

    pub fn at(&self, at: (i32, i32)) -> Point {
        let (x, y) = self.on(at);
        Point::new(x, y)
    }

    /// Empties it, and forgets what has been.
    pub fn clear(&mut self) {
        let to = self.program.stdin.as_mut().unwrap();
        writeln!(to, "clear").unwrap();
        // An input method that has only just begun can keep it busy for quite a while.
        let most = Duration::from_secs(30);
        self.hears(most, "clear").expect("the window hangs");
        self.heard.lock().unwrap().clear();
    }

    pub fn heard(&self) -> Vec<String> {
        self.heard.lock().unwrap().clone()
    }

    fn has(&self, what: &str) -> bool {
        self.heard().iter().any(|l| l.contains(what))
    }

    pub fn count(&self, start: &str) -> usize {
        self.heard().iter().filter(|l| l.starts_with(start)).count()
    }

    fn wait_for(&self, start: &str) -> Option<String> {
        self.hears(Duration::from_secs(5), start)
    }

    fn hears(&self, most: Duration, start: &str) -> Option<String> {
        let begun = Instant::now();
        while begun.elapsed() < most {
            if let Some(l) = self.heard().into_iter().find(|l| l.starts_with(start)) {
                return Some(l);
            }
            rest(5);
        }
        None
    }

    pub fn expect(&self, start: &str) {
        let right = self.wait_for(start).is_some();
        check(right, &format!("{} hears of {start:?}", self.name));
        if !right {
            self.tell();
        }
    }

    /// What is written in it.
    pub fn text(&self) -> String {
        let last = self.heard().into_iter().rfind(|l| l.starts_with("text "));
        last.map_or(String::new(), |l| l[5..].replace("\\n", "\n"))
    }

    pub fn reads(&self, text: &str) {
        // As long as there is some news it is not done yet.
        let (mut n, mut last) = (0, Instant::now());
        while self.text() != text && last.elapsed() < Duration::from_secs(3) {
            let now = self.heard().len();
            if now != n {
                (n, last) = (now, Instant::now());
            }
            rest(20);
        }
        let is = self.text();
        check(is == text, &format!("{} reads right", self.name));
        if is != text {
            println!("        {is:?}\n  not   {text:?}");
            self.tell();
        }
    }

    pub fn tell(&self) {
        let all = self.heard();
        for l in &all[all.len().saturating_sub(25)..] {
            println!("        | {l}");
        }
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        let _ = self.program.kill();
        let _ = self.program.wait();
    }
}

/// The client without a gateway: we say what it does.
struct Model {
    #[cfg(all(target_os = "macos", feature = "overlay"))]
    clock: SessionClock,
    executor: Executor,
    done: UnboundedReceiver<ActionResult>,
    stop: Arc<AtomicBool>,
    trips: UnboundedReceiver<Trip>,
    n: usize,
}

impl Model {
    fn new(watch: Arc<dyn Watch>, glide: bool, keep_off: KeepOff, real: bool) -> Self {
        let clock = SessionClock::start();
        let takeover = Arc::new(Takeover::new(true));
        let size = Size::new(4096, 4096);
        let rig = Rig {
            geometry: StreamGeometry::new(size, size),
            clock,
            hint: Arc::new(FrameHint::default()),
            takeover: takeover.clone(),
            watch,
            glide,
            keep_off,
        };
        let (tx, done) = unbounded_channel();
        let hand = (!real).then(|| {
            hand::open(Realm {
                origin: (0, 0),
                scale: 1.0,
                start: Point::new(640, 40),
            })
            .unwrap()
        });
        let make = move || -> anyhow::Result<Box<dyn InputDriver>> {
            match hand {
                Some(hand) => Ok(hand),
                None => Ok(Box::new(NativeDriver::new((0, 0), 1.0)?)),
            }
        };
        let executor = Executor::spawn(make, rig, tx).unwrap();
        let (trip, trips) = unbounded_channel();
        let stop = Arc::new(AtomicBool::new(false));
        spawn_poller(
            Box::new(hand::probe),
            TakeoverConfig::default(),
            takeover,
            executor.clone(),
            clock,
            Some(trip),
            stop.clone(),
        )
        .unwrap();
        Self {
            #[cfg(all(target_os = "macos", feature = "overlay"))]
            clock,
            executor,
            done,
            stop,
            trips,
            n: 0,
        }
    }

    fn submit(&mut self, a: Action, crop: Option<CropInfo>) -> ActionResult {
        self.n += 1;
        let id = self.n.to_string();
        match crop {
            Some(crop) => self.executor.submit_in_crop(id, a, None, crop),
            None => self.executor.submit(id, a, None),
        }
        self.done.blocking_recv().unwrap()
    }

    fn act(&mut self, a: Action) -> Result<(), String> {
        let r = self.submit(a, None);
        match r.status {
            ActionStatus::Done => Ok(()),
            s => Err(format!("{s:?} {}", r.error.unwrap_or_default())),
        }
    }
}

impl Drop for Model {
    fn drop(&mut self) {
        self.stop.store(true, SeqCst);
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(self.executor.quit());
    }
}

/// Does what a user's hands do, as slowly.
fn hands(script: &str) {
    for cmd in script.split(';').map(str::trim_start) {
        let (head, rest_) = cmd.split_once(' ').unwrap_or((cmd, ""));
        match head {
            "wait" => rest(rest_.parse().unwrap()),
            "type" => {
                for c in rest_.chars() {
                    tap(&c.to_string());
                    rest(45);
                }
            }
            "key" => tap(rest_),
            "press" => system::press(rest_, true),
            "release" => system::press(rest_, false),
            "down" => system::button(true),
            "up" => system::button(false),
            "right" => {
                system::right(true);
                rest(60);
                system::right(false);
            }
            "click" => {
                system::button(true);
                rest(60);
                system::button(false);
                rest(60);
            }
            "move" => {
                let (x, y) = rest_.split_once(' ').unwrap();
                go((x.parse().unwrap(), y.parse().unwrap()));
            }
            _ => panic!("what is {head:?}?"),
        }
    }
    // Some systems forget what a program that ends has done last.
    rest(100);
}

fn tap(key: &str) {
    // How far it goes down is no matter of a letter.
    let shift = key.chars().any(char::is_uppercase);
    let key = key.to_lowercase();
    if shift {
        system::press("shift", true);
        rest(15);
    }
    system::press(&key, true);
    rest(45);
    system::press(&key, false);
    if shift {
        rest(10);
        system::press("shift", false);
    }
}

fn go(to: (i32, i32)) {
    for _ in 0..1000 {
        let at = system::cursor();
        let by = (to.0 - at.0, to.1 - at.1);
        if by == (0, 0) {
            return;
        }
        // Quick ones may go further than they say.
        system::push((by.0.clamp(-5, 5), by.1.clamp(-5, 5)));
        rest(2);
    }
    panic!("the cursor does not get there");
}
