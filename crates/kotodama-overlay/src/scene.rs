//! What is going on, and how it looks.
//!
//! The scene hears from the client who talks, who works and what waits for an answer, and turns
//! it into one [`Picture`] after the other. It knows nothing about windows. Lengths are logical
//! pixels from the top left corner of the monitor.

use std::collections::VecDeque;

use crate::border::{Edge, Voices};
use crate::glow::Voice;
use crate::orb::{self, Kind};
use crate::paint::{mix, soft};
use crate::words::Words;

/// The two colours: pale blue is the person, pale apricot the model. One at a time, and plain.
pub const YOU: [u8; 3] = [156, 203, 255];
pub const IT: [u8; 3] = [255, 203, 153];
/// The line round the screen while nothing goes on, and how strong it is.
const LINE: [u8; 3] = [196, 206, 220];
const THIN: f32 = 0.3;
/// Size of the island when it has nothing to say.
pub const BEAD: [f32; 2] = [48.0, 24.0];
/// Room left of the words for the orb.
const SIDE: f32 = 23.0;
/// The light that travels round the screen needs this many seconds.
const ROUND: f32 = 6.0;
/// The model counts as working this long after its last action: it is choosing the next one.
const BETWEEN: f64 = 2.5;
/// A question takes no answer this soon after it appeared: the click was meant for what was there.
const SETTLE: f64 = 0.5;
/// Seconds the ripple of a click lasts.
const RIPPLE: f32 = 0.45;
/// The model answers sooner than this, or not at all.
const PATIENCE: f64 = 20.0;

/// Something the person has to allow first.
#[derive(Clone, Debug, PartialEq)]
pub struct Question {
    pub id: String,
    pub text: String,
    pub no: String,
    pub yes: String,
    /// Where it would happen.
    pub at: Option<[f32; 2]>,
}

/// What the client tells the overlay.
#[derive(Clone, Debug, PartialEq)]
pub enum Msg {
    /// Whether there is a microphone to listen with.
    Mic(bool),
    /// The person started or stopped to talk.
    Hearing(bool),
    /// Somebody said this. Partial texts hold everything said so far.
    Words {
        mine: bool,
        text: String,
        done: bool,
    },
    /// The person typed something for the model.
    Sent,
    /// The model began to use mouse and keyboard, or has nothing left to do.
    Working(bool),
    /// The model put the pointer here,
    At([f32; 2]),
    /// pressed a mouse button here,
    Press([f32; 2]),
    /// or typed.
    Key,
    Ask(Question),
    /// This question needs no answer any more.
    Settled(String),
    /// The person took mouse or keyboard.
    Taken,
    /// The model's turn is over, or was cut short.
    Done {
        cut: bool,
    },
    Note(String),
    Quit,
}

/// What the person did to the overlay.
#[derive(Clone, Debug, PartialEq)]
pub enum Reply {
    Answer { id: String, yes: bool },
    Listen(bool),
}

/// What stands in the island.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum Body {
    #[default]
    Empty,
    Caption(String),
    Question {
        text: String,
        no: String,
        yes: String,
    },
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}
impl Rect {
    /// Whether `p` lies in it or no further than `by` outside.
    pub fn near(&self, p: [f32; 2], by: [f32; 2]) -> bool {
        p[0] >= self.x - by[0]
            && p[1] >= self.y - by[1]
            && p[0] < self.x + self.w + by[0]
            && p[1] < self.y + self.h + by[1]
    }
}

/// The room a [`Body`] takes, and its two buttons.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Page {
    pub w: f32,
    pub h: f32,
    pub no: Rect,
    pub yes: Rect,
}

/// The real desktop at this moment.
#[derive(Clone, Copy, Debug)]
pub struct World {
    pub size: [f32; 2],
    /// Where the island hangs.
    pub top: f32,
    /// The system's pointer, if it is on this monitor.
    pub pointer: Option<[f32; 2]>,
    /// It is an ordinary arrow, not a text cursor or the like.
    pub arrow: bool,
    /// How loud the person and the model are, 0 to 1.
    pub mic: f32,
    pub voice: f32,
    /// Speech is being played, even if it pauses.
    pub sounding: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct Look {
    /// Draw a pointer in place of the system's.
    pub pointer: bool,
    /// How strong the line round the screen is: 1 as designed, 0 not at all.
    pub line: f32,
    /// No motion beyond what is needed.
    pub calm: bool,
    /// The model only pretends to work: the overlay moves a pointer of its own.
    pub rehearsal: bool,
}

impl Default for Look {
    fn default() -> Self {
        Self {
            pointer: true,
            line: 1.0,
            calm: false,
            rehearsal: false,
        }
    }
}

/// The small globe in the island.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Orb {
    /// Its middle, from the island's upper left corner.
    pub at: [f32; 2],
    pub kind: Kind,
    pub time: f64,
    pub shown: f32,
}

/// The island at the top of the screen.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Isle {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub radius: f32,
    pub shown: f32,
    /// How visible the words in it are.
    pub words: f32,
    pub orb: Orb,
    /// The light of whoever talks, how visible it is, and its colour.
    pub voice: Voice,
    pub glow: f32,
    pub color: [u8; 3],
    pub calm: bool,
}

/// The pointer.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Tip {
    /// The point it points at.
    pub at: [f32; 2],
    pub color: [u8; 3],
    pub size: f32,
    pub shown: f32,
}

