//! What is going on, and how it looks.
//!
//! The scene hears from the client who talks, who works and what waits for an answer, and turns
//! it into one [`Picture`] after the other. It knows nothing about windows. Lengths are logical
//! pixels from the top left corner of the monitor.

use std::collections::VecDeque;

use kotodama_proto::{collaboration::caption_contrast, ActionStatus, Annotation};

use crate::annotations::Annotations;
use crate::border::{Edge, Voices};
pub use crate::dock::Dock;
use crate::dock::{Gesture, INSET};
use crate::glow::Voice;
use crate::orb::{self, Kind};
use crate::paint::{mix, soft};
use crate::words::{Source, Words};

/// The two colours: pale blue is the person, pale apricot the model. One at a time, and plain.
pub const YOU: [u8; 3] = [156, 203, 255];
pub const IT: [u8; 3] = [255, 203, 153];
/// The line round the screen while nothing goes on, and how strong it is.
const LINE: [u8; 3] = [196, 206, 220];
const THIN: f32 = 0.3;
/// Size of the island when it has nothing to say.
pub const BEAD: [f32; 2] = [48.0, 24.0];
const ISLE_RADIUS: f32 = 13.0;
/// Room left of the words for the orb.
const SIDE: f32 = 23.0;
/// A separate control, independent of the current caption and microphone.
pub(crate) const STOP_SIZE: [f32; 2] = [58.0, 22.0];
const STOP_SPACE: f32 = STOP_SIZE[0] + 4.0;
/// A circular microphone control and a gap beside the stop pill.
const MIC_SPACE: f32 = STOP_SIZE[1] + 6.0;
/// Room for a numbered step, its label and a two-digit wait counter.
/// Reserve it once, so both the visible controls and their native input
/// region stay put when the executor and the model take turns.
const STATUS_WIDTH: f32 = 256.0;
/// The light that travels round the screen needs this many seconds.
const ROUND: f32 = 6.0;
/// The model counts as working this long after its last action: it is choosing the next one.
const BETWEEN: f64 = 2.5;
/// A question takes no answer this soon after it appeared: the click was meant for what was there.
const SETTLE: f64 = 0.5;
/// The model's pointer stays this long after it moved last.
const STAYS: f64 = 4.0;
/// Seconds the ripple of a click lasts.
const RIPPLE: f32 = 0.85;
/// A sound alone might never lead to a request.
const PATIENCE: f64 = 20.0;
// Leave Stop available across a slow direct response. Also bound the
// fallback for older peers that never send a turn boundary.
const STEP_TIMEOUT: f64 = 100.0;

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
    /// Non-interactive guidance, already mapped to device pixels on this monitor.
    Annotation(Annotation),
    /// Session-only subtitle colours. Each missing component restores its default.
    CaptionStyle {
        text_color: Option<[u8; 3]>,
        background: Option<[u8; 3]>,
    },
    /// Show the latest allowance threshold when the island is idle.
    BudgetNotice {
        tokens: bool,
        percent: u8,
    },
    /// Usage needs confirmation. Only explicit renewal resumes the session.
    BudgetPaused(bool),
    /// Whether there is a microphone to listen with.
    Mic(bool),
    /// A muted microphone can still be switched back on here.
    Listening(bool),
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
    /// Only the executor starts steps. A provisional or queued action is
    /// not necessarily the one under the pointer.
    Step {
        id: String,
        label: &'static str,
        rehearsal: bool,
    },
    StepResult {
        id: String,
        status: ActionStatus,
    },
    /// The model's own pointer is here now, if it has one;
    At([f32; 2]),
    /// it pressed a mouse button here,
    Press([f32; 2]),
    /// or typed.
    Key,
    Ask(Question),
    /// This question needs no answer any more.
    Settled(String),
    /// The person stopped the model.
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
    Stop,
    Listen(bool),
    Dock(Dock),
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
    /// The native input pad is rectangular. Exclude its transparent corners.
    fn contains_island(&self, [x, y]: [f32; 2]) -> bool {
        let r = ISLE_RADIUS.min(self.h / 2.0).min(self.w / 2.0);
        let dx = (x - self.x - self.w / 2.0).abs() - (self.w / 2.0 - r);
        let dy = (y - self.y - self.h / 2.0).abs() - (self.h / 2.0 - r);
        dx.max(0.0).hypot(dy.max(0.0)) <= r
    }

    /// Signed distance to a horizontal pill. Shared by rasterization and
    /// hit testing so the transparent corners cannot trigger a stop.
    pub(crate) fn pill_distance(&self, [x, y]: [f32; 2]) -> f32 {
        let r = self.h / 2.0;
        let dx = x - self.x;
        (dx - dx.clamp(r, (self.w - r).max(r))).hypot(y - self.y - r) - r
    }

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
    /// How loud the person and the model are, 0 to 1.
    pub mic: f32,
    pub voice: f32,
    /// Speech is being played, even if it pauses.
    pub sounding: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct Look {
    /// How strong the line round the screen is: 1 as designed, 0 not at all.
    pub line: f32,
    /// No motion beyond what is needed.
    pub calm: bool,
}

impl Default for Look {
    fn default() -> Self {
        Self {
            line: 1.0,
            calm: false,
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

/// Validated overrides for an ordinary subtitle. The default keeps the
/// original glyphs, dark background and full voice glow.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CaptionColors {
    pub(crate) text_color: Option<[u8; 3]>,
    pub(crate) background: Option<[u8; 3]>,
}

impl CaptionColors {
    fn checked(text_color: Option<[u8; 3]>, background: Option<[u8; 3]>) -> Self {
        // Compare the effective sRGB colours, even when just one is supplied.
        let text = text_color.unwrap_or(crate::letters::TEXT);
        let fill = background.unwrap_or(crate::paint::INK);
        if caption_contrast(text, fill) < 4.5 {
            return Self::default();
        }
        Self {
            text_color,
            background,
        }
    }
}

/// While busy the island has separate controls for listening and stopping.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MicButton {
    pub rect: Rect,
    pub listening: bool,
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
    pub caption: CaptionColors,
    /// Stop pill in logical monitor coordinates, shared with input.
    pub stop: Option<Rect>,
    pub mic: Option<MicButton>,
    pub orb: Orb,
    /// The light of whoever talks, how visible it is, and its colour.
    pub voice: Voice,
    pub glow: f32,
    pub color: [u8; 3],
    pub calm: bool,
}

/// The model's pointer.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Tip {
    /// The point it points at.
    pub at: [f32; 2],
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
    /// The native input window may take clicks unless it has to step aside.
    pub clickable: bool,
}

/// The model's pointer.
#[derive(Default)]
struct Hand {
    /// Where it is, once it has been somewhere.
    at: Option<[f32; 2]>,
    dip: f32,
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

struct Step {
    id: String,
    label: &'static str,
    rehearsal: bool,
    number: u32,
    result: Option<ActionStatus>,
    since: f64,
}

impl Step {
    fn caption(&self, now: f64) -> String {
        let prefix = if self.rehearsal { "演练 · " } else { "" };
        let mut line = format!("{prefix}第 {} 步 · {}", self.number, self.label);
        let elapsed = (now - self.since) as u32;
        match self.result {
            Some(ActionStatus::Stale) => line.push_str(" · 画面已变，跳过"),
            Some(ActionStatus::Failed) => line.push_str(" · 失败"),
            Some(ActionStatus::Cancelled) => line.push_str(" · 已取消"),
            Some(ActionStatus::Blocked) => line.push_str(" · 已拦截"),
            Some(ActionStatus::Done) if elapsed >= 2 => {
                line.push_str(&format!(" · 等待模型 {elapsed} 秒"));
            }
            _ => {}
        }
        line
    }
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
    /// Fallback when the model is busy but no transcript is visible.
    status: Option<&'static str>,
    /// Width reserved for the controls in both layout and animation.
    controls: f32,
}

pub struct Scene {
    look: Look,
    density: f32,
    pub(crate) annotations: Annotations,
    dock: Dock,
    gesture: Option<Gesture>,
    budget_paused: bool,
    now: f64,
    born: Option<f64>,
    has_mic: bool,
    listening: bool,
    hearing: bool,
    working: bool,
    worked: f64,
    step: Option<Step>,
    stop_button: Option<Rect>,
    mic_button: Option<Rect>,
    /// Local microphone feedback only fills an otherwise idle island.
    mic_hint_until: f64,
    /// The playback meter can lag behind a local stop.
    hushed: bool,
    /// When the model last moved its pointer.
    moved: f64,
    questions: VecDeque<Question>,
    asked: f64,
    ring_at: Option<[f32; 2]>,
    words: Words,
    body: Body,
    source: Source,
    caption_style: CaptionColors,
    page: Page,
    page_for: f32,
    open: bool,
    /// The mouse is over the island.
    hot: bool,
    /// The person talks, and when their voice was last heard.
    talks: bool,
    heard: f64,
    /// Start time and timeout. A submitted request can take longer than a
    /// gap in microphone activity.
    told: Option<(f64, f64)>,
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
        Self::with_density(look, 1.0)
    }

