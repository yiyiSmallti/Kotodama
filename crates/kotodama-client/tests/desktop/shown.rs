//! The overlay: the user sees it and the model does not, and it is in nobody's way.

use std::sync::mpsc::{channel, Receiver};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use kotodama_client::capture::{NativeScreen, ScreenSource};
use kotodama_client::settings::Look;
use kotodama_client::ui::{Monitor, Stage};
use kotodama_client::watch::Watch;
use kotodama_client::UserInput;
use kotodama_media::RawFrame;
use kotodama_proto::{Action, GatewayMsg, Size, StreamGeometry};

use crate::desk::*;
use crate::system;

/// What there is besides the two programs.
struct Shown {
    isle: Box<dyn Fn() -> Option<[i32; 4]> + Send>,
    /// Takes pictures as the user sees them, or the model.
    screen: NativeScreen,
    eye: Option<Box<dyn ScreenSource>>,
    /// How it looked before.
    bare: RawFrame,
    /// What the user has done to the island.
    replies: Receiver<UserInput>,
    size: Size,
}

/// It has to end, whatever happens.
struct End(Arc<dyn Watch>);

impl Drop for End {
    fn drop(&mut self) {
        self.0.ended();
    }
}

static SHOWN: Mutex<Option<Shown>> = Mutex::new(None);

/// Windows belong to the main thread, so all the rest is done on another one.
pub fn main(mut desk: Desk) -> Desk {
    println!("--- with the overlay ---");
    let mut screen = NativeScreen::open(None).unwrap();
    let bare = screen.capture().unwrap();
    let size = screen.size();
    let monitor = Monitor {
        origin: screen.origin(),
        size,
    };
    let (stage, eye) = Stage::open(monitor, &Look::default(), false).unwrap();
    desk.watch = stage.watch(StreamGeometry::new(size, size), true, true, true);
    desk.glide = true;
    let (to, replies) = channel();
    *SHOWN.lock().unwrap() = Some(Shown {
        isle: Box::new(stage.isle()),
        screen,
        eye,
        bare,
        replies,
        size,
    });
    let work = std::thread::spawn(move || {
        let _end = End(desk.watch.clone());
        desk.run(&[
            ("what each of them sees", pictures),
            ("the island is a switch", the_island_is_a_switch),
            ("a question", a_question),
            ("under the island", under_the_island),
            ("under the pointer", under_the_pointer),
            ("what it costs", what_it_costs),
        ]);
        desk.run(TESTS);
        // Some of it goes wrong only now and then.
        let rounds = std::env::var("ROUNDS").ok().and_then(|n| n.parse().ok());
        for _ in 0..rounds.unwrap_or(0) {
            desk.run(TESTS);
        }
        desk
    });
    stage.run(|r| drop(to.send(r))).unwrap();
    work.join().unwrap()
}

fn with<T>(f: impl FnOnce(&mut Shown) -> T) -> T {
    f(SHOWN.lock().unwrap().as_mut().unwrap())
}

impl Shown {
    fn seen(&mut self) -> RawFrame {
        system::as_seen(|| self.screen.capture().unwrap())
    }

    fn streamed(&mut self) -> RawFrame {
        match &mut self.eye {
            Some(eye) => eye.capture().unwrap(),
            None => self.screen.capture().unwrap(),
        }
    }

    /// Waits until the island takes clicks, and has stopped growing.
    fn isle(&self) -> [i32; 4] {
        let begun = Instant::now();
        let mut last = None;
        loop {
            rest(250);
            let is = (self.isle)();
            match is {
                Some(isle) if is == last => return isle,
                _ => last = is,
            }
            assert!(
                begun.elapsed() < Duration::from_secs(5),
                "no island: {is:?}"
            );
        }
    }

    fn reply(&self) -> Option<UserInput> {
        self.replies.recv_timeout(Duration::from_secs(5)).ok()
    }

    /// The middle of the upper edge, where the island is.
    fn top(&self, f: &RawFrame) -> RawFrame {
        let x = self.size.width / 2;
        f.crop(x - 300, 0, x + 300, 200)
    }
}

/// How much of `[x, y, w, h]` is not the same in both.
fn differs(a: &RawFrame, b: &RawFrame, [x, y, w, h]: [i32; 4]) -> f32 {
    let part = |f: &RawFrame| {
        f.crop(x as u32, y as u32, (x + w) as u32, (y + h) as u32)
            .rgba
    };
    let (a, b) = (part(a), part(b));
    let all = a.chunks(4).zip(b.chunks(4));
    let n = all.filter(|(a, b)| (0..3).any(|i| a[i].abs_diff(b[i]) > 12));
    n.count() as f32 / (w * h) as f32
}

fn question(id: &str, text: &str) -> GatewayMsg {
    GatewayMsg::ConfirmAction {
        action_id: id.into(),
        action: Action::TypeText { text: text.into() },
        reason: String::new(),
    }
}