/// A ring: the ripple of a click, or the mark round a target that waits for an answer.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Mark {
    pub at: [f32; 2],
    pub r: f32,
    pub color: [u8; 3],
    pub shown: f32,
}

/// One moment of the overlay, ready to be drawn.
#[derive(Clone, Debug)]
pub struct Picture {
    pub edge: Edge,
    pub isle: Isle,
    /// The largest the island gets in its present motion.
    pub room: [f32; 2],
    pub mark: Option<Mark>,
    pub tip: Option<Tip>,
}

pub struct Shot {
    pub picture: Picture,
    /// Our pointer stands in for the system's, which has to go.
    pub stands_in: bool,
    /// The island may take clicks: the model is not at work, or waits for an answer.
    pub clickable: bool,
}

struct Hand {
    /// Where the pointer is drawn.
    p: [f32; 2],
    /// Left over from the last change of hands; melts away.
    off: [f32; 2],
    /// The person moves the pointer, not the model.
    mine: bool,
    dip: f32,
    /// 0 in the person's colour, 1 in the model's.
    warm: f32,
    shown: f32,
}

struct Bead {
    w: f32,
    h: f32,
    vw: f32,
    vh: f32,
    /// How visible the words are, and how far the orb has moved aside.
    words: f32,
    aside: f32,
    /// Which orb there is. It fades out before another takes its place, and for a voice.
    kind: Kind,
    fresh: f32,
    orb: f32,
    glow: f32,
    voice: Voice,
}

/// The light round the screen: how far each part of it has faded in.
#[derive(Default)]
struct Rim {
    /// Whose colour it has: 0 the person's, 1 the model's.
    tone: f32,
    theirs: bool,
    /// The thin line, and how far it has left its own colour.
    line: f32,
    awake: f32,
    pulse: f32,
    beam: f32,
    turn: f32,
    strength: f32,
    /// How loud the two are, without the gaps between syllables.
    level: [f32; 2],
}

/// What goes on at this moment.
struct Now {
    /// How loud the person and the model are.
    you: f32,
    it: f32,
    /// One of them talks.
    voice: bool,
    asking: bool,
    /// The model has mouse and keyboard,
    drives: bool,
    /// or it was told something and has not answered yet.
    thinking: bool,
}

pub struct Scene {
    look: Look,
    now: f64,
    born: Option<f64>,
    has_mic: bool,
    listening: bool,
    hearing: bool,
    working: bool,
    worked: f64,
    /// Where the model's own pointer is, and when it last moved it.
    at: [f32; 2],
    moved: f64,
    seen: Option<[f32; 2]>,
    drift: f32,
    questions: VecDeque<Question>,
    asked: f64,
    ring_at: Option<[f32; 2]>,
    words: Words,
    body: Body,
    /// Whose words the island last held.
    mine: bool,
    page: Page,
    page_for: f32,
    open: bool,
    /// The mouse is over the island.
    hot: bool,
    /// The person talks, and when their voice was last heard.
    talks: bool,
    heard: f64,
    /// Since when an answer is due.
    told: Option<f64>,
    voices: Voices,
    rim: Rim,
    ring: f32,
    tap: Option<([f32; 2], f32)>,
    hand: Hand,
    bead: Bead,
}

fn toward(a: f32, b: f32, rate: f32, dt: f32) -> f32 {
    let x = a + (b - a) * (1.0 - (-rate * dt).exp());
    if (x - b).abs() < 1e-3 {
        b
    } else {
        x
    }
}

/// On the way from the person's colour to the model's.
fn between(k: f32) -> [u8; 3] {
    std::array::from_fn(|i| mix(YOU[i] as f32, IT[i] as f32, k).round() as u8)
}

impl Scene {
    pub fn new(look: Look) -> Self {
        Self {
            look,
            now: 0.0,
            born: None,
            has_mic: false,
            listening: false,
            hearing: false,
            working: false,
            worked: f64::MIN,
            at: [0.0; 2],
            moved: f64::MIN,
            seen: None,
            drift: 0.0,
            questions: VecDeque::new(),
            asked: 0.0,
            ring_at: None,
            words: Words::default(),
            body: Body::Empty,
            mine: false,
            page: Page::default(),
            page_for: 0.0,
            open: false,
            hot: false,
            talks: false,
            heard: f64::MIN,
            told: None,
            voices: Voices::default(),
            rim: Rim {
                strength: 0.8,
                ..Rim::default()
            },
            ring: 0.0,
            tap: None,
            hand: Hand {
                p: [0.0; 2],
                off: [0.0; 2],
                mine: true,
                dip: 0.0,
                warm: 0.0,
                shown: 0.0,
            },
            bead: Bead {
                w: BEAD[0],
                h: BEAD[1],
                vw: 0.0,
                vh: 0.0,
                words: 0.0,
                aside: 0.0,
                kind: Kind::Listening,
                fresh: 1.0,
                orb: 1.0,
                glow: 0.0,
                voice: Voice::default(),
            },
        }
    }