    pub(crate) fn with_density(look: Look, density: f32) -> Self {
        Self {
            look,
            density,
            annotations: Annotations::default(),
            dock: Dock::Center,
            gesture: None,
            budget_paused: false,
            now: 0.0,
            born: None,
            has_mic: false,
            listening: false,
            hearing: false,
            working: false,
            worked: f64::MIN,
            step: None,
            stop_button: None,
            mic_button: None,
            mic_hint_until: f64::MIN,
            hushed: false,
            moved: f64::MIN,
            questions: VecDeque::new(),
            asked: 0.0,
            ring_at: None,
            words: Words::default(),
            body: Body::Empty,
            source: Source::Notice,
            caption_style: CaptionColors::default(),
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
            hand: Hand::default(),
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
            Msg::CaptionStyle {
                text_color,
                background,
            } => {
                self.caption_style = CaptionColors::checked(text_color, background);
            }
            Msg::BudgetNotice { tokens, percent } => {
                if !self.budget_paused {
                    self.words.budget_notice(now, tokens, percent);
                }
            }
            Msg::Annotation(mark) => {
                if !self.budget_paused {
                    self.annotations.apply(mark, now);
                }
            }
            Msg::BudgetPaused(paused) => {
                if paused && !self.budget_paused {
                    self.stop();
                    self.words.clear();
                    self.set_listening(false);
                }
                self.budget_paused = paused;
            }
            Msg::Mic(there) => {
                if self.has_mic != there {
                    self.has_mic = there;
                    self.mic_hint_until = f64::MIN;
                    self.set_listening(there);
                }
            }
            Msg::Listening(on) => self.set_listening(on),
            // Capture and recognition may still drain after the route changed.
            // A late speech start would discard the model's pending captions.
            Msg::Hearing(on) => {
                if self.listening && self.hearing != on {
                    if on {
                        self.annotations.reset_dismissals();
                    } else {
                        self.told = Some((now, PATIENCE));
                    }
                    self.hearing = on;
                    self.words.hearing(now, on);
                }
            }
            Msg::Words {
                mine: true, text, ..
            } => {
                if self.listening {
                    self.words.mine(now, &text);
                }
            }
            Msg::Words { text, done, .. } => {
                self.told = None;
                self.hushed = false;
                self.words.its(&text, done);
            }
            Msg::Sent => {
                self.disarm_stop();
                self.annotations.reset_dismissals();
                self.step = None;
                self.told = Some((now, STEP_TIMEOUT));
            }
            Msg::Step {
                id,
                label,
                rehearsal,
            } => {
                if self.working && !self.budget_paused {
                    let number = self.step.as_ref().map_or(1, |s| s.number.saturating_add(1));
                    self.step = Some(Step {
                        id,
                        label,
                        rehearsal,
                        number,
                        result: None,
                        since: now,
                    });
                }
            }
            Msg::StepResult { id, status } => {
                if let Some(s) = self
                    .step
                    .as_mut()
                    .filter(|s| s.id == id && s.result.is_none())
                {
                    s.result = Some(status);
                    s.since = now;
                }
            }
            Msg::Working(on) => {
                // The worker drains a cancelled queue asynchronously. A late
                // idle notification must not start another between-actions timer.
                if self.working != on {
                    self.told = None;
                    self.working = on;
                    self.worked = now;
                }
            }
            Msg::At(p) => {
                self.hand.at = Some(p);
                self.moved = now;
            }
            Msg::Press(p) => {
                self.tap = Some((p, 0.0));
                self.hand.dip = 1.0;
            }
            Msg::Key => self.hand.dip = self.hand.dip.max(0.4),
            Msg::Ask(q) => {
                self.disarm_stop();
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
                self.words.clear();
                self.words.note(now, "停手了。", 1.6);
            }
            Msg::Done { cut } => {
                if cut {
                    self.stop();
                } else {
                    self.disarm_stop();
                    self.words.done();
                    self.told = None;
                    self.working = false;
                    self.worked = f64::MIN;
                    self.step = None;
                }
            }
            Msg::Note(text) => {
                self.told = None;
                let secs = crate::words::reading(&text) + 1.0;
                self.words.note(now, &text, secs);
            }
            Msg::Quit => self.stop(),
        }
    }

    fn hide_caption(&mut self, source: Source) {
        if self.source == source {
            self.body = Body::Empty;
            self.bead.words = 0.0;
        }
    }

    /// Only the capture route changed. Cancellation, including a legacy
    /// peer's explicit cancellation, arrives separately via Taken or Done.
    fn set_listening(&mut self, on: bool) {
        self.listening = self.has_mic && on && !self.budget_paused;
        if self.listening {
            self.mic_hint_until = f64::MIN;
        } else {
            self.hearing = false;
            self.talks = false;
            self.heard = f64::MIN;
            self.words.drop_mine();
            self.hide_caption(Source::User);
        }
    }

    fn stop(&mut self) {
        self.words.drop_its();
        self.hushed = true;
        self.hide_caption(Source::Model);
        self.mic_hint_until = f64::MIN;
        self.words.clear_budget();
        self.annotations.clear();
        self.cancel_gesture();
        self.told = None;
        self.working = false;
        self.worked = f64::MIN;
        self.step = None;
        self.moved = f64::MIN;
        self.questions.clear();
    }

    fn settle(&mut self, id: &str) {
        let first = self.questions.front().is_some_and(|q| q.id == id);
        self.questions.retain(|q| q.id != id);
        if first {
            self.asked = self.now;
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
            x: self.dock.left(world.size[0], d.w, self.gesture.as_ref()),
            y: world.top,
            w: d.w,
            h: d.h,
        }
    }

    /// Where the words in it begin: at its right end, so that the orb has its room, and never
    /// further left than it does.
    pub fn page_at(&self, world: &World) -> [f32; 2] {
        let i = self.isle(world);
        let controls = if self.mic_button.is_some() {
            STOP_SPACE + MIC_SPACE
        } else if self.stop_button.is_some() {
            STOP_SPACE
        } else {
            0.0
        };
        let mut aside = (i.w - controls - self.page.w).max(0.0);
        if controls > 0.0 && self.source == Source::Notice {
            // Keep short activity labels near the orb. The text compositor
            // clips the trailing edge before either control during expansion.
            aside = aside.min(SIDE);
        }
        [i.x + aside, i.y + (i.h - self.page.h) / 2.0]
    }

    /// The text bitmap is composited at a whole device pixel, even when the
    /// island is centred on a half point. Hit testing must use the same origin.
    pub(crate) fn page_pixels(&self, world: &World) -> [i32; 2] {
        self.page_at(world)
            .map(|v| (v * self.density).round() as i32)
    }

    /// The button under `p`: `Some(true)` for yes.
    pub fn button(&self, p: [f32; 2], world: &World) -> Option<bool> {
        if self.questions.is_empty()
            || self.now - self.asked < SETTLE
            || !self.open
            || !matches!(self.body, Body::Question { .. })
            || self.bead.words < 0.5
            || !self.isle(world).contains_island(p)
        {
            return None;
        }
        let at = self.page_pixels(world);
        let p = [0, 1].map(|i| (p[i] * self.density - at[i] as f32) / self.density);
        let hit = |r: Rect| r.w > 0.0 && r.h > 0.0 && r.pill_distance(p) <= 0.0;
        match (hit(self.page.no), hit(self.page.yes)) {
            (true, false) => Some(false),
            (false, true) => Some(true),
            _ => None,
        }
    }

    /// The mouse is over the island, or left it.
    pub fn hover(&mut self, on: bool) {
        self.hot = on || self.gesture.is_some();
    }

    /// Snapshot the action under the pointer. An approval must already be
    /// settled at mouse-down, and still be the same question on release.
    fn target(&self, p: [f32; 2], world: &World) -> Option<Reply> {
        if self.budget_paused || !self.isle(world).contains_island(p) {
            return None;
        }
        if let Some(q) = self.questions.front() {
            return Some(Reply::Answer {
                id: q.id.clone(),
                yes: self.button(p, world)?,
            });
        }
        // A disappearing question is still visible for a few frames.
        if matches!(self.body, Body::Question { .. }) && self.bead.words > 0.0 {
            return None;
        }
        if let Some(r) = self.stop_button {
            if self.has_mic && self.mic_button.is_some_and(|m| m.pill_distance(p) <= 0.0) {
                return Some(Reply::Listen(!self.listening));
            }
            return (!self.hushed && r.pill_distance(p) <= 0.0).then_some(Reply::Stop);
        }
        // Only a deliberate local mute can offer a tap to resume. In particular
        // a final caption can still occupy the entire former Stop target.
        if self.working || self.now - self.worked < BETWEEN {
            return None;
        }
        if self.open {
            return match self.source {
                Source::User if self.listening => Some(Reply::Listen(false)),
                Source::MicHint
                    if self.has_mic
                        && !self.listening
                        && self.now < self.mic_hint_until
                        && self.bead.words >= 0.5 =>
                {
                    Some(Reply::Listen(true))
                }
                _ => None,
            };
        }
        // Cancellation can erase the words instantly while the island is
        // still wide. Wait for the orb to return to its idle position too.
        (self.bead.words == 0.0 && self.bead.aside == 0.0).then_some(Reply::Listen(!self.listening))
    }