fn pictures(d: &mut Desk) {
    d.click(BLANK);
    // The page is where it was, and the pointer still there.
    let at = d.page.on(BLANK);
    let watch = d.watch.clone();
    with(|s| {
        rest(700);
        let (user, model) = (s.seen(), s.streamed());
        print("user", &user, 2);
        print("model", &model, 2);
        let pointer = [at.0 - 20, at.1 - 20, 60, 60];
        let [x, y, w, h] = pointer.map(|v| v as u32);
        print("pointer", &user.crop(x, y, x + w, y + h), 1);
        print("rest", &s.top(&user), 1);

        // It hangs below the menu bar, where there is one.
        let [x, y, w, h] = s.isle();
        let isle = [x + w / 2 - 24, y + h / 2 - 12, 48, 24];
        let side = [0, s.size.height as i32 * 2 / 5, 1, 100];
        let point = [at.0 + 3, at.1 + 6, 3, 3];
        for (name, place) in [("island", isle), ("border", side), ("pointer", point)] {
            let (to, from) = (
                differs(&user, &model, place),
                differs(&model, &s.bare, place),
            );
            check(to > 0.8, &format!("the user sees the {name}: {to}"));
            check(from < 0.02, &format!("the model does not: {from}"));
        }

        // The rest is for the eye.
        let look = |s: &mut Shown, name: &str| {
            let user = s.seen();
            print(name, &s.top(&user), 1);
            let (w, h) = (s.size.width, s.size.height);
            print(
                &format!("{name}-corner"),
                &user.crop(w - 160, h - 160, w, h),
                1,
            );
        };
        let vad = |speaking| GatewayMsg::Vad { speaking, ts_us: 0 };
        watch.told(&vad(true));
        watch.mic(0.7);
        rest(700);
        look(s, "hears");
        watch.told(&vad(false));
        watch.mic(0.0);
        let (text, is_final) = ("把这张表填好，然后发给他".into(), true);
        watch.told(&GatewayMsg::UserTranscript { text, is_final });
        rest(500);
        look(s, "words");
        watch.told(&GatewayMsg::TurnDone);
        rest(300);
    });
}

fn the_island_is_a_switch(d: &mut Desk) {
    let [x, y, w, h] = with(|s| s.isle());
    let (x, y) = (x + w / 2, y + h / 2);
    d.hands(&format!(
        "type Mine; move {x} {y}; click; wait 300; type  still.; click"
    ));
    let (off, on) = with(|s| (s.reply(), s.reply()));
    d.join();
    check(
        off == Some(UserInput::Listen(false)),
        &format!("off: {off:?}"),
    );
    check(on == Some(UserInput::Listen(true)), &format!("on: {on:?}"));
    // The user goes on where they were.
    d.note.reads("Mine still.");
    check(
        d.note.count("down") + d.page.count("down") == 0,
        "nobody else is clicked",
    );
}

fn a_question(d: &mut Desk) {
    for (id, right, yes) in [("a", 26, true), ("b", 74, false)] {
        d.watch.told(&question(id, "周三下午三点"));
        let [x, y, w, h] = with(|s| {
            let isle = s.isle();
            let user = s.seen();
            print("question", &s.top(&user), 1);
            isle
        });
        d.hands(&format!(
            "move {} {}; wait 200; click",
            x + w - right,
            y + h / 2
        ));
        let reply = with(|s| s.reply());
        d.join();
        let want = UserInput::Confirm {
            action_id: id.into(),
            approved: yes,
        };
        check(reply == Some(want), &format!("{reply:?}"));
    }
}

/// The model clicks something that the island covers: it steps aside.
fn under_the_island(d: &mut Desk) {
    let middle = with(|s| s.size.width) as i32 / 2;
    // A new window may open behind the user's. On a small screen, there is a gap to see it in.
    let x = if middle < 1000 { 500 } else { middle };
    let below = Window::open("Below", (x - BUTTON.0 - 8, 30), 0);
    let page = std::mem::replace(&mut d.page, below);
    let at = d.page.on(BUTTON);
    d.watch
        .told(&question("c", &"一二三四五六七八九十".repeat(15)));
    let covers = |[x, y, w, h]: [i32; 4]| (x..x + w).contains(&at.0) && (y..y + h).contains(&at.1);
    let isle = with(|s| s.isle());
    check(covers(isle), &format!("the island {isle:?} covers {at:?}"));
    d.click(BUTTON);
    d.page.expect("pressed");
    let isle = with(|s| s.isle());
    check(covers(isle), "it is back");
    // Now it is the user who clicks there. The page must not hear of that.
    d.hands(&format!("move {} {}; click; wait 200", at.0, at.1));
    d.join();
    check(
        d.page.count("pressed") == 1,
        "the island catches the user's click",
    );
    d.watch.answered("c");
    rest(500);
    d.page = page;
}

/// The model's pointer lies over what it has clicked. The user can click there all the same.
fn under_the_pointer(d: &mut Desk) {
    d.click(BUTTON);
    d.page.expect("pressed");
    let at = d.page.on(BUTTON);
    d.hands(&format!("move {} {}; click; wait 200", at.0, at.1));
    d.join();
    check(
        d.page.count("pressed") == 2,
        "the user's click goes through",
    );
    #[cfg(target_os = "macos")]
    d.click_after_user(|| with(|s| s.streamed()));
    #[cfg(windows)]
    d.click(BLANK);
}

fn what_it_costs(d: &mut Desk) {
    let watch = d.watch.clone();
    let costs = |what: &str| {
        let (begun, was) = (Instant::now(), system::effort());
        rest(2000);
        let share = (system::effort() - was).as_secs_f32() / begun.elapsed().as_secs_f32();
        println!("  {what}: {:.1} % of a processor", 100.0 * share);
    };
    rest(4500);
    costs("at rest");
    watch.told(&GatewayMsg::Vad {
        speaking: true,
        ts_us: 0,
    });
    watch.mic(0.7);
    costs("while the user talks");
    watch.told(&GatewayMsg::Vad {
        speaking: false,
        ts_us: 0,
    });
    watch.mic(0.0);
    watch.working(true);
    costs("while the model works");
    watch.working(false);
}