    pub fn tell(&mut self, msg: Msg) {
        let now = self.now;
        match msg {
            Msg::Mic(there) => {
                self.has_mic = there;
                self.listening = there;
            }
            Msg::Hearing(on) => {
                self.told = (self.hearing && !on).then_some(now);
                self.hearing = on;
                self.words.hearing(now, on);
            }
            Msg::Words {
                mine: true, text, ..
            } => self.words.mine(now, &text),
            Msg::Words { text, done, .. } => {
                self.told = None;
                self.words.its(&text, done);
            }
            Msg::Sent => self.told = Some(now),
            Msg::Working(on) => {
                self.told = None;
                self.working = on;
                self.worked = now;
            }
            Msg::At(p) => {
                self.at = p;
                self.moved = now;
                self.drift = 0.0;
                self.pass(false);
            }
            Msg::Press(p) => {
                self.tap = Some((p, 0.0));
                self.hand.dip = 1.0;
            }
            Msg::Key => self.hand.dip = self.hand.dip.max(0.4),
            Msg::Ask(q) => {
                self.told = None;
                if self.questions.is_empty() {
                    self.asked = now;
                    // Whatever was said before is out of date once it is answered.
                    self.words.clear();
                }
                self.questions.push_back(q);
            }
            Msg::Settled(id) => self.settle(&id),
            Msg::Taken => {
                self.stop();
                self.pass(true);
                self.words.clear();
                self.words.note(now, "你来，我停手了。", 2.2);
            }
            Msg::Done { cut } => {
                self.words.done();
                if cut {
                    self.stop();
                } else {
                    self.told = None;
                    self.working = false;
                    self.worked = f64::MIN;
                }
            }
            Msg::Note(text) => {
                self.told = None;
                let secs = crate::words::reading(&text) + 1.0;
                self.words.note(now, &text, secs);
            }
            Msg::Quit => {}
        }
    }

    fn stop(&mut self) {
        self.told = None;
        self.working = false;
        self.worked = f64::MIN;
        self.questions.clear();
    }

    fn settle(&mut self, id: &str) {
        let first = self.questions.front().is_some_and(|q| q.id == id);
        self.questions.retain(|q| q.id != id);
        if first {
            self.asked = self.now;
        }
    }

    /// The pointer changes hands. In a rehearsal each has a pointer of its own, and ours glides
    /// from one to the other.
    fn pass(&mut self, mine: bool) {
        if self.hand.mine == mine {
            return;
        }
        self.hand.mine = mine;
        if self.look.rehearsal {
            let to = if mine {
                self.seen.unwrap_or(self.at)
            } else {
                self.at
            };
            self.hand.off = [self.hand.p[0] - to[0], self.hand.p[1] - to[1]];
        }
    }

    pub fn listening(&self) -> bool {
        self.listening
    }

    /// What stands in the island, for whoever draws the letters.
    pub fn body(&self) -> &Body {
        &self.body
    }

    /// The island as it is drawn now.
    pub fn isle(&self, world: &World) -> Rect {
        let d = &self.bead;
        Rect {
            x: (world.size[0] - d.w) / 2.0,
            y: world.top,
            w: d.w,
            h: d.h,
        }
    }

    /// Where the words in it begin: at its right end, so that the orb has its room, and never
    /// further left than it does.
    pub fn page_at(&self, world: &World) -> [f32; 2] {
        let i = self.isle(world);
        let aside = (i.w - self.page.w).max(0.0);
        [i.x + aside, i.y + (i.h - self.page.h) / 2.0]
    }

    /// The button under `p`: `Some(true)` for yes.
    pub fn button(&self, p: [f32; 2], world: &World) -> Option<bool> {
        if self.questions.is_empty()
            || !self.open
            || !matches!(self.body, Body::Question { .. })
            || self.bead.words < 0.5
        {
            return None;
        }
        let at = self.page_at(world);
        let p = [p[0] - at[0], p[1] - at[1]];
        // The buttons are small; right beside them counts, too.
        if self.page.yes.near(p, [3.0, 6.0]) {
            Some(true)
        } else {
            self.page.no.near(p, [3.0, 6.0]).then_some(false)
        }
    }

    /// The mouse is over the island, or left it.
    pub fn hover(&mut self, on: bool) {
        self.hot = on;
    }

    /// The person clicked on the island.
    pub fn click(&mut self, p: [f32; 2], world: &World) -> Option<Reply> {
        if let Some(q) = self.questions.front() {
            let yes = self.button(p, world)?;
            if self.now - self.asked < SETTLE {
                return None;
            }
            let id = q.id.clone();
            self.settle(&id);
            return Some(Reply::Answer { id, yes });
        }
        if !self.has_mic {
            self.words.note(self.now, "没接麦克风", 2.2);
            return None;
        }
        self.listening = !self.listening;
        self.words.clear();
        if !self.listening {
            self.hearing = false;
            self.stop();
            self.words.note(self.now, "没在听，点一下继续", 2.6);
        }
        Some(Reply::Listen(self.listening))
    }

    /// The next picture. `lay` measures what stands in the island, given the widest it may get.
    pub fn step(
        &mut self,
        now: f64,
        world: &World,
        lay: &mut dyn FnMut(&Body, f32) -> Page,
    ) -> Shot {
        let dt = match self.born {
            None => {
                self.born = Some(now);
                0.0
            }
            Some(_) => (now - self.now).clamp(0.0, 0.1) as f32,
        };
        self.now = now;

        self.track_words(now, world, lay);
        let n = self.look_round(now, world);
        let (tip, stands_in) = self.track_pointer(dt, world, n.drives, n.asking);
        self.track_marks(dt, n.asking);
        let (isle, room) = self.track_isle(dt, world, &n);
        Shot {
            picture: Picture {
                edge: self.track_rim(dt, world, &n),
                isle,
                room,
                mark: self.mark(),
                tip,
            },
            stands_in,
            clickable: n.asking || !n.drives,
        }
    }