    pub(crate) fn begin(&mut self, p: [f32; 2], world: &World) {
        self.cancel_gesture();
        let isle = self.isle(world);
        if isle.contains_island(p) {
            self.gesture = Some(Gesture::new(p, isle, self.target(p, world)));
        }
    }

    pub(crate) fn drag(&mut self, p: [f32; 2]) {
        if let Some(g) = &mut self.gesture {
            g.update(p);
        }
    }

    pub(crate) fn release(&mut self, p: [f32; 2], world: &World) -> Option<Reply> {
        let mut g = self.gesture.take()?;
        g.update(p);
        if let Some(dock) = g.drop_at(world.size[0], self.bead.w) {
            let changed = self.dock != dock;
            self.dock = dock;
            return changed.then_some(Reply::Dock(dock));
        }
        if g.target.is_some() && g.target == self.target(p, world) {
            return self.click(p, world);
        }
        None
    }

    #[cfg(any(windows, test))]
    pub(crate) fn end_drag(&mut self, p: [f32; 2], world: &World) -> Option<Reply> {
        self.gesture.as_mut()?.target = None;
        self.release(p, world)
    }

    pub(crate) fn cancel_gesture(&mut self) {
        self.gesture = None;
    }

    pub(crate) fn dismiss_annotations(&mut self) {
        self.cancel_gesture();
        self.annotations.dismiss_all();
    }

    // A press belongs to one turn. An intervening question or turn boundary
    // invalidates its click even if the next stop appears at the same spot.
    fn disarm_stop(&mut self) {
        if let Some(g) = &mut self.gesture {
            if g.target == Some(Reply::Stop) {
                g.target = None;
            }
        }
    }

    pub(crate) fn pressed(&self) -> bool {
        self.gesture.is_some()
    }