    fn look_round(&mut self, now: f64, world: &World) -> Now {
        let asking = !self.questions.is_empty();
        let drives = self.working || now - self.worked < BETWEEN;
        // Loudspeakers are heard by the microphone, too. While the model talks only what is
        // known to be the person's voice counts as theirs.
        let you = if self.listening && (self.hearing || !world.sounding) {
            world.mic
        } else {
            0.0
        };
        // The gateway knows for sure when they talk, but the microphone knows it earlier.
        if you > if self.talks { 0.04 } else { 0.12 } && !drives {
            self.heard = now;
        }
        self.talks = self.hearing || self.listening && now - self.heard < 0.35;
        let it = world.voice;
        let voice = self.talks || world.sounding || it > 0.004;
        let thinking = self.told.is_some_and(|t| now - t < PATIENCE);
        Now {
            you,
            it,
            voice,
            asking,
            drives,
            thinking: thinking && !voice && !asking && !drives,
        }
    }

    /// The light round the screen.
    fn track_rim(&mut self, dt: f32, world: &World, n: &Now) -> Edge {
        let r = &mut self.rim;
        for (l, to) in r.level.iter_mut().zip([n.you, n.it]) {
            let slow = if to > *l { 0.1 } else { 0.45 };
            *l = to + (*l - to) * (-dt / slow).exp();
        }
        self.voices.push(dt, r.level[0], r.level[1]);
        let on = |b: bool| b as u8 as f32;
        let calm = self.look.calm;
        let travels = n.drives && !n.asking && !n.voice;
        if self.talks || n.asking {
            r.theirs = false;
        } else if n.voice || n.drives {
            r.theirs = true;
        }
        let busy = n.voice || n.asking || n.drives || n.thinking;
        r.tone = toward(r.tone, on(r.theirs), 14.0, dt);
        r.line = toward(r.line, on(self.listening), 5.0, dt);
        r.awake = toward(r.awake, on(busy), 8.0, dt);
        let fade = |a, b: bool| toward(a, on(b), if b { 5.5 } else { 6.5 }, dt);
        r.pulse = fade(r.pulse, n.voice || n.asking);
        r.beam = fade(r.beam, travels && !calm);
        r.turn = if r.beam > 0.0 {
            (r.turn + dt / ROUND).fract()
        } else {
            0.0
        };
        let strength = if n.asking {
            0.6
        } else if travels {
            0.95
        } else {
            0.8
        };
        r.strength = toward(r.strength, strength, 6.0, dt);

        let color = between(r.tone);
        let gain = self.look.line;
        let lit = r.pulse > 0.0;
        Edge {
            line: std::array::from_fn(|i| mix(LINE[i] as f32, color[i] as f32, r.awake) as u8),
            thin: (THIN * r.line * gain).min(1.0),
            color,
            pulse: (r.pulse * r.strength * gain).min(1.0),
            levels: if !lit {
                [0.0; 9]
            } else if n.asking {
                [0.55; 9]
            } else {
                let levels = self.voices.levels(world.size, calm);
                levels.map(|l| (1.5 * l).min(1.0))
            },
            time: if lit && !calm { self.now } else { 0.0 },
            beam: (r.beam * r.strength * gain).min(1.0),
            turn: r.turn,
        }
    }

    fn track_words(&mut self, now: f64, world: &World, lay: &mut dyn FnMut(&Body, f32) -> Page) {
        let said = self.words.step(now, world.sounding);
        let (body, mine) = match (self.questions.front(), said) {
            (Some(q), _) => (
                Some(Body::Question {
                    text: q.text.clone(),
                    no: q.no.clone(),
                    yes: q.yes.clone(),
                }),
                false,
            ),
            (None, Some((text, mine))) => (Some(Body::Caption(text.to_string())), mine),
            _ => (None, false),
        };
        self.open = body.is_some();
        let widest = world.size[0] - 24.0;
        if let Some(body) = body {
            if body != self.body {
                // Words of the same person go on; anything else fades in anew.
                let goes_on = mine == self.mine
                    && matches!((&body, &self.body), (Body::Caption(_), Body::Caption(_)));
                if !goes_on {
                    self.bead.words = 0.0;
                }
                self.body = body;
                self.page_for = 0.0;
            }
            self.mine = mine;
        }
        if self.page_for != widest && self.body != Body::Empty {
            self.page_for = widest;
            self.page = lay(&self.body, widest);
        }
    }

    /// Moves the pointer. Also returns whether it stands in for the system's.
    fn track_pointer(
        &mut self,
        dt: f32,
        world: &World,
        drives: bool,
        asking: bool,
    ) -> (Option<Tip>, bool) {
        if let (Some(p), Some(q)) = (world.pointer, self.seen) {
            let d = (p[0] - q[0]).hypot(p[1] - q[1]);
            // What moves long after the model's last move is the person's doing.
            if self.now - self.moved > 0.15 || self.look.rehearsal {
                self.drift += d;
            }
            let busy = drives && !self.look.rehearsal;
            if self.drift > 6.0 && !busy {
                self.pass(true);
            }
        }
        self.seen = world.pointer.or(self.seen);
        let own = self.look.rehearsal && !self.hand.mine;
        let to = if own { Some(self.at) } else { world.pointer };
        let ours = own || (self.look.pointer && (world.arrow || !self.hand.mine));
        let calm = self.look.calm;
        let hand = &mut self.hand;
        let shown = to.is_some() && ours;
        if let Some(to) = to {
            let k = if calm { 0.0 } else { (-dt * 13.0).exp() };
            hand.off = hand.off.map(|o| if o.abs() < 0.4 { 0.0 } else { o * k });
            hand.p = [to[0] + hand.off[0], to[1] + hand.off[1]];
        }
        let rate = if shown { 30.0 } else { 60.0 };
        hand.shown = toward(hand.shown, shown as u8 as f32, rate, dt);
        hand.dip = toward(hand.dip, 0.0, 9.0, dt);
        let warm = drives || (asking && !hand.mine);
        hand.warm = toward(hand.warm, warm as u8 as f32, 14.0, dt);
        let tip = (hand.shown > 0.0).then(|| Tip {
            at: hand.p,
            color: between(hand.warm),
            size: 1.0 - 0.14 * hand.dip,
            shown: hand.shown,
        });
        (tip, shown && !own)
    }

    /// The ripple of a click, and the ring round a target.
    fn track_marks(&mut self, dt: f32, asking: bool) {
        if let Some((_, t)) = &mut self.tap {
            *t += dt / RIPPLE;
            if *t > 1.0 {
                self.tap = None;
            }
        }
        if let Some(q) = self.questions.front() {
            self.ring_at = q.at;
        }
        let on = asking && self.open && self.ring_at.is_some();
        self.ring = toward(self.ring, on as u8 as f32, 9.0, dt);
    }

    fn mark(&self) -> Option<Mark> {
        if let Some((at, t)) = self.tap {
            return Some(Mark {
                at,
                r: 4.0 + 13.0 * (1.0 - (1.0 - t).powi(3)),
                color: IT,
                shown: (1.0 - t).max(0.0).powf(1.4),
            });
        }
        let at = self.ring_at.filter(|_| self.ring > 0.0)?;
        Some(Mark {
            at,
            r: 21.0,
            color: YOU,
            shown: self.ring,
        })
    }