    /// The person clicked on the island.
    pub fn click(&mut self, p: [f32; 2], world: &World) -> Option<Reply> {
        let reply = self.target(p, world)?;
        match &reply {
            Reply::Answer { id, .. } => self.settle(id),
            Reply::Stop => self.tell(Msg::Taken),
            Reply::Listen(on) => {
                if !self.has_mic {
                    self.mic_hint_until = self.now + 2.2;
                    return None;
                }
                self.set_listening(*on);
                if !on && self.stop_button.is_none() {
                    self.mic_hint_until = self.now + 2.6;
                }
            }
            Reply::Dock(_) => unreachable!("only a drag changes the dock"),
        }
        Some(reply)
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
        self.annotations.expire(now);

        let n = self.look_round(now, world);
        self.track_words(now, world, &n, lay);
        let tip = self.track_pointer(dt, &n);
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
            clickable: n.status.is_none() || isle.stop.is_some(),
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
        let sounding = world.sounding || world.voice > 0.004;
        self.hushed &= sounding && !drives && self.told.is_none();
        let it = if self.hushed { 0.0 } else { world.voice };
        let replying = sounding && !self.hushed;
        let voice = self.talks || replying;
        let waiting = self.step.as_ref().is_some_and(|s| {
            matches!(s.result, Some(ActionStatus::Done | ActionStatus::Stale))
                && now - s.since < STEP_TIMEOUT
        });
        let thinking = (waiting || self.told.is_some_and(|(t, timeout)| now - t < timeout))
            && !voice
            && !asking
            && !drives;
        let status = if asking || self.budget_paused {
            None
        } else if drives {
            Some("执行中")
        } else if replying || self.words.streaming() {
            Some("回复中")
        } else if thinking {
            Some("思考中")
        } else {
            None
        };
        Now {
            you,
            it,
            voice,
            asking,
            drives,
            thinking,
            status,
            controls: match status {
                None => 0.0,
                Some(_) if self.has_mic => STOP_SPACE + MIC_SPACE,
                Some(_) => STOP_SPACE,
            },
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

    fn track_words(
        &mut self,
        now: f64,
        world: &World,
        n: &Now,
        lay: &mut dyn FnMut(&Body, f32) -> Page,
    ) {
        let current = self
            .step
            .as_ref()
            .filter(|_| !n.voice && (n.drives || n.thinking));
        let said = self.words.step(now, world.sounding && !self.hushed);
        let (body, source) = match (self.questions.front(), said, n.status, current) {
            _ if self.budget_paused => (
                Some(Body::Caption("会话已暂停，请确认用量".into())),
                Source::Notice,
            ),
            (Some(q), _, _, _) => (
                Some(Body::Question {
                    text: q.text.clone(),
                    no: q.no.clone(),
                    yes: q.yes.clone(),
                }),
                Source::Notice,
            ),
            // A replaceable action caption may otherwise survive several
            // subsequent silent steps. Never cover speech, notes or approvals.
            (None, None | Some((_, Source::Model)), Some(_), Some(step)) => {
                (Some(Body::Caption(step.caption(now))), Source::Notice)
            }
            (None, Some((text, source)), _, _) => (Some(Body::Caption(text.to_string())), source),
            (None, None, Some(status), _) => {
                let label = match self.told {
                    Some((t, _)) if n.thinking && now - t >= 2.0 => {
                        format!("等待模型 {} 秒", (now - t) as u32)
                    }
                    _ => status.into(),
                };
                (Some(Body::Caption(label)), Source::Notice)
            }
            (None, None, None, _) if !n.voice => match self.words.reminder(now) {
                Some(text) => (Some(Body::Caption(text)), Source::Notice),
                None if now < self.mic_hint_until && self.has_mic => (
                    Some(Body::Caption("没在听，点一下继续".into())),
                    Source::MicHint,
                ),
                None if now < self.mic_hint_until => {
                    (Some(Body::Caption("没接麦克风".into())), Source::Notice)
                }
                None => (None, Source::Notice),
            },
            _ => (None, Source::Notice),
        };
        self.open = body.is_some();
        let widest = (world.size[0] - 2.0 * INSET - SIDE - n.controls).max(1.0);
        if let Some(body) = body {
            if body != self.body {
                // Words of the same person go on; anything else fades in anew.
                let goes_on = source == self.source
                    && matches!((&body, &self.body), (Body::Caption(_), Body::Caption(_)));
                if !goes_on {
                    self.bead.words = 0.0;
                }
                self.body = body;
                self.page_for = 0.0;
            }
            self.source = source;
        }
        if self.page_for != widest && self.body != Body::Empty {
            self.page_for = widest;
            self.page = lay(&self.body, widest);
        }
    }

    /// The model's pointer is there while it works, and a little longer.
    fn track_pointer(&mut self, dt: f32, n: &Now) -> Option<Tip> {
        let hand = &mut self.hand;
        let at = hand.at?;
        let on = n.drives
            || n.asking
            || self.now - self.moved < STAYS
            || n.thinking && self.step.is_some() && self.moved != f64::MIN;
        hand.shown = toward(hand.shown, on as u8 as f32, if on { 20.0 } else { 7.0 }, dt);
        hand.dip = toward(hand.dip, 0.0, 9.0, dt);
        (hand.shown > 0.0).then_some(Tip {
            at,
            size: 1.0 - 0.14 * hand.dip,
            shown: hand.shown,
        })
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
                r: 6.0 + 15.0 * (1.0 - (1.0 - t).powi(3)),
                color: IT,
                shown: 1.0 - t * t,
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
            if n.status.is_some() {
                let content = if !n.voice && self.source == Source::Notice {
                    let extra = if self.step.as_ref().is_some_and(|s| s.rehearsal) {
                        42.0
                    } else {
                        0.0
                    };
                    self.page.w.max(STATUS_WIDTH + extra)
                } else {
                    self.page.w
                };
                [
                    // Even a single narrow glyph must leave enough room for
                    // both controls and keep Stop away from the idle centre.
                    (content + side).max(BEAD[0]) + n.controls,
                    self.page.h.max(STOP_SIZE[1] + 8.0),
                ]
            } else {
                [self.page.w + side, self.page.h]
            }
        } else {
            [BEAD[0] + near * 6.0, BEAD[1] + near]
        };
        let d = &mut self.bead;
        // A streaming subtitle can grow between down and up. Hold the
        // dimensions of the pressed button's island until release. Dragging
        // still moves the whole island, and an approval takes precedence.
        let holding_control = self.gesture.as_ref().is_some_and(|g| {
            matches!(g.target, Some(Reply::Stop))
                || self.mic_button.is_some() && matches!(g.target, Some(Reply::Listen(_)))
        });
        if holding_control && n.status.is_some() {
            (d.vw, d.vh) = (0.0, 0.0);
        } else if calm {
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
        // Stop spring overshoot at the edge on narrow displays.
        let available = (world.size[0] - 2.0 * INSET).max(BEAD[0]);
        d.w = d.w.min(available);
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
        let seen = if self.listening || n.asking || n.status.is_some() {
            1.0
        } else {
            0.45
        };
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
        let x = self.dock.left(world.size[0], d.w, self.gesture.as_ref());
        let shown = soft(age / 0.5);
        // Anchor to the actual right edge, including during a spring or drag.
        // Wait until Stop clears the centre of the expanding microphone
        // island, allowing for pixel rounding. On tiny displays keep Stop.
        let mut min_width = STOP_SPACE + SIDE + 8.0;
        if self.has_mic {
            min_width = min_width.max((2.0 * STOP_SPACE + 2.0).min(available));
        }
        self.stop_button = n
            .status
            .filter(|_| shown >= 0.5 && d.w >= min_width && d.h >= STOP_SIZE[1] + 4.0)
            .map(|_| Rect {
                x: (x + d.w - STOP_SPACE).round(),
                y: (world.top + (d.h - STOP_SIZE[1]) / 2.0).round(),
                w: STOP_SIZE[0],
                h: STOP_SIZE[1],
            });
        self.mic_button = self
            .stop_button
            .filter(|_| self.has_mic && d.w >= STOP_SPACE + MIC_SPACE + SIDE + 8.0)
            .map(|stop| Rect {
                x: stop.x - MIC_SPACE,
                w: stop.h,
                ..stop
            });
        let isle = Isle {
            x,
            y: world.top,
            w: d.w,
            h: d.h,
            radius: ISLE_RADIUS,
            shown,
            words: d.words,
            stop: self.stop_button,
            mic: self.mic_button.map(|rect| MicButton {
                rect,
                listening: self.listening,
            }),
            caption: if open && matches!(self.source, Source::User | Source::Model) {
                self.caption_style
            } else {
                CaptionColors::default()
            },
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
mod hit_tests;

#[cfg(test)]
mod tests {
    use super::*;

    const WORLD: World = World {
        size: [1440.0, 900.0],
        top: 5.0,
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

    fn center(r: Rect) -> [f32; 2] {
        [r.x + r.w / 2.0, r.y + r.h / 2.0]
    }

    #[test]
    fn only_the_painted_pill_hits_at_each_display_scale() {
        use crate::paint::{self, Bitmap};

        let mut p = Play::new(Look::default());
        p.s.tell(Msg::Working(true));
        let i = p.run(1.0).isle;
        let b = i.stop.unwrap();
        for scale in [1.0, 1.25, 2.0] {
            // Crop tightly around the control, including the dark inset.
            let corner = [b.x, b.y].map(|v| (v * scale).floor() as i32 - 2);
            let [w, h] = STOP_SIZE.map(|v| (v * scale).ceil() as u32 + 5);
            let mut sheet = Bitmap::default();
            let empty = Bitmap::default();
            paint::isle(
                &mut sheet,
                scale,
                corner,
                [w, h],
                &i,
                (&empty, [0; 2]),
                &empty,
            );
            for y in 0..h {
                for x in 0..w {
                    let at = [0, 1].map(|a| (corner[a] as f32 + [x, y][a] as f32 + 0.5) / scale);
                    let is_stop = p.s.target(at, &p.w) == Some(Reply::Stop);
                    let red = sheet.px[((y * w + x) * 4 + 2) as usize];
                    // The dark square inside the pill is also interactive.
                    let icon =
                        (at[0] - b.x - 14.0).abs() <= 5.0 && (at[1] - b.y - 11.0).abs() <= 5.0;
                    assert_eq!(is_stop, red >= 133 || icon, "{scale}x at {at:?} red={red}");
                }
            }
        }
    }

    #[test]
    fn stop_is_a_distinct_button_even_without_a_microphone() {
        for (mic, listening) in [(false, false), (true, false), (true, true)] {
            let mut p = Play::new(Look::default());
            p.s.tell(Msg::Mic(mic));
            p.s.tell(Msg::Listening(listening));
            p.s.tell(Msg::Working(true));
            let shot = p.shot(1.0);
            assert!(shot.clickable);
            let i = shot.picture.isle;
            let b = i.stop.unwrap();
            assert_eq!(*p.s.body(), caption("执行中"));
            let mid = center(b);
            for miss in [
                [i.x + 10.0, mid[1]],
                [b.x + 1.0, b.y + 1.0],
                [b.x + b.w + 1.0, mid[1]],
            ] {
                p.s.begin(miss, &p.w);
                assert_eq!(p.s.release(miss, &p.w), None);
            }
            p.s.begin(mid, &p.w);
            assert_eq!(p.s.release(mid, &p.w), Some(Reply::Stop));
            assert_eq!(p.s.release(mid, &p.w), None);
            assert_eq!(p.s.listening(), listening);
            p.s.tell(Msg::Done { cut: true });
            assert!(p.run(0.4).isle.stop.is_none());
            assert_eq!(*p.s.body(), caption("停手了。"));
            assert_eq!(p.run(2.5).isle.w, BEAD[0]);
        }
    }

    #[test]
    fn stop_cannot_be_dragged_into_a_click_or_replace_an_approval() {
        let mut p = Play::new(Look::default());
        p.s.tell(Msg::Working(true));
        let mid = center(p.run(1.0).isle.stop.unwrap());
        p.s.begin(mid, &p.w);
        p.s.drag([mid[0] + 8.0, mid[1]]);
        assert_eq!(p.s.release(mid, &p.w), None);
        p.s.begin(mid, &p.w);
        assert_eq!(
            p.s.release([1430.0, mid[1]], &p.w),
            Some(Reply::Dock(Dock::Right))
        );
        let b = p.run(0.2).isle.stop.unwrap();
        assert_eq!(b.x + b.w, p.w.size[0] - INSET - 4.0);
        p.s.begin(center(b), &p.w);
        p.ask("pending");
        assert!(p.run(0.8).isle.stop.is_none());
        assert_eq!(p.s.release(center(b), &p.w), None);
        let yes = p.find(true);
        p.s.begin(yes, &p.w);
        assert_eq!(
            p.s.release(yes, &p.w),
            Some(Reply::Answer {
                id: "pending".into(),
                yes: true
            })
        );
        assert!(p.run(0.5).isle.stop.is_some());
        p.s.tell(Msg::BudgetPaused(true));
        assert!(p.run(0.5).isle.stop.is_none());
        assert_eq!(p.click(center(b)), None);
    }

    #[test]
    fn a_short_spoken_caption_keeps_both_controls_and_a_narrow_screen_keeps_stop() {
        let mut p = Play::new(Look {
            calm: true,
            ..Look::default()
        });
        p.w.sounding = true;
        p.s.tell(Msg::Words {
            mine: false,
            text: "i".into(),
            done: false,
        });
        let mut narrow_glyph = |b: &Body, w| Page {
            w: 29.0,
            ..lay(b, w)
        };
        let i = p.s.step(1.0, &p.w, &mut narrow_glyph).picture.isle;
        assert!(i.mic.is_some());
        assert!(i.stop.unwrap().pill_distance(center(p.s.isle(&p.w))) > 0.0);
        p.w.size[0] = 120.0;
        let shot = p.s.step(2.0, &p.w, &mut narrow_glyph);
        assert!(shot.clickable && shot.picture.isle.mic.is_none());
        assert_eq!(
            p.click(center(shot.picture.isle.stop.unwrap())),
            Some(Reply::Stop)
        );
    }

    #[test]
    fn stop_does_not_sweep_over_the_idle_microphone_during_expansion() {
        let mut p = Play::new(Look::default());
        p.run(1.0);
        let at = center(p.s.isle(&p.w));
        p.s.tell(Msg::Sent);
        for _ in 0..60 {
            let i = p.run(0.01).isle;
            assert_ne!(p.s.target(at, &p.w), Some(Reply::Stop), "width {}", i.w);
        }
        // The old idle centre now holds only the status line.
        assert_eq!(p.click(at), None);
        let mic = p.run(0.01).isle.mic.unwrap();
        assert_eq!(p.click(center(mic.rect)), Some(Reply::Listen(false)));
        assert!(p.run(0.5).isle.stop.is_some());
        assert_eq!(*p.s.body(), caption("思考中"));
    }

    #[test]
    fn a_microphone_press_cannot_become_a_stop_when_the_island_moves() {
        let mut p = Play::new(Look::default());
        let say = |n| Msg::Words {
            mine: false,
            text: "字".repeat(n),
            done: false,
        };
        p.s.tell(say(10));
        let i = p.run(1.0).isle;
        let mic = i.mic.unwrap().rect;
        let at = center(mic);
        let gap = [mic.x + mic.w + 3.0, at[1]];
        assert_eq!(p.click(gap), None);
        p.s.begin(at, &p.w);
        p.s.tell(say(20));
        assert_eq!(p.run(0.3).isle.mic.unwrap().rect, mic);
        assert_eq!(p.s.release(at, &p.w), Some(Reply::Listen(false)));

        // Lose the device and shorten the caption while the button is held.
        // The stop pill is now under the pointer, but the press was for mic.
        p.s.begin(at, &p.w);
        p.s.tell(Msg::Mic(false));
        p.s.tell(say(4));
        let i = p.run(1.0).isle;
        assert!(i.mic.is_none());
        assert!(i.stop.unwrap().pill_distance(at) < 0.0);
        assert_eq!(p.s.release(at, &p.w), None);
        assert_eq!(p.click(at), Some(Reply::Stop));
    }

    #[test]
    fn microphone_paint_and_hit_target_agree_at_each_display_scale() {
        use crate::paint::{self, Bitmap};

        let mut p = Play::new(Look::default());
        p.s.tell(Msg::Working(true));
        for listening in [true, false] {
            p.s.tell(Msg::Listening(listening));
            let i = p.run(1.0).isle;
            let b = i.mic.unwrap().rect;
            for scale in [1.0, 1.25, 2.0] {
                let corner = [b.x, b.y].map(|v| (v * scale).floor() as i32 - 1);
                let size = (b.w * scale).ceil() as u32 + 3;
                let empty = Bitmap::default();
                let mut sheet = Bitmap::default();
                paint::isle(
                    &mut sheet,
                    scale,
                    corner,
                    [size; 2],
                    &i,
                    (&empty, [0; 2]),
                    &empty,
                );
                for y in 0..size {
                    for x in 0..size {
                        let at =
                            [0, 1].map(|a| (corner[a] as f32 + [x, y][a] as f32 + 0.5) / scale);
                        let d = b.pill_distance(at);
                        let target = p.s.target(at, &p.w);
                        assert_eq!(target, (d <= 0.0).then_some(Reply::Listen(!listening)));
                        // Sample the solid part of the disc, outside the icon.
                        let blue = sheet.px[((y * size + x) * 4) as usize];
                        if (-2.0..-0.6).contains(&d) {
                            assert_eq!(blue, if listening { YOU[2] } else { 90 });
                        } else if d > 0.6 {
                            assert_eq!(blue, paint::INK[2]);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn a_growing_subtitle_does_not_move_a_pressed_stop_button() {
        let mut p = Play::new(Look::default());
        p.s.tell(Msg::Sent);
        let b = p.run(1.0).isle.stop.unwrap();
        p.s.begin(center(b), &p.w);
        p.s.tell(Msg::Words {
            mine: false,
            text: "正在核对这份很长的报销单据".repeat(3),
            done: false,
        });
        assert_eq!(p.run(0.15).isle.stop, Some(b));
        assert_eq!(p.s.release(center(b), &p.w), Some(Reply::Stop));
        assert!(p.run(1.0).isle.stop.is_none());
    }

    #[test]
    fn a_held_stop_does_not_follow_a_new_turn() {
        let mut p = Play::new(Look::default());
        p.s.tell(Msg::Working(true));
        let mid = center(p.run(1.0).isle.stop.unwrap());
        p.s.begin(mid, &p.w);
        p.s.tell(Msg::Done { cut: false });
        p.s.tell(Msg::Working(true));
        assert_eq!(center(p.run(0.1).isle.stop.unwrap()), mid);
        assert_eq!(p.s.release(mid, &p.w), None);
        assert_eq!(p.click(mid), Some(Reply::Stop));
    }

    #[test]
    fn cancelled_captions_vanish_without_discarding_a_new_transcript() {
        let mut p = Play::new(Look::default());
        for text in ["旧".repeat(120), "下一句".into()] {
            p.s.tell(Msg::Words {
                mine: false,
                text,
                done: true,
            });
        }
        assert_eq!(p.run(1.0).isle.words, 1.0);
        p.s.tell(Msg::Done { cut: true });
        assert_eq!(p.run(0.01).isle.words, 0.0);
        assert_eq!(p.s.body(), &Body::Empty);
        assert_eq!(p.run(9.0).isle.words, 0.0);
        p.s.tell(Msg::Words {
            mine: false,
            text: "还没说完".into(),
            done: false,
        });
        assert!(p.run(1.0).isle.stop.is_some());
        p.s.tell(Msg::Hearing(true));
        p.s.tell(Msg::Words {
            mine: true,
            text: "先等等".into(),
            done: false,
        });
        p.s.tell(Msg::Done { cut: true });
        assert!(p.run(0.5).isle.stop.is_none());
        assert_eq!(*p.s.body(), caption("先等等"));
    }

    #[test]
    fn draining_a_stopped_worker_cannot_revive_work_or_pointer() {
        for end in [
            Msg::Taken,
            Msg::Done { cut: true },
            Msg::Done { cut: false },
        ] {
            let mut p = Play::new(Look::default());
            p.s.tell(Msg::Working(true));
            p.s.tell(Msg::At([501.0, 420.0]));
            assert!(p.run(STAYS + 0.1).tip.is_some());
            p.s.tell(end);
            assert!(p.run(1.2).tip.is_none());
            p.s.tell(Msg::Working(false));
            let pic = p.run(0.6);
            assert!(pic.tip.is_none() && pic.isle.stop.is_none());
            assert_eq!(pic.isle.orb.kind, Kind::Listening);
            p.s.tell(Msg::Sent);
            p.s.tell(Msg::Working(false));
            assert_eq!(p.run(1.0).isle.orb.kind, Kind::Solving);
            p.s.tell(Msg::Working(true));
            p.s.tell(Msg::Working(false));
            assert!(p.run(0.6).isle.stop.is_some(), "keep real action gaps");
            assert!(p.run(BETWEEN).isle.stop.is_none());
        }
    }

    #[test]
    fn a_lagging_playback_meter_cannot_undo_stop() {
        let mut p = Play::new(Look::default());
        p.w.sounding = true;
        p.w.voice = 0.6;
        let b = p.run(1.0).isle.stop.unwrap();
        assert_eq!(p.click(center(b)), Some(Reply::Stop));
        let i = p.run(1.5).isle;
        assert!(i.stop.is_none());
        assert_eq!(i.glow, 0.0);
        p.w = WORLD;
        p.run(0.05);
        p.w.sounding = true;
        assert!(p.run(1.0).isle.stop.is_some());
    }

    #[test]
    fn drag_tracks_the_grip_and_docks_without_switching_the_microphone() {
        let mut p = Play::new(Look::default());
        p.run(1.0);
        for (to, dock) in [
            (-200.0, Dock::Left),
            (2000.0, Dock::Right),
            (730.0, Dock::Center),
        ] {
            let i = p.s.isle(&p.w);
            p.s.begin([i.x + i.w * 0.25, i.y + 10.0], &p.w);
            p.s.drag([420.0, 100.0]);
            let moved = p.run(0.1).isle;
            assert!((moved.x + moved.w * 0.25 - 420.0).abs() < 0.01);
            assert_eq!(moved.y, p.w.top);
            p.s.drag([to, 100.0]);
            let i = p.run(0.1).isle;
            assert!(i.x >= INSET && i.x + i.w <= p.w.size[0] - INSET + 0.01);
            assert_eq!(p.s.release([to, 100.0], &p.w), Some(Reply::Dock(dock)));
            let drawn = p.run(0.2).isle;
            assert_eq!(drawn.x, p.s.isle(&p.w).x);
            assert_eq!(drawn.x, dock.left(p.w.size[0], drawn.w, None));
            assert!(p.s.listening());
        }
        // A round trip is still a drag. A tiny jitter is a click.
        let mid = [720.0, 16.0];
        p.s.begin(mid, &p.w);
        p.s.drag([716.0, 20.0]);
        assert_eq!(p.s.release(mid, &p.w), None);
        assert!(p.s.listening());
        p.s.begin(mid, &p.w);
        assert_eq!(p.s.release([722.0, 15.0], &p.w), Some(Reply::Listen(false)));
    }

    #[test]
    fn island_clear_disarms_a_held_approval_without_answering_it() {
        use kotodama_proto::{AnnotationKind, Point};

        let mut p = Play::new(Look::default());
        p.s.tell(Msg::Annotation(Annotation {
            kind: AnnotationKind::Point,
            points: vec![Point::new(400, 100)],
            ..Default::default()
        }));
        p.ask("review");
        p.run(1.0);
        let yes = p.find(true);
        p.s.begin(yes, &p.w);
        p.s.dismiss_annotations();
        assert!(p.s.annotations.is_empty());
        assert_eq!(p.s.release(yes, &p.w), None);
        assert_eq!(p.s.questions.front().unwrap().id, "review");
        assert!(p.s.listening());
    }

    #[test]
    fn only_a_fresh_click_on_the_same_settled_button_can_approve() {
        let mut p = Play::new(Look::default());
        p.ask("a");
        p.run(0.3);
        p.s.begin(p.find(true), &p.w);
        p.run(0.7);
        assert_eq!(p.s.release(p.find(true), &p.w), None);
        let yes = p.find(true);
        p.s.begin(yes, &p.w);
        assert_eq!(p.s.end_drag(yes, &p.w), None);
        assert_eq!(p.s.questions.front().unwrap().id, "a");
        p.s.begin(yes, &p.w);
        p.s.drag([12.0, 20.0]);
        assert_eq!(p.s.release(yes, &p.w), None);
        p.s.begin(yes, &p.w);
        p.s.tell(Msg::Settled("a".into()));
        p.ask("b");
        p.run(1.0);
        assert_eq!(p.s.release(yes, &p.w), None);
        p.s.begin(yes, &p.w);
        p.s.cancel_gesture();
        assert_eq!(p.s.release(yes, &p.w), None);
        // Even a release without intermediate motion events can be a drag.
        p.s.begin(yes, &p.w);
        assert_eq!(
            p.s.release([1430.0, 18.0], &p.w),
            Some(Reply::Dock(Dock::Right))
        );
        let i = p.run(0.2).isle;
        assert_eq!(i.x + i.w, p.w.size[0] - INSET);
        let no = p.find(false);
        p.s.begin(no, &p.w);
        assert_eq!(
            p.s.release(no, &p.w),
            Some(Reply::Answer {
                id: "b".into(),
                yes: false
            })
        );
        assert!(p.s.listening());
    }

    #[test]
    fn losing_the_native_release_only_finishes_a_drag() {
        let mut p = Play::new(Look::default());
        let mid = [720.0, 16.0];
        p.s.begin(mid, &p.w);
        assert_eq!(p.s.end_drag(mid, &p.w), None);
        p.s.begin(mid, &p.w);
        p.s.drag([1400.0, 50.0]);
        assert_eq!(
            p.s.end_drag([1440.0, 80.0], &p.w),
            Some(Reply::Dock(Dock::Right))
        );
        assert!(p.s.listening());
    }

    #[test]
    fn subtitle_contrast_is_checked_after_component_resets() {
        let default = CaptionColors::default();
        let white = Some([255; 3]);
        let navy = Some([20, 43, 72]);
        let gold = Some([255, 221, 153]);
        // These two grey-on-white pairs straddle 4.5. Don't round up.
        assert_ne!(CaptionColors::checked(Some([118; 3]), white), default);
        assert_eq!(CaptionColors::checked(Some([119; 3]), white), default);
        assert_eq!(CaptionColors::checked(None, white), default);
        assert_eq!(CaptionColors::checked(Some([0; 3]), None), default);
        let mut p = Play::new(Look::default());
        p.s.tell(Msg::Words {
            mine: false,
            text: "字幕".into(),
            done: false,
        });
        let original = p.run(1.0).isle;
        for (text_color, background) in [(gold, navy), (None, navy), (gold, None), (None, None)] {
            p.s.tell(Msg::CaptionStyle {
                text_color,
                background,
            });
            let next = p.run(0.05).isle;
            assert_eq!(
                next.caption,
                CaptionColors {
                    text_color,
                    background
                }
            );
            assert_eq!(
                Isle {
                    caption: default,
                    ..next
                },
                original
            );
        }
        p.s.tell(Msg::CaptionStyle {
            text_color: gold,
            background: navy,
        });
        p.s.tell(Msg::CaptionStyle {
            text_color: white,
            background: white,
        });
        assert_eq!(p.run(0.05).isle.caption, default);
    }

    #[test]
    fn styles_follow_the_speaker_and_never_apply_to_system_messages() {
        let mut p = Play::new(Look::default());
        let default = CaptionColors::default();
        let style = Msg::CaptionStyle {
            text_color: Some([15, 28, 42]),
            background: Some([244, 246, 255]),
        };
        p.s.tell(style.clone());
        assert_eq!(p.run(1.0).isle.caption, default, "idle bead");
        p.s.tell(Msg::Hearing(true));
        p.s.tell(Msg::Words {
            mine: true,
            text: "你好".into(),
            done: false,
        });
        assert_ne!(p.run(0.5).isle.caption, default);
        p.s.tell(Msg::Hearing(false));
        p.s.tell(Msg::Words {
            mine: false,
            text: "停手了。".into(),
            done: false,
        });
        assert_ne!(p.run(1.0).isle.caption, default);
        assert_eq!(*p.s.body(), caption("停手了。"));
        // Same glyphs, different source. No frame may retain the custom colours.
        p.s.tell(Msg::Taken);
        assert_eq!(p.run(0.01).isle.caption, default);
        assert_eq!(*p.s.body(), caption("停手了。"));
        p.s.tell(Msg::Note("再按一次 Esc，它就停手。".into()));
        assert_eq!(p.run(0.1).isle.caption, default);
        p.ask("a");
        p.s.tell(style);
        assert_eq!(p.run(0.8).isle.caption, default);
        assert_eq!(p.s.button(p.find(true), &p.w), Some(true));
        p.s.tell(Msg::BudgetPaused(true));
        assert_eq!(p.run(0.01).isle.caption, default);
        p.s.tell(Msg::BudgetPaused(false));
        p.s.tell(Msg::Words {
            mine: false,
            text: "继续".into(),
            done: true,
        });
        assert_ne!(p.run(0.2).isle.caption, default);
        let mut other = Play::new(Look::default());
        other.s.tell(Msg::Words {
            mine: false,
            text: "继续".into(),
            done: true,
        });
        assert_eq!(other.run(0.2).isle.caption, default);
    }

    #[test]
    fn budget_notices_wait_for_idle_and_yield_to_words_and_approvals() {
        let mut p = Play::new(Look::default());
        p.s.tell(Msg::CaptionStyle {
            text_color: Some([255; 3]),
            background: None,
        });
        p.s.tell(Msg::Working(true));
        p.s.tell(Msg::BudgetNotice {
            tokens: false,
            percent: 20,
        });
        assert!(p.run(0.5).isle.stop.is_some());
        assert_eq!(*p.s.body(), caption("执行中"));
        p.s.tell(Msg::Done { cut: false });
        p.w.sounding = true;
        assert!(p.run(0.5).isle.stop.is_some());
        assert_eq!(*p.s.body(), caption("回复中"));
        p.w.sounding = false;
        assert_eq!(p.run(0.5).isle.caption, CaptionColors::default());
        assert_eq!(*p.s.body(), caption("时长预算已用 20%"));
        p.s.tell(Msg::Words {
            mine: false,
            text: "这句话还没说完".into(),
            done: false,
        });
        p.s.tell(Msg::BudgetNotice {
            tokens: true,
            percent: 40,
        });
        assert_ne!(p.run(0.1).isle.caption, CaptionColors::default());
        assert_eq!(*p.s.body(), caption("这句话还没说完"));
        p.s.tell(Msg::Note("重要提示".into()));
        p.run(0.1);
        assert_eq!(*p.s.body(), caption("重要提示"));
        p.ask("pending");
        p.s.tell(Msg::BudgetNotice {
            tokens: false,
            percent: 30,
        });
        p.run(1.0);
        assert!(matches!(p.s.body(), Body::Question { .. }));
        p.s.tell(Msg::Settled("pending".into()));
        assert_eq!(p.run(1.0).isle.caption, CaptionColors::default());
        assert_eq!(
            *p.s.body(),
            caption("时长预算已用 30% · Token 预算已用 40%")
        );
        p.s.tell(Msg::BudgetPaused(true));
        p.s.tell(Msg::BudgetNotice {
            tokens: false,
            percent: 50,
        });
        p.run(0.1);
        assert_eq!(*p.s.body(), caption("会话已暂停，请确认用量"));
        p.s.tell(Msg::BudgetPaused(false));
        assert_eq!(p.run(1.0).isle.w, BEAD[0]);
    }

    #[test]
    fn budget_pause_is_persistent_and_never_resumes_by_click() {
        let mut p = Play::new(Look::default());
        p.ask("pending");
        p.run(0.7);
        let yes = p.find(true);
        p.s.begin(yes, &p.w);
        p.s.tell(Msg::BudgetPaused(true));
        assert_eq!(p.s.release(yes, &p.w), None);
        p.run(10.0);
        assert_eq!(*p.s.body(), caption("会话已暂停，请确认用量"));
        let mid = [720.0, 16.0];
        p.s.begin(mid, &p.w);
        assert_eq!(p.s.release(mid, &p.w), None);
        assert!(!p.s.listening());
        p.s.tell(Msg::BudgetPaused(false));
        assert_eq!(p.run(1.0).isle.w, BEAD[0]);
        assert!(!p.s.listening());
        assert_eq!(p.click(mid), Some(Reply::Listen(true)));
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
        assert_eq!(
            [i.w, i.orb.at[0], i.orb.at[1]],
            [129.0 + STOP_SPACE + MIC_SPACE, 19.0, 15.0]
        );
        assert_eq!((i.orb.kind, i.words), (Kind::Solving, 1.0));
        assert_eq!(
            p.s.page_at(&p.w),
            [678.5 - (STOP_SPACE + MIC_SPACE) / 2.0, 7.0]
        );
        assert!(p.run(2.5).isle.stop.is_some());
        assert_eq!(*p.s.body(), caption("等待模型 3 秒"));
        p.s.tell(Msg::Done { cut: false });
        let i = p.run(1.0).isle;
        assert!(i.stop.is_none());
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
        p.s.tell(Msg::At([700.0, 500.0]));
        p.run(1.0);
        p.s.tell(Msg::Done { cut: false });
        p.run(STAYS);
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
    fn approval_gaps_corners_and_incomplete_clicks_never_answer() {
        for dock in [Dock::Left, Dock::Center, Dock::Right] {
            let mut p = Play::new(Look::default());
            p.s.dock = dock;
            p.ask("check");
            p.run(1.0);
            let [x, y] = p.s.page_at(&p.w);
            let page = p.s.page;
            let mid = p.find(true)[1];
            let gap = [x + (page.no.x + page.no.w + page.yes.x) / 2., mid];
            let mut misses = vec![gap];
            for r in [page.no, page.yes] {
                for u in [1., r.w - 1.] {
                    for v in [1., r.h - 1.] {
                        misses.push([x + r.x + u, y + r.y + v]);
                    }
                }
                misses.push([x + r.x + r.w / 2., y + r.y - 1.]);
            }
            for miss in misses {
                assert_eq!(p.s.button(miss, &p.w), None, "{dock:?} at {miss:?}");
                p.s.begin(miss, &p.w);
                assert_eq!(p.s.release(miss, &p.w), None);
            }
            let inside = [x + page.yes.x + 1., mid];
            for (down, up) in [(gap, inside), (inside, gap)] {
                p.s.begin(down, &p.w);
                assert_eq!(p.s.release(up, &p.w), None);
            }
            assert_eq!(p.s.questions.front().unwrap().id, "check");
            assert!(p.s.listening());
        }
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
    fn the_old_stop_location_cannot_open_the_mic_over_a_final_caption() {
        for calm in [false, true] {
            let mut p = Play::new(Look {
                calm,
                ..Look::default()
            });
            p.s.dock = Dock::Right;
            p.s.tell(Msg::Listening(false));
            let say = |done| Msg::Words {
                mine: false,
                text: "正在演示怎么创建一份新的文档".into(),
                done,
            };
            p.s.tell(say(false));
            let stop = center(p.run(0.8).isle.stop.unwrap());
            p.s.tell(say(true));
            p.s.tell(Msg::Done { cut: false });
            for _ in 0..60 {
                let i = p.run(0.01).isle;
                assert!(i.stop.is_none() && i.words > 0.);
                assert!(p.s.isle(&p.w).near(stop, [0.; 2]));
                p.s.begin(stop, &p.w);
                assert_eq!(p.s.release(stop, &p.w), None);
                assert!(!p.s.listening());
            }
            // No residual text or spring motion can turn a miss into a click.
            for _ in 0..180 {
                if p.run(0.01).isle.words == 0. {
                    break;
                }
                assert_eq!(p.s.target(stop, &p.w), None);
            }
            p.run(1.);
            assert_eq!(p.click(center(p.s.isle(&p.w))), Some(Reply::Listen(true)));
        }
    }

    #[test]
    fn a_cancelled_caption_cannot_leave_a_wide_unmute_target() {
        let mut p = Play::new(Look::default());
        p.s.dock = Dock::Right;
        p.s.tell(Msg::Listening(false));
        p.s.tell(Msg::Words {
            mine: false,
            text: "这里是一条会被中途取消的字幕".into(),
            done: false,
        });
        let stop = center(p.run(1.).isle.stop.unwrap());
        p.s.tell(Msg::Done { cut: true });
        let closing = p.run(0.02).isle;
        assert!(closing.words == 0. && closing.w > BEAD[0]);
        assert!(p.s.isle(&p.w).near(stop, [0.; 2]));
        p.s.begin(stop, &p.w);
        p.run(1.);
        assert_eq!(p.s.release(stop, &p.w), None);
        assert!(!p.s.listening());
        assert_eq!(p.click(stop), Some(Reply::Listen(true)));
    }

    #[test]
    fn passive_captions_can_be_dragged_without_changing_capture() {
        for listening in [false, true] {
            let mut p = Play::new(Look::default());
            p.s.tell(Msg::Listening(listening));
            p.s.tell(Msg::Words {
                mine: false,
                text: "这是演示字幕".into(),
                done: true,
            });
            p.run(0.8);
            let mid = center(p.s.isle(&p.w));
            assert_eq!(p.click(mid), None);
            p.s.begin(mid, &p.w);
            assert_eq!(
                p.s.release([35., mid[1]], &p.w),
                Some(Reply::Dock(Dock::Left))
            );
            assert_eq!(p.s.listening(), listening);
        }
    }

    #[test]
    fn only_the_local_resume_prompt_can_offer_to_unmute() {
        for msg in [
            Msg::Words {
                mine: false,
                text: "没在听，点一下继续".into(),
                done: true,
            },
            Msg::Note("没在听，点一下继续".into()),
            Msg::BudgetNotice {
                tokens: true,
                percent: 40,
            },
            Msg::Taken,
        ] {
            let mut p = Play::new(Look::default());
            p.run(1.);
            let mid = center(p.s.isle(&p.w));
            assert_eq!(p.click(mid), Some(Reply::Listen(false)));
            p.run(0.4);
            assert_eq!(p.s.target(mid, &p.w), Some(Reply::Listen(true)));
            p.s.tell(msg);
            assert!(p.run(0.4).isle.words > 0.);
            assert_eq!(p.click(mid), None, "{:?}", p.s.body());
            assert!(!p.s.listening());
        }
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
    fn muting_removes_dictation_and_ignores_late_recognition() {
        for msg in [Some(Msg::Listening(false)), Some(Msg::Mic(false)), None] {
            let mut p = Play::new(Look::default());
            p.w.mic = 0.8;
            p.s.tell(Msg::Hearing(true));
            let partial = Msg::Words {
                mine: true,
                text: "还在听写".into(),
                done: false,
            };
            p.s.tell(partial.clone());
            assert_eq!(p.run(1.0).isle.words, 1.0);
            assert_eq!(*p.s.body(), caption("还在听写"));
            if let Some(m) = msg {
                p.s.tell(m);
            } else {
                assert_eq!(p.click([720.0, 16.0]), Some(Reply::Listen(false)));
            }
            assert_eq!(*p.s.body(), Body::Empty);
            p.s.tell(Msg::Hearing(true));
            p.s.tell(partial);
            p.s.tell(Msg::Hearing(false));
            let i = p.run(1.5).isle;
            assert_eq!(i.glow, 0.0);
            assert!(i.stop.is_none(), "discarded speech is not a request");
            assert_ne!(*p.s.body(), caption("还在听写"));
            // A typed request still needs an answer, even if the capture
            // route sends another idle notification.
            p.s.tell(Msg::Sent);
            p.s.tell(Msg::Hearing(false));
            assert!(p.run(0.8).isle.stop.is_some());
            assert_eq!(*p.s.body(), caption("思考中"));
        }
    }

    #[test]
    fn muted_work_keeps_its_pointer_guidance_and_approval_until_stopped() {
        use kotodama_proto::{AnnotationKind, Point};

        let mut p = Play::new(Look::default());
        p.s.tell(Msg::Working(true));
        p.s.tell(Msg::At([400.0, 100.0]));
        p.s.tell(Msg::Annotation(Annotation {
            kind: AnnotationKind::Point,
            points: vec![Point::new(400, 100)],
            ..Default::default()
        }));
        let i = p.run(1.0).isle;
        let mic = center(i.mic.unwrap().rect);
        p.s.begin(mic, &p.w);
        assert_eq!(p.s.release(mic, &p.w), Some(Reply::Listen(false)));
        p.s.tell(Msg::Listening(false));
        let pic = p.run(STAYS + 0.5);
        assert_eq!(tip(&pic).at, [400.0, 100.0]);
        assert_eq!(*p.s.body(), caption("执行中"));
        assert_eq!(pic.isle.orb.shown, 1.0);
        assert!(!pic.isle.mic.unwrap().listening);
        assert_eq!(pic.isle.stop, i.stop);
        assert!(!p.s.annotations.is_empty());

        p.ask("confirm");
        p.s.tell(Msg::Listening(true));
        p.s.tell(Msg::Listening(false));
        let q = p.run(1.0);
        assert!(q.mark.is_some() && q.isle.mic.is_none() && q.isle.stop.is_none());
        let yes = p.find(true);
        p.s.begin(yes, &p.w);
        assert_eq!(
            p.s.release(yes, &p.w),
            Some(Reply::Answer {
                id: "confirm".into(),
                yes: true,
            })
        );
        let stop = center(p.run(1.0).isle.stop.unwrap());
        assert!(!p.s.annotations.is_empty());
        p.s.begin(stop, &p.w);
        assert_eq!(p.s.release(stop, &p.w), Some(Reply::Stop));
        assert!(!p.s.listening());
        assert!(p.s.annotations.is_empty());
        assert!(p.run(1.2).tip.is_none());
    }

    #[test]
    fn local_mute_reveals_a_queued_answer_and_unmute_preserves_notices() {
        let mut p = Play::new(Look::default());
        p.s.tell(Msg::Hearing(true));
        p.s.tell(Msg::Words {
            mine: true,
            text: "听写中".into(),
            done: false,
        });
        p.run(0.5);
        p.s.tell(Msg::Words {
            mine: false,
            text: "好的".into(),
            done: true,
        });
        let mid = [720.0, 16.0];
        assert_eq!(p.click(mid), Some(Reply::Listen(false)));
        p.s.tell(Msg::Listening(false));
        p.s.tell(Msg::Mic(true));
        assert!(!p.s.listening(), "device presence is not an unmute");
        p.run(0.1);
        assert_eq!(*p.s.body(), caption("好的"));
        p.s.tell(Msg::Note("提示".into()));
        assert_eq!(p.click(mid), None, "the answer has replaced the mute hint");
        assert!(!p.s.listening());
        p.s.tell(Msg::Listening(true));
        p.run(0.1);
        assert!(p.s.listening());
        assert_eq!(*p.s.body(), caption("提示"));
    }

    #[test]
    fn microphone_changes_keep_playback_and_caption_timing() {
        let mut p = Play::new(Look::default());
        p.w.sounding = true;
        p.w.voice = 0.7;
        for (text, done) in [("第一句", true), ("第二句", false)] {
            p.s.tell(Msg::Words {
                mine: false,
                text: text.into(),
                done,
            });
        }
        let i = p.run(1.0).isle;
        assert_eq!(*p.s.body(), caption("第一句"));
        let mic = center(i.mic.unwrap().rect);
        assert_eq!(p.click(mic), Some(Reply::Listen(false)));
        p.s.tell(Msg::Hearing(true));
        p.s.tell(Msg::Words {
            mine: true,
            text: "迟到的识别".into(),
            done: true,
        });
        assert_eq!(p.run(0.3).isle.glow, 1.0);
        assert_eq!(*p.s.body(), caption("第一句"));
        assert_eq!(p.click(mic), Some(Reply::Listen(true)));
        assert_eq!(p.run(0.5).isle.stop, i.stop);
        assert_eq!(*p.s.body(), caption("第二句"));
        p.s.tell(Msg::Listening(false));
        p.w = WORLD;
        assert!(p.run(3.0).isle.stop.is_some());
        assert_eq!(*p.s.body(), caption("第二句"));
        // An explicit cancellation from a legacy peer still takes effect.
        p.s.tell(Msg::Done { cut: true });
        assert!(p.run(0.1).isle.stop.is_none());
        assert_eq!(*p.s.body(), Body::Empty);
    }

    #[test]
    fn the_next_click_uses_the_setting_from_the_app() {
        let mut p = Play::new(Look::default());
        p.s.tell(Msg::Listening(false));
        assert_eq!(p.click([720.0, 16.0]), Some(Reply::Listen(true)));
        p.s.tell(Msg::Mic(false));
        p.s.tell(Msg::Listening(true));
        assert!(!p.s.listening());
        assert_eq!(p.click([720.0, 16.0]), None);
    }

    #[test]
    fn submitted_turn_stays_stoppable_and_rehearsals_are_explicit() {
        let mut p = Play::new(Look::default());
        p.s.tell(Msg::Sent);
        assert!(p.run(PATIENCE + 1.0).isle.stop.is_some());
        p.s.tell(Msg::Working(true));
        p.s.tell(Msg::Step {
            id: "one".into(),
            label: "双击",
            rehearsal: true,
        });
        p.run(0.5);
        assert_eq!(*p.s.body(), caption("演练 · 第 1 步 · 双击"));
        p.s.tell(Msg::Done { cut: false });
        assert!(p.run(0.5).isle.stop.is_none());
        assert!(p.s.step.is_none());
    }

    #[test]
    fn silent_steps_keep_their_pointer_and_stop_between_slow_replies() {
        let mut p = Play::new(Look::default());
        p.s.tell(Msg::Mic(false));
        p.s.tell(Msg::Sent);
        p.run(4.1);
        assert_eq!(*p.s.body(), caption("等待模型 4 秒"));
        p.s.tell(Msg::Working(true));
        p.s.tell(Msg::Step {
            id: "one".into(),
            label: "点击",
            rehearsal: false,
        });
        p.s.tell(Msg::At([744.0, 550.0]));
        p.s.tell(Msg::Press([744.0, 550.0]));
        assert!(p.run(0.5).mark.is_some());
        assert_eq!(*p.s.body(), caption("第 1 步 · 点击"));
        p.s.tell(Msg::StepResult {
            id: "one".into(),
            status: ActionStatus::Done,
        });
        p.s.tell(Msg::Working(false));
        let pic = p.run(8.1);
        assert_eq!(tip(&pic).at, [744.0, 550.0]);
        assert!(pic.isle.stop.is_some());
        assert_eq!(*p.s.body(), caption("第 1 步 · 点击 · 等待模型 8 秒"));
        p.s.tell(Msg::Working(true));
        p.s.tell(Msg::Step {
            id: "two".into(),
            label: "⌘ 空格",
            rehearsal: false,
        });
        p.s.tell(Msg::StepResult {
            id: "one".into(),
            status: ActionStatus::Failed,
        });
        p.run(0.5);
        assert_eq!(*p.s.body(), caption("第 2 步 · ⌘ 空格"));
        p.s.tell(Msg::StepResult {
            id: "two".into(),
            status: ActionStatus::Stale,
        });
        p.s.tell(Msg::Working(false));
        let stop = p.run(5.1).isle.stop.unwrap();
        assert_eq!(*p.s.body(), caption("第 2 步 · ⌘ 空格 · 画面已变，跳过"));
        assert_eq!(p.click(center(stop)), Some(Reply::Stop));
        p.s.tell(Msg::StepResult {
            id: "two".into(),
            status: ActionStatus::Done,
        });
        let pic = p.run(1.5);
        assert!(pic.isle.stop.is_none() && pic.tip.is_none());
        assert!(p.s.step.is_none());
    }

    #[test]
    fn the_models_pointer_comes_and_goes_with_its_work() {
        let mut p = Play::new(Look::default());
        p.s.tell(Msg::Working(true));
        assert_eq!(p.run(0.5).tip, None, "it has not been anywhere yet");
        p.s.tell(Msg::At([720.0, 40.0]));
        p.run(0.3);
        p.s.tell(Msg::At([1048.0, 500.0]));
        let q = p.run(0.5);
        assert_eq!((tip(&q).at, tip(&q).shown), ([1048.0, 500.0], 1.0));
        // Between two actions it waits, and some time after the turn it goes.
        p.s.tell(Msg::Working(false));
        assert_eq!(tip(&p.run(1.5)).shown, 1.0);
        p.s.tell(Msg::Done { cut: false });
        assert_eq!(tip(&p.run(1.0)).shown, 1.0);
        assert_eq!(p.run(2.5).tip, None);
        // It comes back where it was.
        p.s.tell(Msg::Working(true));
        assert_eq!(tip(&p.run(0.1)).at, [1048.0, 500.0]);
    }

    #[test]
    fn a_press_makes_a_ripple() {
        let mut p = Play::new(Look::default());
        p.run(1.0);
        p.s.tell(Msg::Working(true));
        p.s.tell(Msg::At([700.0, 500.0]));
        p.run(0.5);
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
        assert_eq!(q.tip, None);
        assert_eq!(*p.s.body(), caption("停手了。"));
        assert_eq!(p.run(3.0).isle.w, BEAD[0]);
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