    /// The island springs to the size of what it has to say, and back to a drop. While somebody
    /// talks there is the light of the voice in it, else the orb.
    fn track_isle(&mut self, dt: f32, world: &World, n: &Now) -> (Isle, [f32; 2]) {
        let (open, calm) = (self.open, self.look.calm);
        let near = (!open && self.hot) as u8 as f32;
        let to = if open {
            let side = if n.voice { 0.0 } else { SIDE };
            [self.page.w + side, self.page.h]
        } else {
            [BEAD[0] + near * 6.0, BEAD[1] + near]
        };
        let d = &mut self.bead;
        if calm {
            (d.w, d.h, d.vw, d.vh) = (to[0], to[1], 0.0, 0.0);
        } else {
            let steps = (dt / 0.008).ceil().max(1.0) as usize;
            let s = dt / steps as f32;
            for _ in 0..steps {
                d.vw += ((to[0] - d.w) * 250.0 - d.vw * 23.0) * s;
                d.w += d.vw * s;
                d.vh += ((to[1] - d.h) * 250.0 - d.vh * 23.0) * s;
                d.h += d.vh * s;
            }
            let left = (to[0] - d.w).abs() + (to[1] - d.h).abs();
            if left + (d.vw.abs() + d.vh.abs()) * 0.1 < 0.1 {
                (d.w, d.h, d.vw, d.vh) = (to[0], to[1], 0.0, 0.0);
            }
        }
        let on = open as u8 as f32;
        d.words = toward(d.words, on, if open { 9.0 } else { 20.0 }, dt);
        d.aside = if calm {
            on
        } else {
            toward(d.aside, on, if open { 16.0 } else { 11.0 }, dt)
        };

        let kind = if n.asking {
            Kind::Breathing
        } else if n.drives {
            Kind::Working
        } else if n.thinking {
            Kind::Solving
        } else {
            Kind::Listening
        };
        if d.kind != kind {
            d.fresh = toward(d.fresh, 0.0, 24.0, dt);
            // Nobody sees the change behind the light of a voice.
            if d.fresh < 0.06 || d.orb < 0.06 {
                d.kind = kind;
            }
        } else {
            d.fresh = toward(d.fresh, 1.0, 14.0, dt);
        }
        let quiet = !n.voice as u8 as f32;
        d.orb = toward(d.orb, quiet, if n.voice { 14.0 } else { 7.0 }, dt);
        d.glow = toward(d.glow, 1.0 - quiet, if n.voice { 5.5 } else { 6.5 }, dt);
        if d.glow > 0.0 {
            d.voice.hear(n.you.max(n.it), dt);
        } else {
            d.voice = Voice::default();
        }
        let low = if to[1] > 32.0 { 13.0 } else { d.h / 2.0 };
        let seen = if self.listening { 1.0 } else { 0.45 };
        let orb = Orb {
            at: [mix(d.w / 2.0, 9.0 + orb::SIZE / 2.0, d.aside), low],
            kind: d.kind,
            // It stands still while nothing goes on.
            time: if d.kind == Kind::Listening || calm {
                d.kind.still()
            } else {
                self.now
            },
            shown: d.orb * d.fresh * seen,
        };
        let age = self.born.map_or(0.0, |b| (self.now - b) as f32);
        let isle = Isle {
            x: (world.size[0] - d.w) / 2.0,
            y: world.top,
            w: d.w,
            h: d.h,
            radius: 13.0,
            shown: soft(age / 0.5),
            words: d.words,
            orb,
            voice: d.voice,
            glow: d.glow,
            color: between(self.rim.tone),
            calm,
        };
        (isle, [d.w.max(to[0]), d.h.max(to[1])])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WORLD: World = World {
        size: [1440.0, 900.0],
        top: 5.0,
        pointer: Some([700.0, 500.0]),
        arrow: true,
        mic: 0.0,
        voice: 0.0,
        sounding: false,
    };

    /// Letters 10 wide; the buttons stand at the right end.
    fn lay(b: &Body, _: f32) -> Page {
        let n = |t: &str| t.chars().count() as f32 * 10.0 + 26.0;
        match b {
            Body::Empty => Page::default(),
            Body::Caption(text) => Page {
                w: n(text),
                h: 26.0,
                ..Page::default()
            },
            Body::Question { text, .. } => {
                let w = n(text) + 90.0;
                let button = |x| Rect {
                    x,
                    y: 4.0,
                    w: 44.0,
                    h: 22.0,
                };
                Page {
                    w,
                    h: 30.0,
                    no: button(w - 96.0),
                    yes: button(w - 48.0),
                }
            }
        }
    }

    struct Play {
        s: Scene,
        w: World,
        t: f64,
    }
    impl Play {
        fn new(look: Look) -> Self {
            let mut p = Self {
                s: Scene::new(look),
                w: WORLD,
                t: 0.0,
            };
            p.run(0.02);
            p.s.tell(Msg::Mic(true));
            p
        }
        fn run(&mut self, secs: f64) -> Picture {
            self.shot(secs).picture
        }
        fn shot(&mut self, secs: f64) -> Shot {
            let end = self.t + secs;
            loop {
                self.t += 1.0 / 60.0;
                let shot = self.s.step(self.t, &self.w, &mut lay);
                if self.t >= end {
                    return shot;
                }
            }
        }
        fn ask(&mut self, id: &str) {
            self.s.tell(Msg::Ask(Question {
                id: id.into(),
                text: "按下「提交按钮」？".into(),
                no: "不按".into(),
                yes: "按下".into(),
                at: Some([1177.0, 571.0]),
            }));
        }
        fn click(&mut self, p: [f32; 2]) -> Option<Reply> {
            self.s.click(p, &self.w)
        }
        fn find(&self, yes: bool) -> [f32; 2] {
            let at = self.s.page_at(&self.w);
            let b = if yes { self.s.page.yes } else { self.s.page.no };
            [at[0] + b.x + b.w / 2.0, at[1] + b.y + b.h / 2.0]
        }
    }
    fn caption(text: &str) -> Body {
        Body::Caption(text.into())
    }
    fn tip(p: &Picture) -> Tip {
        p.tip.expect("a pointer")
    }

    #[test]
    fn the_island_opens_for_words_and_closes_again() {
        let mut p = Play::new(Look::default());
        let i = p.run(2.0).isle;
        assert_eq!([i.w, i.h], BEAD);
        assert_eq!(
            (i.orb.kind, i.orb.at, i.orb.shown),
            (Kind::Listening, [24.0, 12.0], 1.0)
        );
        // While somebody talks there is the light of the voice, and the words have it to
        // themselves.
        p.s.tell(Msg::Hearing(true));
        p.s.tell(Msg::Words {
            mine: true,
            text: "把这张发票填进去".into(),
            done: false,
        });
        let i = p.run(1.5).isle;
        assert_eq!(
            [i.w, i.h, i.words, i.glow, i.orb.shown],
            [106.0, 26.0, 1.0, 1.0, 0.0]
        );
        assert_eq!(*p.s.body(), caption("把这张发票填进去"));
        assert_eq!(p.s.page_at(&p.w), [667.0, 5.0]);
        // Then the orb stands beside them, until they are read.
        p.s.tell(Msg::Hearing(false));
        let i = p.run(1.2).isle;
        assert_eq!([i.w, i.orb.at[0], i.orb.at[1]], [129.0, 19.0, 13.0]);
        assert_eq!((i.orb.kind, i.words), (Kind::Solving, 1.0));
        assert_eq!(p.s.page_at(&p.w), [678.5, 5.0]);
        let i = p.run(2.5).isle;
        assert_eq!([i.w, i.h, i.words, i.glow], [BEAD[0], BEAD[1], 0.0, 0.0]);
    }

    #[test]
    fn the_orb_shows_what_the_model_does() {
        let mut p = Play::new(Look::default());
        let kind = |p: &mut Play| p.run(0.8).isle.orb.kind;
        assert_eq!(kind(&mut p), Kind::Listening);
        // It was told something.
        p.s.tell(Msg::Sent);
        assert_eq!(kind(&mut p), Kind::Solving);
        p.s.tell(Msg::Working(true));
        assert_eq!(kind(&mut p), Kind::Working);
        p.ask("a1");
        assert_eq!(kind(&mut p), Kind::Breathing);
        p.s.tell(Msg::Settled("a1".into()));
        assert_eq!(kind(&mut p), Kind::Working);
        p.s.tell(Msg::Done { cut: false });
        assert_eq!(kind(&mut p), Kind::Listening);
        // A noise that was no request: it does not think about it for ever.
        p.s.tell(Msg::Hearing(true));
        p.run(1.0);
        p.s.tell(Msg::Hearing(false));
        assert_eq!(kind(&mut p), Kind::Solving);
        p.run(PATIENCE);
        assert_eq!(kind(&mut p), Kind::Listening);
    }

    #[test]
    fn nothing_changes_while_nothing_happens() {
        let mut p = Play::new(Look::default());
        let same = |p: &mut Play| {
            let (a, b) = (p.run(4.0), p.run(1.0));
            assert_eq!(
                (a.edge, a.isle, a.tip, a.mark),
                (b.edge, b.isle, b.tip, b.mark)
            );
            assert_eq!((a.edge.line, a.edge.thin), (LINE, THIN));
        };
        same(&mut p);
        // Nor after a turn.
        p.s.tell(Msg::Hearing(true));
        p.w.mic = 0.6;
        p.run(1.0);
        p.w = WORLD;
        p.s.tell(Msg::Hearing(false));
        p.s.tell(Msg::Working(true));
        p.run(1.0);
        p.s.tell(Msg::Done { cut: false });
        same(&mut p);
    }

    #[test]
    fn one_plain_colour_at_a_time() {
        let mut p = Play::new(Look::default());
        let e = p.run(1.0).edge;
        assert_eq!([e.pulse, e.beam], [0.0; 2]);
        p.w.voice = 0.5;
        p.w.sounding = true;
        let e = p.run(1.5).edge;
        assert_eq!((e.color, e.line), (IT, IT));
        assert!(
            e.pulse > 0.79 && e.beam == 0.0 && e.levels.iter().all(|l| *l > 0.7),
            "{e:?}"
        );
        // The loudspeaker is heard by the microphone as well; that is not the person.
        p.w.mic = 0.5;
        assert_eq!(p.run(1.0).edge.color, IT);
        p.s.tell(Msg::Hearing(true));
        assert_eq!(p.run(1.0).edge.color, YOU);
        p.s.tell(Msg::Hearing(false));
        p.w = WORLD;
        // While the model works one light travels round the screen, and nothing breathes.
        p.s.tell(Msg::Working(true));
        let e = p.run(2.0).edge;
        assert_eq!((e.color, e.pulse), (IT, 0.0));
        assert!(e.beam > 0.94);
        let on = p.run(1.0).edge.turn - e.turn;
        assert!((on - 1.0 / ROUND).abs() < 0.01, "{on}");
        // A question is the person's turn.
        p.ask("a1");
        let e = p.run(2.0).edge;
        assert_eq!((e.color, e.beam, e.levels), (YOU, 0.0, [0.55; 9]));
        assert!((e.pulse - 0.6).abs() < 0.01);
    }

    #[test]
    fn a_voice_is_seen_before_the_gateway_knows_of_it() {
        let mut p = Play::new(Look::default());
        p.w.mic = 0.08;
        assert_eq!(p.run(1.0).isle.glow, 0.0, "a fan is no voice");
        p.w.mic = 0.5;
        assert!(p.run(0.3).isle.glow > 0.7);
        // The gaps between words are not the end of it.
        p.w.mic = 0.0;
        assert!(p.run(0.2).edge.pulse > 0.5);
        assert!(p.run(2.0).isle.glow == 0.0);
        // While the model works, its clicks and keys are heard, too.
        p.s.tell(Msg::Working(true));
        p.w.mic = 0.5;
        assert_eq!(p.run(1.0).isle.glow, 0.0);
        p.s.tell(Msg::Hearing(true));
        assert!(p.run(0.5).isle.glow > 0.7);
    }

    #[test]
    fn a_question_is_answered_by_its_own_buttons_only() {
        let mut p = Play::new(Look::default());
        p.ask("a1");
        p.ask("a2");
        p.run(0.3);
        // Too soon: the click was meant for whatever was there before.
        assert_eq!(p.click(p.find(true)), None);
        let ring = p.run(0.7).mark.expect("a ring round the target");
        assert_eq!((ring.at, ring.color), ([1177.0, 571.0], YOU));
        // Beside the buttons nothing happens; above all it does not mute.
        let i = p.s.isle(&p.w);
        assert_eq!(p.click([i.x + 40.0, i.y + 15.0]), None);
        assert!(p.s.listening());
        let yes = p.find(true);
        let answer = |id: &str, yes| Some(Reply::Answer { id: id.into(), yes });
        assert_eq!(p.click(yes), answer("a1", true));
        // The next question may not be answered by a second click of a double click.
        assert_eq!(p.click(yes), None);
        p.run(0.6);
        assert_eq!(p.click(p.find(false)), answer("a2", false));
        p.run(1.0);
        assert_eq!(p.s.isle(&p.w).w, BEAD[0]);
    }

    #[test]
    fn a_question_settled_elsewhere_goes_away() {
        let mut p = Play::new(Look::default());
        p.ask("a1");
        p.run(1.0);
        p.s.tell(Msg::Settled("a1".into()));
        let q = p.run(1.0);
        assert_eq!(q.isle.w, BEAD[0]);
        assert!(q.mark.is_none());
        p.ask("a2");
        p.run(1.0);
        p.s.tell(Msg::Done { cut: true });
        assert_eq!(p.run(1.0).isle.w, BEAD[0]);
    }

    #[test]
    fn a_click_on_the_drop_mutes_and_a_second_one_listens() {
        let mut p = Play::new(Look::default());
        p.w.mic = 0.8;
        assert!(p.run(1.5).edge.pulse > 0.79);
        assert_eq!(p.click([720.0, 16.0]), Some(Reply::Listen(false)));
        let q = p.run(2.0);
        assert!(q.edge.dark(), "{:?}", q.edge);
        assert_eq!((q.isle.glow, q.isle.orb.shown), (0.0, 0.45));
        assert_eq!(*p.s.body(), caption("没在听，点一下继续"));
        assert_eq!(p.click([720.0, 16.0]), Some(Reply::Listen(true)));
        let e = p.run(2.0).edge;
        assert!(e.pulse > 0.79 && e.thin == THIN);
        p.s.tell(Msg::Mic(false));
        assert_eq!(p.click([720.0, 16.0]), None);
        p.run(0.1);
        assert_eq!(*p.s.body(), caption("没接麦克风"));
    }

    #[test]
    fn the_pointer_takes_the_colour_of_whoever_moves_it() {
        let mut p = Play::new(Look::default());
        assert_eq!(tip(&p.run(1.0)).color, YOU);
        p.s.tell(Msg::Working(true));
        for i in 0..30 {
            p.w.pointer = Some([700.0 + i as f32 * 12.0, 500.0]);
            p.s.tell(Msg::At([700.0 + i as f32 * 12.0, 500.0]));
            p.run(0.016);
        }
        let q = p.run(0.5);
        assert_eq!((tip(&q).color, tip(&q).at), (IT, [1048.0, 500.0]));
        // Between two actions it stays the model's; when the turn is over it does not.
        p.s.tell(Msg::Working(false));
        assert_eq!(tip(&p.run(1.5)).color, IT);
        p.s.tell(Msg::Done { cut: false });
        assert_eq!(tip(&p.run(1.5)).color, YOU);
    }

    #[test]
    fn a_press_makes_a_ripple() {
        let mut p = Play::new(Look::default());
        p.run(1.0);
        p.s.tell(Msg::Working(true));
        p.s.tell(Msg::Press([700.0, 500.0]));
        let q = p.run(0.03);
        assert!(tip(&q).size < 0.95);
        let m = q.mark.expect("a ripple");
        assert_eq!((m.at, m.color), ([700.0, 500.0], IT));
        let q = p.run(1.0);
        assert_eq!((tip(&q).size, q.mark), (1.0, None));
    }

    #[test]
    fn the_person_takes_over() {
        let mut p = Play::new(Look::default());
        p.s.tell(Msg::Working(true));
        p.s.tell(Msg::At([700.0, 500.0]));
        p.ask("a1");
        p.run(1.0);
        p.s.tell(Msg::Taken);
        let q = p.run(1.0);
        assert_eq!(tip(&q).color, YOU);
        assert_eq!(*p.s.body(), caption("你来，我停手了。"));
        assert_eq!(p.run(3.0).isle.w, BEAD[0]);
    }

    #[test]
    fn a_text_cursor_is_left_alone_unless_the_model_moves_it() {
        let mut p = Play::new(Look::default());
        assert!(p.shot(0.5).stands_in);
        p.w.arrow = false;
        let shot = p.shot(0.5);
        assert!(!shot.stands_in && shot.picture.tip.is_none());
        p.s.tell(Msg::At([700.0, 500.0]));
        assert!(p.shot(0.1).stands_in);
        p.w.pointer = None;
        assert!(!p.shot(0.5).stands_in, "not on this monitor");
        let mut p = Play::new(Look {
            pointer: false,
            ..Look::default()
        });
        assert!(!p.shot(0.5).stands_in, "the system's own is wanted");
    }

    #[test]
    fn a_rehearsal_has_a_pointer_of_its_own() {
        let mut p = Play::new(Look {
            rehearsal: true,
            ..Look::default()
        });
        p.run(0.5);
        p.s.tell(Msg::Working(true));
        p.s.tell(Msg::At([100.0, 100.0]));
        assert!(
            tip(&p.run(0.03)).at[0] > 300.0,
            "it glides, it does not jump"
        );
        assert_eq!(tip(&p.run(1.0)).at, [100.0, 100.0]);
        // The person's mouse did not move, so the model keeps the pointer; now it moves.
        p.s.tell(Msg::Done { cut: false });
        assert_eq!(tip(&p.run(1.0)).at, [100.0, 100.0]);
        p.w.pointer = Some([720.0, 500.0]);
        assert_eq!(tip(&p.run(1.0)).at, [720.0, 500.0]);
    }

    #[test]
    fn calm_has_no_spring_and_nothing_that_travels() {
        let mut p = Play::new(Look {
            calm: true,
            ..Look::default()
        });
        p.run(1.0);
        p.ask("a1");
        assert_eq!(p.run(0.02).isle.w, p.s.page.w + SIDE);
        let (a, b) = (p.run(2.0), p.run(1.0));
        assert_eq!((a.edge, a.isle), (b.edge, b.isle));
        p.s.tell(Msg::Settled("a1".into()));
        p.s.tell(Msg::Working(true));
        let (a, b) = (p.run(2.0), p.run(1.0));
        assert_eq!((a.edge, a.isle, a.edge.beam), (b.edge, b.isle, 0.0));
        assert_eq!((a.edge.line, a.isle.orb.kind), (IT, Kind::Working));
    }
}
