//! Local kill switch: Esc stops the model at once, without a network round
//! trip. So does grabbing the mouse, if the model uses the same one.
//!
//! A poller samples the physical cursor and the keyboard every few
//! milliseconds. On a trip the executor's queue is cancelled locally on the
//! spot, new actions are refused for a hold period, and the gateway is told
//! afterwards (`stop` with reason `physical_takeover`) so it can interrupt the
//! model. Esc trips only if there is something to stop; else it is just a key.
//!
//! With separate pointers, sharing a window can invalidate an action without
//! tripping the kill switch. If the two share one, the poller tells
//! the user's hand from the model's: while the executor injects input (plus a
//! short grace period for the events to settle) the cursor belongs where it was
//! put, and if it leaves that path again and again, the user is pulling. At any
//! other time all movement is the user's. It counts only while the model uses
//! the desktop. If it does nothing at the moment, its next action merely waits
//! until the hand rests, and while the user is asked something they may need
//! the mouse to answer.
//!
//! Either way an action waits for a pause while the user types, and whoever
//! drives the mouse is told whether the user goes on with something of their
//! own ([`User`]).
//!
//! Polling instead of OS hooks keeps this portable (X11, macOS, Windows via
//! `device_query`), at the cost of up to one poll interval of latency. It can
//! not see input on Wayland.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kotodama_media::SessionClock;
use tokio::sync::mpsc;
use tracing::info;

use crate::executor::Executor;
use crate::input::User;

pub(crate) const PHYSICAL_TAKEOVER: &str = "physical_takeover";

/// Local refusal, distinct from a Stop. The gateway asks for a new decision
/// on the first frame captured after the user has paused.
pub(crate) use kotodama_proto::{
    ACTION_PARTIAL_TAKEOVER as PARTIAL_INPUT, ACTION_TARGET_BUSY as USER_INPUT,
};

/// A hand that has not moved for this long rests.
const REST_US: u64 = 250_000;
/// Somebody who has not touched a key for this long pauses.
const PAUSE_US: u64 = 500_000;
/// After a letter it takes longer: they may be looking for the next one, or
/// for a character that their input method offers.
const WORD_US: u64 = 1_200_000;
/// Some never pause. If the model has a pointer of its own, nothing that they
/// type gets lost. So once it has waited for the first of these times, a
/// shorter pause will do, and after the second one it takes none.
const YIELD_US: u64 = 1_000_000;
const EAGER_US: u64 = 5_000_000;
/// Then it has the next turn soon, if they still go on.
const NEXT_US: u64 = 1_000_000;
/// So long after a key of ours another one is not ours any more,
const ECHO_US: u64 = 40_000;
/// and somebody who types has pressed one. Only for systems that do not tell
/// the two apart.
const LISTEN_US: u64 = 250_000;
/// Somebody who types may need Esc for that, and somebody who has opened a menu
/// to close it. Within this time after a key or a click it does not stop the
/// model yet, nor while the model waits for them to be done;
const OWN_US: u64 = 2_000_000;
/// but it does if they press it once more.
const INSIST_US: u64 = 1_500_000;
/// They are told so, but not every time: some press it all the time.
const REMIND_US: u64 = 60_000_000;
/// Whether the model waits for them they cannot know any sooner. It may do so only for the key that
/// they are pressing.
const AWARE_US: u64 = 200_000;
/// The hand and the probe may both hear of an Esc. Within this time it is the same one.
const SAME_US: u64 = 300_000;
/// Somebody who has not touched anything for this long is not at it any more,
const BUSY_US: u64 = 60_000_000;
/// and does not choose any more from what a menu or an input method offers.
const CHOOSE_US: u64 = 6_000_000;
/// Hardly anybody holds a key for so long. It is stuck.
const STUCK_US: u64 = 5_000_000;
/// A window that comes to the front so soon after a click is what was clicked.
const SWITCH_US: u64 = 600_000;
/// An action waits this long for the hand to rest. Then the user has the mouse.
const PATIENCE_US: u64 = 2_000_000;
/// Between two actions the model still has the mouse, up to this pause.
const BETWEEN_US: u64 = 2_500_000;
/// Just after an answer the hand is still on the mouse, and means nothing by it.
const LENIENT_US: u64 = 700_000;
/// Movement counts from where the cursor last stood still for this long.
const STILL_US: u64 = 500_000;
/// How many of the model's last cursor positions are remembered, and how far
/// from one of them (px) the cursor may be found.
const TRAIL: usize = 24;
const TOLERANCE: i32 = 3;
/// A position off the trail counts 2, one on it takes 1 back; the user is
/// pulling at this sum. A single jump is some program moving the cursor.
const PULL: u32 = 6;

/// Only the location and quiet time matter. No key codes or text leave the
/// detector. A tap can also identify the original window of a pointer event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Interaction {
    Pointer { at: (i32, i32), window: Option<u32> },
    Keyboard,
}

/// A driver resolves the target once, before any glide, guard or focus loan.
/// The test must use that snapshot, including for a window that later moves.
pub type InputTarget = Box<dyn Fn(Interaction) -> bool + Send + Sync>;

// A launch may be selected without any screen data. While the model
// chooses, a new physical gesture revokes the original handoff even if a
// later capture falls outside the ordinary per-window pause.
#[derive(Clone, Copy, Default)]
pub(crate) enum Submission {
    #[default]
    None,
    Sent(u64),
    Interrupted,
}

#[derive(Default)]
struct Activity {
    // Bounded history covers input while the model thinks, including a
    // pointer that crosses the target and is already elsewhere at dispatch.
    recent: VecDeque<(Interaction, u64)>,
    lost_until: u64,
    submission: Submission,
}

impl Activity {
    fn note(&mut self, what: Interaction, until: u64) {
        if matches!(self.submission, Submission::Sent(_)) {
            self.submission = Submission::Interrupted;
        }
        // A high-rate drag in one known window must not exhaust the
        // history and make work in every other window look stale.
        if let Some((prev, end)) = self.recent.back_mut() {
            let same_window = matches!((*prev, what),
                (Interaction::Pointer { window: Some(a), .. },
                 Interaction::Pointer { window: Some(b), .. }) if a == b);
            if *prev == what || same_window {
                *prev = what;
                *end = (*end).max(until);
                return;
            }
        }
        if self.recent.len() >= 512 {
            let (_, old) = self.recent.pop_front().unwrap();
            self.lost_until = self.lost_until.max(old);
        }
        self.recent.push_back((what, until));
    }
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TakeoverConfig {
    /// Cursor movement (px, OS units) that counts as the user.
    pub move_threshold_px: i32,
    /// After an injected action ends, the cursor may still follow it this long (event latency).
    pub grace_ms: u64,
    /// After a takeover, refuse new actions this long (renewed while the user keeps going).
    pub hold_ms: u64,
    pub poll_ms: u64,
}

impl Default for TakeoverConfig {
    fn default() -> Self {
        Self {
            move_threshold_px: 8,
            grace_ms: 150,
            hold_ms: 1500,
            poll_ms: 5,
        }
    }
}

/// Who has the mouse: shared between the executor (which tells what it
/// injects), the poller (which tells what the user does) and the session loop
/// (which knows what the model is up to). All times are on the session clock.
#[derive(Default)]
pub struct Takeover {
    /// The model has a pointer of its own.
    apart: bool,
    injecting: AtomicBool,
    /// When the last injected input ended.
    last_inject_end_us: AtomicU64,
    /// An Esc seen before this may be ours, and so may any key.
    own_escape_until_us: AtomicU64,
    own_keys_until_us: AtomicU64,
    /// Where the model put the cursor lately, in the units of [`InputSample`].
    trail: Mutex<VecDeque<(i32, i32)>>,
    /// No actions run before this time.
    hold_until_us: AtomicU64,
    /// Only a connected client has a gateway to acknowledge local stops.
    /// The poller must close this gate before it cancels the executor epoch.
    pending_stops: Option<Mutex<Vec<&'static str>>>,
    /// When the user last moved the mouse, held a key, a button of the mouse, or
    /// keys that may lead to another window; 0 = never.
    moved_us: AtomicU64,
    typed_us: AtomicU64,
    clicked_us: AtomicU64,
    switched_us: AtomicU64,
    /// They have written a letter, and nothing since that ends a word,
    word: AtomicBool,
    /// and the last key was on a keyboard that only the user can press.
    certain: AtomicBool,
    /// When the user last did something of their own.
    touched_us: AtomicU64,
    /// When the model's last turn ended, and how often the user has come back
    /// since the start.
    ended_us: AtomicU64,
    bout: AtomicU32,
    /// The user holds a button of the mouse.
    pressing: AtomicBool,
    /// Interventions are independent of the Esc/Stop state. Never run window
    /// queries here or on the event tap thread.
    activity: Mutex<Activity>,
    /// What the user still holds belongs to what they said to the model.
    addressed: AtomicBool,
    /// Since when an action waits for the user's hand to rest; 0 = none does.
    waiting_us: AtomicU64,
    /// Since when the model has wanted to do something, while the user types
    /// without a pause; 0 = not at all.
    eager_us: AtomicU64,
    lenient_until_us: AtomicU64,
    /// A question waits for the user.
    asking: AtomicBool,
    /// The model was told something, or began on its own, and is not done.
    turn: AtomicBool,
    /// The model's voice can be heard until then.
    talks_until_us: AtomicU64,
    /// See [`Takeover::stop`].
    stopped: AtomicBool,
}

fn lately(at: &AtomicU64, now_us: u64, within_us: u64) -> bool {
    match at.load(SeqCst) {
        // Never, or it is not over yet.
        0 | u64::MAX => false,
        at => now_us < at + within_us,
    }
}

impl Takeover {
    /// `apart`: the model does not move the user's cursor, so that the user
    /// moving it means nothing.
    pub fn new(apart: bool) -> Self {
        Self {
            apart,
            ..Self::default()
        }
    }

    pub(crate) fn connected(apart: bool) -> Self {
        Self {
            pending_stops: Some(Mutex::default()),
            ..Self::new(apart)
        }
    }

    pub(crate) fn stopping(&self, reason: &'static str) {
        if let Some(stops) = &self.pending_stops {
            stops.lock().unwrap().push(reason);
        }
    }

    // The gateway echoes one global Cancel per Stop, including while paused.
    // A physical trip may race a Stop sent directly by the session thread.
    // A coincident cancellation, e.g. "audio_input_lost", must not release
    // the stop gate or consume a deferred UI follow-up.
    pub(crate) fn acknowledged(&self, reason: &str) -> bool {
        if let Some(stops) = &self.pending_stops {
            let mut pending = stops.lock().unwrap();
            if let Some(i) = pending.iter().position(|r| *r == reason) {
                pending.swap_remove(i);
                return true;
            }
        }
        false
    }

    pub(crate) fn awaiting_cancel(&self) -> bool {
        self.pending_stops
            .as_ref()
            .is_some_and(|s| !s.lock().unwrap().is_empty())
    }

    pub fn begin_inject(&self) {
        self.injecting.store(true, SeqCst);
    }

    pub fn end_inject(&self, now_us: u64) {
        self.last_inject_end_us.store(now_us, SeqCst);
        self.injecting.store(false, SeqCst);
    }

    /// The model is about to put the cursor there.
    pub fn expect(&self, at: (i32, i32)) {
        let mut t = self.trail.lock().unwrap_or_else(|e| e.into_inner());
        if t.len() == TRAIL {
            t.pop_front();
        }
        t.push_back(at);
    }

    fn expected(&self, (x, y): (i32, i32)) -> bool {
        let t = self.trail.lock().unwrap_or_else(|e| e.into_inner());
        t.iter()
            .any(|(a, b)| (a - x).abs().max((b - y).abs()) <= TOLERANCE)
    }

    /// The model presses Esc itself (`None`), or let go of it at that time.
    pub fn own_escape(&self, ended_us: Option<u64>) {
        self.own_escape_until_us
            .store(ended_us.unwrap_or(u64::MAX), SeqCst);
    }

    /// The same for keys in general.
    pub fn own_keys(&self, ended_us: Option<u64>) {
        self.own_keys_until_us
            .store(ended_us.unwrap_or(u64::MAX), SeqCst);
    }

    /// Whether the cursor may be moving because of us.
    pub fn maybe_ours(&self, now_us: u64, grace_us: u64) -> bool {
        self.injecting.load(SeqCst) || now_us < self.last_inject_end_us.load(SeqCst) + grace_us
    }

    pub fn hold(&self, until_us: u64) {
        self.hold_until_us.fetch_max(until_us, SeqCst);
    }

    /// The user has (recently) taken over: actions must not run.
    pub fn held(&self, now_us: u64) -> bool {
        now_us < self.hold_until_us.load(SeqCst)
    }

    /// The user is asked something, or no longer.
    pub fn ask(&self, on: bool) {
        self.asking.store(on, SeqCst);
    }

    /// The user answered, most likely with the mouse.
    pub fn answered(&self, now_us: u64) {
        self.lenient_until_us.store(now_us + LENIENT_US, SeqCst);
        self.moved_us.store(now_us, SeqCst);
        self.hold_until_us.store(0, SeqCst);
        self.ask(false);
        self.addressed(true);
    }

    /// The model has something to answer or to do, or is done with it.
    pub fn turn(&self, open: bool, now_us: u64) {
        let was = self.turn.swap(open, SeqCst);
        if was && !open {
            self.activity.lock().unwrap().submission = Submission::None;
            self.ended_us.store(now_us, SeqCst);
        } else if open && !was && self.touched_us.load(SeqCst) > self.ended_us.load(SeqCst) {
            self.bout.fetch_add(1, SeqCst);
        }
    }

    pub fn talks_until(&self, us: u64) {
        self.talks_until_us.store(us, SeqCst);
    }

    /// The user is in the middle of something that an action would disturb.
    /// To be asked when one wants to go ahead.
    pub fn occupied(&self, now_us: u64) -> bool {
        let moves = !self.apart && lately(&self.moved_us, now_us, REST_US);
        // Over our own keys we could not hear theirs.
        let unheard = !self.certain.load(SeqCst)
            && self.user(now_us).busy
            && lately(&self.own_keys_until_us, now_us, LISTEN_US);
        moves || self.pressing.load(SeqCst) || unheard || self.types(now_us)
    }

    /// Whether the user has not paused since the last key.
    fn types_on(&self, now_us: u64) -> bool {
        lately(&self.typed_us, now_us, self.pause_us())
    }

    fn pause_us(&self) -> u64 {
        match self.word.load(SeqCst) {
            true => WORD_US,
            false => PAUSE_US,
        }
    }

    /// The same, but the longer the model has waited, the less counts as a pause.
    fn types(&self, now_us: u64) -> bool {
        if !self.types_on(now_us) {
            self.eager_us.store(0, SeqCst);
            return false;
        }
        let new = self
            .eager_us
            .compare_exchange(0, now_us.max(1), SeqCst, SeqCst);
        let waited = new.map_or_else(|since| now_us.saturating_sub(since), |_| 0);
        let (left, most) = (EAGER_US.saturating_sub(waited), EAGER_US - YIELD_US);
        let pause = self.pause_us() * left.min(most) / most;
        !self.apart || lately(&self.typed_us, now_us, pause)
    }

    /// The model has its turn now.
    pub fn began(&self, now_us: u64) {
        if self.eager_us.load(SeqCst) != 0 {
            let since = (now_us + NEXT_US).saturating_sub(EAGER_US);
            self.eager_us.fetch_max(since.max(1), SeqCst);
        }
    }

    /// The user has done something since then that an action would disturb.
    pub fn stirred(&self, since_us: u64) -> bool {
        let moved = !self.apart && self.moved_us.load(SeqCst) > since_us;
        moved
            || self.pressing.load(SeqCst)
            || self.clicked_us.load(SeqCst) > since_us
            || self.typed_us.load(SeqCst) > since_us
    }

    /// The user turned to the model, and is done with what they did before.
    /// `by_hand`: what they typed or clicked last was meant for the model.
    pub fn addressed(&self, by_hand: bool) {
        self.activity.lock().unwrap().submission = Submission::None;
        self.reset_gesture(by_hand);
    }

    fn reset_gesture(&self, by_hand: bool) {
        self.addressed.store(true, SeqCst);
        for t in [&self.typed_us, &self.clicked_us, &self.switched_us] {
            t.store(0, SeqCst);
        }
        if by_hand {
            self.touched_us.store(0, SeqCst);
        }
    }

    pub(crate) fn submitted(&self, now_us: u64) {
        let mut activity = self.activity.lock().unwrap();
        self.reset_gesture(true);
        activity.submission = Submission::Sent(now_us);
    }

    pub(crate) fn submission(&self) -> Submission {
        self.activity.lock().unwrap().submission
    }

    /// The model does not move the user's cursor.
    pub fn apart(&self) -> bool {
        self.apart
    }

    fn manual(&self) -> bool {
        self.apart && !self.asking.load(SeqCst) && !self.addressed.load(SeqCst)
    }

    fn note(&self, what: Interaction, until: u64) {
        self.activity.lock().unwrap().note(what, until);
    }

    /// A decision must be based on a capture *started* after the pause,
    /// including for actions that waited in a queue. A newer event elsewhere
    /// does not erase an earlier intervention here.
    pub(crate) fn disturbed(&self, target: &InputTarget, since_us: u64) -> bool {
        let activity = self.activity.lock().unwrap();
        activity.lost_until > since_us
            || activity
                .recent
                .iter()
                .rev()
                .any(|&(what, until)| until > since_us && target(what))
    }

    pub(crate) fn pointer_input(&self, at: (i32, i32), window: Option<u32>, now_us: u64) {
        if self.manual() {
            self.note(Interaction::Pointer { at, window }, now_us + REST_US);
        }
    }

    #[cfg(feature = "native")]
    pub(crate) fn guarded_key(&self, now_us: u64) {
        self.note(Interaction::Keyboard, now_us + PAUSE_US);
    }

    pub fn user(&self, now_us: u64) -> User {
        let within = |us| {
            let both = [&self.typed_us, &self.clicked_us];
            both.into_iter().any(|t| lately(t, now_us, us))
        };
        User {
            busy: within(BUSY_US),
            lately: within(CHOOSE_US),
            word: self.word.load(SeqCst),
            clicks: lately(&self.clicked_us, now_us, SWITCH_US),
            switches: lately(&self.switched_us, now_us, SWITCH_US),
            bout: self.bout.load(SeqCst),
            stops: self.engaged(now_us, false),
        }
    }

    /// An action waits since then for the user to pause; `None`: no longer.
    pub fn wait(&self, since_us: Option<u64>) {
        self.waiting_us
            .store(since_us.map_or(0, |t| t.max(1)), SeqCst);
    }

    /// The user may want Esc for something of their own.
    fn needs_escape(&self, now_us: u64) -> bool {
        let both = [&self.typed_us, &self.clicked_us];
        let waits = self.waiting_us.load(SeqCst);
        let waits = waits != 0 && now_us > waits + AWARE_US;
        waits || both.iter().any(|t| lately(t, now_us, OWN_US))
    }

    /// The user has pressed Esc, and no program gets to know of it. So it is for the model, whatever
    /// else speaks against that.
    pub fn stop(&self) {
        self.stopped.store(true, SeqCst);
    }

    /// There is something that Esc can stop.
    pub(crate) fn engaged(&self, now_us: u64, busy: bool) -> bool {
        busy || self.turn.load(SeqCst)
            || self.asking.load(SeqCst)
            || now_us < self.talks_until_us.load(SeqCst)
    }

    /// Moving the mouse now takes it away from the model.
    fn has_mouse(&self, now_us: u64, busy: bool) -> bool {
        let answers = self.asking.load(SeqCst) || now_us < self.lenient_until_us.load(SeqCst);
        if self.apart || answers {
            return false;
        }
        match self.waiting_us.load(SeqCst) {
            0 => {
                let last = self.last_inject_end_us.load(SeqCst);
                busy || self.turn.load(SeqCst) && now_us < last + BETWEEN_US
            }
            since => now_us > since + PATIENCE_US,
        }
    }
}

/// What the user did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trip {
    Escape,
    /// Esc as well, but it may have been for something of their own. It takes a
    /// second one to stop the model.
    Once,
    MouseMoved {
        dx: i32,
        dy: i32,
    },
}

/// What is down on a keyboard and a mouse.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Held {
    pub escape: bool,
    /// Any key.
    pub key: bool,
    /// One that writes a letter,
    pub letter: bool,
    /// or that ends a word, or chooses one from what an input method offers.
    pub end: bool,
    /// Ctrl, Alt or the like, as for changing windows.
    pub chord: bool,
    /// A button of the mouse.
    pub button: bool,
}

impl Held {
    /// Whether the user is in the middle of a word now, if this changes it. `was`: what was down
    /// a moment ago.
    fn word(self, was: Self) -> Option<bool> {
        // A shortcut writes nothing.
        let (letter, end) = (self.letter && !self.chord, self.end || self.chord);
        match (letter, end) {
            // Who types fast presses the next key before they let go of the last one.
            (true, true) if was.end => (!was.letter).then_some(true),
            (true, true) => Some(false),
            (false, false) => None,
            _ => Some(letter),
        }
    }
}

/// One sample of the input devices.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InputSample {
    pub cursor: (i32, i32),
    /// The user holds this, for certain,
    pub theirs: Held,
    /// and this the user or the model.
    pub any: Held,
}

/// Source of [`InputSample`]s: the OS in production, a fake in tests.
pub trait InputProbe {
    fn sample(&mut self) -> Option<InputSample>;
    /// A listen-only tap can distinguish physical movement from the virtual
    /// hand's round trip, even during injection. Other probes use polling.
    fn pointer_events(&mut self, _model: &Takeover, _now_us: u64, _threshold: i32) -> bool {
        false
    }
}

/// Builds the probe on the poller thread (OS handles need not be `Send`).
pub type ProbeFactory = Box<dyn FnOnce() -> anyhow::Result<Box<dyn InputProbe>> + Send>;

/// Tells what the user does from one sample per poll.
#[derive(Default)]
pub struct Detector {
    last: Option<InputSample>,
    /// Where the cursor rested. Movement counts from there, so that a slow
    /// hand is noticed as well.
    rest: (i32, i32),
    /// When it last changed its place.
    changed_us: u64,
    /// How much speaks for the user pulling against the model.
    pull: u32,
    /// The current Esc press has been seen to.
    esc_seen: bool,
    /// When Esc was pressed without stopping the model, and when the user was
    /// last told.
    spared_us: Option<u64>,
    told_us: Option<u64>,
    /// When Esc stopped the model, and when it was the hand that told so. The
    /// key itself may be still to come.
    stopped_us: Option<u64>,
    kept_us: Option<u64>,
    /// The native tap reports pointer activity separately, excluding our
    /// own movements. The existing kill-switch detector still runs.
    tagged_pointer: bool,
    /// Since when some key is down, for certain the user's or perhaps ours.
    key_since: [Option<u64>; 2],
}

impl Detector {
    /// An Esc was for the model, and is nothing of the user's own.
    fn stop(&mut self, now_us: u64, model: &Takeover) -> Trip {
        (self.spared_us, self.stopped_us) = (None, Some(now_us));
        model.addressed(true);
        Trip::Escape
    }

    /// `busy`: the executor has something to do. Returns what the user did if
    /// it stops the model, or nearly does.
    pub fn poll(
        &mut self,
        s: InputSample,
        now_us: u64,
        model: &Takeover,
        busy: bool,
        cfg: &TakeoverConfig,
    ) -> Option<Trip> {
        let grace_us = cfg.grace_ms * 1000;
        let prev = self.last.replace(s);
        let (theirs, any) = (s.theirs, s.any);

        let same = |t: &u64| now_us < t + SAME_US;
        if model.stopped.swap(false, SeqCst) && !self.stopped_us.as_ref().is_some_and(same) {
            self.kept_us = Some(now_us);
            return Some(self.stop(now_us, model));
        }
        if !(theirs.escape || any.escape) {
            self.esc_seen = false;
        } else if !self.esc_seen && self.kept_us.take().as_ref().is_some_and(same) {
            self.esc_seen = true;
            model.addressed(true);
        } else if !self.esc_seen && model.engaged(now_us, busy) {
            // Once per press. An Esc we injected is released before the grace
            // period ends; one still held after it is the user's.
            let own = model.own_escape_until_us.load(SeqCst);
            if theirs.escape || own == 0 || now_us >= own.saturating_add(grace_us) {
                self.esc_seen = true;
                let theirs = model.apart && model.needs_escape(now_us);
                let spared = self.spared_us.replace(now_us);
                if !theirs || spared.is_some_and(|t| now_us < t + INSIST_US) {
                    return Some(self.stop(now_us, model));
                }
                if self.told_us.is_none_or(|t| now_us > t + REMIND_US) {
                    self.told_us = Some(now_us);
                    return Some(Trip::Once);
                }
            }
        }

        let ours = model.maybe_ours(now_us, grace_us);
        // Our own clicks are where we put the cursor.
        let button =
            theirs.button || any.button && !(ours && (!model.apart || model.expected(s.cursor)));
        model.pressing.store(button, SeqCst);
        let [sure, maybe] = [(0, theirs.key), (1, any.key)].map(|(i, down)| {
            let since = down.then(|| self.key_since[i].unwrap_or(now_us));
            self.key_since[i] = since;
            since.is_some_and(|t| now_us < t + STUCK_US)
        });
        let own_keys = model.own_keys_until_us.load(SeqCst);
        let echo = own_keys != 0 && now_us < own_keys.saturating_add(ECHO_US);
        let maybe = maybe && !echo;
        if !(theirs.key || theirs.button || any.key || any.button) {
            model.addressed.store(false, SeqCst);
        } else if !model.addressed.load(SeqCst) {
            let now_us = now_us.max(1);
            let key = sure || maybe;
            if key {
                if !model.types_on(now_us) {
                    model.eager_us.store(0, SeqCst);
                }
                model.typed_us.store(now_us, SeqCst);
                let was = prev.map(|p| if sure { p.theirs } else { p.any });
                let now = if sure { theirs } else { any };
                if let Some(on) = now.word(was.unwrap_or_default()) {
                    model.word.store(on, SeqCst);
                }
                model.certain.store(sure, SeqCst);
                if !now.escape && model.manual() {
                    model.note(Interaction::Keyboard, now_us + model.pause_us());
                }
            }
            if button {
                if !self.tagged_pointer {
                    model.pointer_input(s.cursor, None, now_us);
                }
                model.clicked_us.store(now_us, SeqCst);
                model.word.store(false, SeqCst);
            }
            if sure && theirs.chord || maybe && any.chord {
                model.switched_us.store(now_us, SeqCst);
            }
            if key || button {
                model.touched_us.store(now_us, SeqCst);
            }
        }

        let Some(prev) = prev else {
            self.rest = s.cursor;
            return None;
        };
        let changed = s.cursor != prev.cursor;
        if changed {
            self.changed_us = now_us;
        }
        let (dx, dy) = (s.cursor.0 - self.rest.0, s.cursor.1 - self.rest.1);
        let theirs = if model.maybe_ours(now_us, grace_us) {
            self.rest = s.cursor;
            if changed && model.expected(s.cursor) {
                self.pull = self.pull.saturating_sub(1);
            } else if changed {
                self.pull += 2;
            }
            self.pull >= PULL
        } else {
            self.pull = 0;
            let far = dx.abs().max(dy.abs()) >= cfg.move_threshold_px;
            if far || now_us > self.changed_us + STILL_US {
                self.rest = s.cursor;
            }
            far
        };
        if !theirs {
            return None;
        }
        self.pull = 0;
        model.moved_us.store(now_us.max(1), SeqCst);
        if !self.tagged_pointer {
            model.pointer_input(s.cursor, None, now_us);
        }
        if model.held(now_us) {
            // Still at it.
            model.hold(now_us + cfg.hold_ms * 1000);
            return None;
        }
        model
            .has_mouse(now_us, busy)
            .then_some(Trip::MouseMoved { dx, dy })
    }
}

/// Starts the poller thread. On a takeover it cancels `executor` immediately,
/// holds new actions, and reports the trip on `trips`. Without `trips` nothing
/// stops the model, which still waits while the user is busy.
/// Returns once the probe is open (or failed to open).
pub fn spawn_poller(
    make_probe: ProbeFactory,
    cfg: TakeoverConfig,
    state: Arc<Takeover>,
    executor: Executor,
    clock: SessionClock,
    trips: Option<mpsc::UnboundedSender<Trip>>,
    stop: Arc<AtomicBool>,
) -> anyhow::Result<()> {
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("takeover".into())
        .spawn(move || {
            let mut probe = match make_probe() {
                Ok(p) => {
                    let _ = ready_tx.send(Ok(()));
                    p
                }
                Err(e) => {
                    let _ = ready_tx.send(Err(e));
                    return;
                }
            };
            let mut det = Detector::default();
            while !stop.load(SeqCst) {
                if let Some(s) = probe.sample() {
                    let now = clock.now_us();
                    det.tagged_pointer =
                        state.apart() && probe.pointer_events(&state, now, cfg.move_threshold_px);
                    let trip = det.poll(s, now, &state, executor.busy(), &cfg);
                    if let (Some(trip), Some(trips)) = (trip, &trips) {
                        if trip != Trip::Once {
                            state.stopping(PHYSICAL_TAKEOVER);
                            state.hold(now + cfg.hold_ms * 1000);
                            executor.cancel_input(trip == Trip::Escape);
                            info!(?trip, "physical takeover: cancelled queued actions");
                        }
                        if trips.send(trip).is_err() {
                            break;
                        }
                    }
                }
                std::thread::sleep(Duration::from_millis(cfg.poll_ms.max(1)));
            }
        })?;
    ready_rx
        .recv()
        .map_err(|_| anyhow::anyhow!("takeover thread died"))?
}

#[cfg(feature = "kill-switch")]
pub use native::NativeProbe;

#[cfg(feature = "kill-switch")]
mod native {
    use super::*;
    use device_query::{DeviceQuery, DeviceState, Keycode};

    const CHORD: &[Keycode] = &[
        Keycode::LControl,
        Keycode::RControl,
        Keycode::LAlt,
        Keycode::RAlt,
        Keycode::LMeta,
        Keycode::RMeta,
        Keycode::Command,
        Keycode::RCommand,
        Keycode::LOption,
        Keycode::ROption,
    ];

    /// The digits do so as well.
    const END: &[Keycode] = &[
        Keycode::Space,
        Keycode::Enter,
        Keycode::NumpadEnter,
        Keycode::Tab,
        Keycode::Escape,
    ];

    /// Reads the real cursor and keyboard (X11, macOS, Windows).
    pub struct NativeProbe {
        dev: DeviceState,
    }

    impl NativeProbe {
        /// Fails without an X display (Linux) or accessibility permission (macOS).
        pub fn open() -> anyhow::Result<Self> {
            let dev = DeviceState::checked_new().ok_or_else(|| {
                anyhow::anyhow!(
                    "cannot read the mouse/keyboard (no X display, or missing accessibility permission)"
                )
            })?;
            Ok(Self { dev })
        }
    }

    impl InputProbe for NativeProbe {
        fn sample(&mut self) -> Option<InputSample> {
            let m = self.dev.get_mouse();
            let keys = self.dev.get_keys();
            // Named by the letter that is on them.
            let letter = |k: &Keycode| matches!(k.to_string().as_bytes(), [b'A'..=b'Z']);
            let end = |k: &Keycode| {
                let name = k.to_string();
                let digit = name.ends_with(|c: char| c.is_ascii_digit()) && !name.starts_with('F');
                digit || END.contains(k)
            };
            let any = Held {
                escape: keys.contains(&Keycode::Escape),
                key: !keys.is_empty(),
                letter: keys.iter().any(letter),
                end: keys.iter().any(end),
                chord: keys.iter().any(|k| CHORD.contains(k)),
                button: m.button_pressed.contains(&true),
            };
            Some(InputSample {
                cursor: m.coords,
                any,
                ..Default::default()
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_loss_is_never_a_receipt_for_an_explicit_stop() {
        let model = Takeover::connected(false);
        let reasons = ["user_stop", kotodama_proto::STOP_MUTED, PHYSICAL_TAKEOVER];
        for reason in reasons {
            model.stopping(reason);
        }
        for reason in reasons {
            assert!(!model.acknowledged("audio_input_lost"));
            assert!(model.awaiting_cancel());
            assert!(model.acknowledged(reason));
            assert!(!model.acknowledged(reason));
        }
        assert!(!model.awaiting_cancel());
        assert!(!model.acknowledged("audio_input_lost"));
    }

    /// A poller with a clock of its own.
    struct Desk {
        now: u64,
        at: (i32, i32),
        esc: bool,
        key: bool,
        letter: bool,
        button: bool,
        busy: bool,
        model: Takeover,
        det: Detector,
    }

    impl Desk {
        fn new() -> Self {
            let mut d = Self {
                now: 10_000_000,
                at: (100, 100),
                esc: false,
                key: false,
                letter: false,
                button: false,
                busy: false,
                model: Takeover::default(),
                det: Detector::default(),
            };
            assert_eq!(d.ms(50), []);
            d
        }

        /// The user presses the key of a letter, and lets go of it.
        fn letter(&mut self) {
            self.letter = true;
            assert_eq!(self.ms(60), []);
            self.letter = false;
            assert_eq!(self.ms(60), []);
        }

        /// Lets this many milliseconds pass, one poll every five.
        fn ms(&mut self, ms: u64) -> Vec<Trip> {
            self.hand(ms, (0, 0))
        }

        /// The same, while the user moves the mouse by `by` pixels per poll.
        fn hand(&mut self, ms: u64, by: (i32, i32)) -> Vec<Trip> {
            let cfg = TakeoverConfig::default();
            let mut trips = vec![];
            for _ in 0..ms / 5 {
                self.now += 5_000;
                self.at = (self.at.0 + by.0, self.at.1 + by.1);
                let s = InputSample {
                    cursor: self.at,
                    any: Held {
                        escape: self.esc,
                        key: self.esc || self.key || self.letter,
                        letter: self.letter,
                        button: self.button,
                        ..Held::default()
                    },
                    theirs: Held::default(),
                };
                let trip = self.det.poll(s, self.now, &self.model, self.busy, &cfg);
                if trip.is_some_and(|t| t != Trip::Once) {
                    self.model.hold(self.now + cfg.hold_ms * 1000);
                    // Like the executor, which is cancelled.
                    self.busy = false;
                }
                trips.extend(trip);
            }
            trips
        }

        /// The model moves the cursor along x, one step per poll, while the
        /// user pulls by `pull` in between.
        fn glide(&mut self, steps: i32, pull: (i32, i32)) -> Vec<Trip> {
            let mut trips = vec![];
            let from = self.at;
            for i in 1..=steps {
                let to = (from.0 + 20 * i, from.1);
                self.model.begin_inject();
                self.model.expect(to);
                self.at = to;
                self.model.end_inject(self.now);
                trips.extend(self.hand(5, pull));
            }
            trips
        }
    }

    #[test]
    fn a_grab_stops_a_model_at_work_once() {
        let mut d = Desk::new();
        d.busy = true;
        // A bump against the table does not count.
        assert_eq!(d.hand(5, (3, 2)), []);
        assert_eq!(d.ms(1000), []);
        assert_eq!(d.hand(5, (4, 0)), []);
        // A slow hand does, though it never makes a leap.
        let trips = d.hand(100, (1, 0));
        assert!(matches!(trips[..], [Trip::MouseMoved { .. }]), "{trips:?}");
        // The rest of the movement belongs to the same grab, and prolongs the hold.
        d.busy = true;
        assert_eq!(d.hand(3000, (3, 1)), []);
        assert!(d.model.held(d.now + 1_400_000));
        assert_eq!(d.ms(1600), []);
        assert!(!d.model.held(d.now));
    }

    #[test]
    fn an_idle_model_leaves_the_mouse_to_the_user() {
        let mut d = Desk::new();
        assert_eq!(d.hand(2000, (5, 3)), []);
        // It does not start to act while the hand moves.
        assert!(d.model.occupied(d.now));
        d.model.wait(Some(d.now));
        d.busy = true;
        assert_eq!(d.hand(1900, (5, 3)), []);
        assert_eq!(d.ms(200), []);
        assert!(d.model.occupied(d.now));
        assert_eq!(d.ms(100), []);
        assert!(!d.model.occupied(d.now));
        // But it does not wait for ever.
        d.model.wait(Some(d.now));
        let trips = d.hand(2100, (5, 3));
        assert_eq!(trips.len(), 1);
        assert!(d.model.held(d.now));
    }

    #[test]
    fn between_two_actions_the_model_still_has_the_mouse() {
        let mut d = Desk::new();
        d.model.turn(true, d.now);
        d.model.end_inject(d.now);
        assert_eq!(d.ms(1000), []);
        assert_eq!(d.hand(50, (10, 0)).len(), 1);

        // Later it has let go, even if it is still thinking or talking.
        let mut d = Desk::new();
        d.model.turn(true, d.now);
        d.model.end_inject(d.now);
        assert_eq!(d.ms(2600), []);
        assert_eq!(d.hand(500, (10, 0)), []);
    }

    #[test]
    fn follows_the_models_own_moves_and_notices_a_pull_against_them() {
        let mut d = Desk::new();
        d.busy = true;
        assert_eq!(d.glide(40, (0, 0)), []);
        assert_eq!(d.ms(400), []);
        // Some program moves the cursor once: to a dialog's default button.
        assert_eq!(d.glide(5, (0, 0)), []);
        d.at = (700, 700);
        assert_eq!(d.ms(400), []);
        // The user holds against it.
        let trips = d.glide(10, (-6, 5));
        assert_eq!(trips.len(), 1, "{trips:?}");
        // The same just after an action, in the grace period.
        let mut d = Desk::new();
        d.busy = true;
        assert_eq!(d.glide(3, (0, 0)), []);
        assert_eq!(d.hand(25, (0, 7)).len(), 1);
    }

    #[test]
    fn a_question_is_answered_with_the_mouse() {
        let mut d = Desk::new();
        d.busy = true;
        d.model.turn(true, d.now);
        d.model.ask(true);
        assert_eq!(d.hand(3000, (4, 4)), []);
        // They click yes and move on. The model waits for the hand to rest.
        d.model.answered(d.now);
        assert!(d.model.occupied(d.now));
        assert_eq!(d.hand(600, (4, 4)), []);
        assert_eq!(d.ms(300), []);
        assert!(!d.model.occupied(d.now));
        // From then on it is a grab again.
        assert_eq!(d.hand(100, (4, 4)).len(), 1);
    }

    #[test]
    fn knows_whether_the_user_does_something_of_their_own() {
        let mut d = Desk::new();
        d.model = Takeover::new(true);
        let idle = User::default();
        assert_eq!(d.model.user(d.now), idle);
        // Enter sends the text, and is let go a little later.
        d.key = true;
        assert_eq!(d.ms(50), []);
        d.model.addressed(true);
        assert_eq!(d.ms(80), []);
        d.key = false;
        assert_eq!(d.ms(50), []);
        assert_eq!(d.model.user(d.now), idle);
        assert!(!d.model.occupied(d.now));
        // Our own click is where we put the cursor, theirs is not.
        d.model.begin_inject();
        d.model.expect(d.at);
        d.button = true;
        assert_eq!(d.ms(20), []);
        assert_eq!(d.model.user(d.now), idle);
        d.at.0 += 200;
        assert_eq!(d.ms(20), []);
        assert!(d.model.occupied(d.now));
        d.button = false;
        d.model.end_inject(d.now);
        assert_eq!(d.ms(20), []);
        let user = d.model.user(d.now);
        assert!(user.busy && user.clicks && !user.switches);
        assert_eq!(d.ms(5_000), []);
        let user = d.model.user(d.now);
        assert!(user.busy && !user.clicks);
        assert_eq!(d.ms(60_000), []);
        assert_eq!(d.model.user(d.now), idle);
        // A stuck key does not keep the model waiting for ever.
        d.key = true;
        assert_eq!(d.ms(4_000), []);
        assert!(d.model.occupied(d.now));
        assert_eq!(d.ms(2_000), []);
        assert!(!d.model.occupied(d.now));
    }

    #[test]
    fn listens_after_its_own_keys_and_not_while_it_holds_one() {
        let mut d = Desk::new();
        d.model = Takeover::new(true);
        d.button = true;
        assert_eq!(d.ms(80), []);
        d.button = false;
        assert_eq!(d.ms(2_000), []);
        assert!(d.model.user(d.now).busy && !d.model.occupied(d.now));
        d.model.own_keys(None);
        assert!(!d.model.occupied(d.now));
        d.model.own_keys(Some(d.now));
        assert!(d.model.occupied(d.now));
        assert_eq!(d.ms(300), []);
        assert!(!d.model.occupied(d.now));
    }

    #[test]
    fn knows_who_is_in_the_middle_of_a_word() {
        let model = Takeover::new(true);
        let mut det = Detector::default();
        let mut now = 1_000_000;
        // What is down in one sample after the other, and whether it is a word after each.
        let mut check = |all: &[(&str, bool)]| {
            for (i, (keys, word)) in all.iter().enumerate() {
                now += 5_000;
                let theirs = Held {
                    key: keys.contains(|c| c != '!'),
                    letter: keys.contains('a'),
                    end: keys.contains('_'),
                    chord: keys.contains('^'),
                    button: keys.contains('!'),
                    ..Held::default()
                };
                let s = InputSample {
                    theirs,
                    any: theirs,
                    ..InputSample::default()
                };
                det.poll(s, now, &model, false, &TakeoverConfig::default());
                assert_eq!(model.user(now).word, *word, "{i} of {all:?}");
            }
        };
        check(&[
            ("", false),
            ("a", true),
            ("", true),
            ("_", false),
            ("", false),
        ]);
        // Fast fingers: a letter, Space before it is up, and the next word before Space is.
        check(&[("a", true), ("a_", false), ("_", false), ("a_", true)]);
        check(&[("a", true), ("a_", false), ("a", true), ("", true)]);
        // Backspace and the arrows belong to it, and so does Shift.
        check(&[
            ("<", true),
            ("", true),
            ("s", true),
            ("sa", true),
            ("s", true),
        ]);
        // A click ends it, and shortcuts are no words.
        check(&[
            ("!", false),
            ("", false),
            ("^", false),
            ("^a", false),
            ("a", true),
        ]);
        check(&[("^a", false), ("^", false), ("", false), ("<", false)]);
    }

    #[test]
    fn who_never_pauses_does_not_keep_the_model_waiting_for_ever() {
        for apart in [true, false] {
            let mut d = Desk::new();
            d.model = Takeover::new(apart);
            // How long it takes until the model has its turn while they type on.
            let wait = |d: &mut Desk| {
                let begun = d.now;
                while d.now < begun + 20_000_000 {
                    d.letter();
                    if !d.model.occupied(d.now) {
                        d.model.began(d.now);
                        return Some((d.now - begun) / 1000);
                    }
                }
                None
            };
            let (first, next) = (wait(&mut d), wait(&mut d));
            if !apart {
                // Their keys would mix with those of the model.
                assert_eq!((first, next), (None, None));
                continue;
            }
            assert!((4_000..5_200).contains(&first.unwrap()), "{first:?}");
            assert!((500..1_200).contains(&next.unwrap()), "{next:?}");
            // After a pause it waits as long as ever.
            assert_eq!(d.ms(1_300), []);
            assert!(!d.model.occupied(d.now));
            let first = wait(&mut d);
            assert!((4_000..5_200).contains(&first.unwrap()), "{first:?}");
            assert_eq!(d.ms(1_300), []);
            let first = wait(&mut d);
            assert!((4_000..5_200).contains(&first.unwrap()), "{first:?}");
        }
    }

    #[test]
    fn two_pointers_do_not_get_in_each_others_way() {
        let mut d = Desk::new();
        d.model = Takeover::new(true);
        d.busy = true;
        d.model.turn(true, d.now);
        assert_eq!(d.hand(3000, (7, 3)), []);
        assert!(!d.model.occupied(d.now));
        // An action would still come between the letters of a word.
        d.key = true;
        assert_eq!(d.ms(80), []);
        d.key = false;
        assert_eq!(d.ms(400), []);
        assert!(d.model.occupied(d.now));
        assert_eq!(d.ms(150), []);
        assert!(!d.model.occupied(d.now));
        // After a letter there may be more of the word to come.
        d.letter = true;
        assert_eq!(d.ms(80), []);
        d.letter = false;
        assert_eq!(d.ms(1100), []);
        assert!(d.model.occupied(d.now));
        assert_eq!(d.ms(150), []);
        assert!(!d.model.occupied(d.now));
        // Esc is what stops it.
        assert_eq!(d.ms(1500), []);
        d.esc = true;
        assert_eq!(d.ms(20), [Trip::Escape]);
    }

    #[test]
    fn local_intervention_survives_crossing_windows_without_a_trip() {
        let mut d = Desk::new();
        d.model = Takeover::new(true);
        d.model.turn(true, d.now);
        d.busy = true;
        let here: InputTarget = Box::new(|i| {
            matches!(i,
            Interaction::Pointer { at: (x, _), .. } if x < 200)
        });
        let keys: InputTarget = Box::new(|i| i == Interaction::Keyboard);
        let old = d.now;
        assert_eq!(d.hand(100, (10, 0)), []);
        assert!(d.model.disturbed(&here, old));
        assert!(!d.model.disturbed(&keys, old));
        assert_eq!(d.ms(300), []);
        assert!(!d.model.disturbed(&here, d.now));
        assert!(
            d.model.disturbed(&here, old),
            "rest cannot revive an old choice"
        );
        d.letter();
        assert!(d.model.disturbed(&keys, d.now));
        assert_eq!(d.ms(1250), []);
        assert!(!d.model.disturbed(&keys, d.now));
        assert!(!d.model.held(d.now) && !d.model.awaiting_cancel());
    }

    #[test]
    fn tagged_injection_and_answering_are_not_user_interventions() {
        let mut d = Desk::new();
        d.model = Takeover::new(true);
        d.det.tagged_pointer = true;
        let all: InputTarget = Box::new(|_| true);
        d.model.begin_inject();
        d.model.own_keys(None);
        d.key = true;
        assert_eq!(d.hand(100, (50, 30)), []);
        d.key = false;
        d.model.end_inject(d.now);
        d.model.own_keys(Some(d.now));
        d.model.ask(true);
        d.model.pointer_input((10, 20), None, d.now);
        d.button = true;
        assert_eq!(d.ms(50), []);
        d.model.answered(d.now);
        d.model.pointer_input((10, 20), None, d.now);
        assert!(!d.model.disturbed(&all, 0));
        d.button = false;
        assert_eq!(d.ms(20), []);
        d.model.pointer_input((10, 20), None, d.now);
        assert!(d.model.disturbed(&all, d.now));
    }

    #[test]
    fn a_long_drag_elsewhere_does_not_exhaust_the_history() {
        let model = Takeover::new(true);
        let other: InputTarget = Box::new(|i| {
            matches!(
                i,
                Interaction::Pointer {
                    window: Some(2),
                    ..
                }
            )
        });
        for x in 0..3000 {
            model.pointer_input((x, 50), Some(1), 1000 + x as u64);
        }
        assert!(!model.disturbed(&other, 0));
        assert_eq!(model.activity.lock().unwrap().recent.len(), 1);
    }

    #[test]
    fn esc_stops_whatever_there_is_to_stop() {
        let press = |d: &mut Desk| {
            d.esc = true;
            let trips = d.ms(300);
            d.esc = false;
            assert_eq!(d.ms(50), []);
            trips
        };
        // Nothing: Esc is just a key.
        assert_eq!(press(&mut Desk::new()), []);
        // One press, one trip, however long it is held.
        let mut d = Desk::new();
        d.busy = true;
        assert_eq!(press(&mut d), [Trip::Escape]);
        // A question, a thinking model, a voice.
        let mut d = Desk::new();
        d.model.ask(true);
        assert_eq!(press(&mut d), [Trip::Escape]);
        d.model.ask(false);
        d.model.turn(true, d.now);
        assert_eq!(press(&mut d), [Trip::Escape]);
        d.model.turn(false, d.now);
        assert_eq!(press(&mut d), []);
        d.model.talks_until(d.now + 1_000_000);
        assert_eq!(press(&mut d), [Trip::Escape]);

        // In the middle of the model's own input, too...
        let mut d = Desk::new();
        d.busy = true;
        d.model.begin_inject();
        assert_eq!(press(&mut d), [Trip::Escape]);
        // ...but not if it is the model that presses it,
        d.busy = true;
        d.model.own_escape(None);
        assert_eq!(press(&mut d), []);
        d.model.own_escape(Some(d.now));
        d.esc = true;
        assert_eq!(d.ms(140), []);
        // unless it stays down longer than the model held it.
        assert_eq!(d.ms(50), [Trip::Escape]);
    }

    #[test]
    fn somebody_who_types_can_use_esc_for_that() {
        let mut d = Desk::new();
        d.model = Takeover::new(true);
        d.model.turn(true, d.now);
        let press = |d: &mut Desk| {
            d.esc = true;
            let trips = d.ms(80);
            d.esc = false;
            assert_eq!(d.ms(200), []);
            trips
        };
        d.letter = true;
        assert_eq!(d.ms(80), []);
        d.letter = false;
        assert_eq!(d.ms(300), []);
        assert_eq!(press(&mut d), [Trip::Once]);
        assert_eq!(press(&mut d), [Trip::Escape]);
        // Later it is no part of that any more.
        assert_eq!(d.ms(3000), []);
        assert_eq!(press(&mut d), [Trip::Escape]);
        // Those who need it all the time are not told about it each time.
        d.letter();
        assert_eq!(press(&mut d), []);
        assert_eq!(d.ms(60_000), []);
        d.letter();
        assert_eq!(press(&mut d), [Trip::Once]);
        assert_eq!(d.ms(3000), []);
        // It closes the menu that they have opened,
        d.button = true;
        assert_eq!(d.ms(80), []);
        d.button = false;
        assert_eq!(d.ms(1000), []);
        assert_eq!(press(&mut d), []);
        assert_eq!(d.ms(3000), []);
        // or whatever else the model waits for.
        d.model.wait(Some(d.now));
        assert_eq!(d.ms(300), []);
        assert_eq!(press(&mut d), []);
        assert_eq!(press(&mut d), [Trip::Escape]);
        d.model.wait(None);
        assert_eq!(press(&mut d), [Trip::Escape]);
        // If it has only just begun to, that is because of this very key.
        assert_eq!(d.ms(3000), []);
        d.model.wait(Some(d.now));
        assert_eq!(press(&mut d), [Trip::Escape]);
        // Those who share the mouse with the model do not write beside it.
        let mut d = Desk::new();
        d.model.turn(true, d.now);
        d.letter = true;
        assert_eq!(d.ms(80), []);
        d.letter = false;
        assert_eq!(press(&mut d), [Trip::Escape]);
    }

    #[test]
    fn an_esc_that_the_hand_has_kept_stops_the_model() {
        let mut d = Desk::new();
        d.model = Takeover::new(true);
        d.model.turn(true, d.now);
        // Even if everything speaks for something of the user's own.
        d.letter();
        d.model.wait(Some(1));
        d.model.stop();
        assert_eq!(d.ms(20), [Trip::Escape]);
        // The probe hears of the same one,
        d.esc = true;
        assert_eq!(d.ms(500), []);
        d.esc = false;
        assert_eq!(d.ms(500), []);
        // and may be the first to do so.
        d.model.wait(None);
        d.esc = true;
        assert_eq!(d.ms(20), [Trip::Escape]);
        d.model.stop();
        assert_eq!(d.ms(500), []);
        d.esc = false;
        assert_eq!(d.ms(20), []);
        // Another one counts again.
        d.model.stop();
        assert_eq!(d.ms(20), [Trip::Escape]);
    }

    #[test]
    fn counts_the_times_the_user_comes_back() {
        let mut d = Desk::new();
        d.model = Takeover::new(true);
        let press = |d: &mut Desk| {
            for down in [false, true, false] {
                d.key = down;
                assert_eq!(d.ms(50), []);
            }
        };
        // What they type to the model is nothing of their own.
        press(&mut d);
        d.model.addressed(true);
        d.model.turn(true, d.now);
        assert_eq!(d.model.user(d.now).bout, 0);
        // While it works, they do something else, and hurry it up.
        press(&mut d);
        d.model.addressed(false);
        d.model.turn(true, d.now);
        d.model.turn(false, d.now);
        d.model.turn(true, d.now);
        assert_eq!(d.model.user(d.now).bout, 0);
        // Now they come from something else.
        d.model.turn(false, d.now);
        press(&mut d);
        d.model.addressed(false);
        d.model.turn(true, d.now);
        assert_eq!(d.model.user(d.now).bout, 1);
        d.model.turn(false, d.now);
        d.model.turn(true, d.now);
        assert_eq!(d.model.user(d.now).bout, 1);
    }

    #[test]
    fn injection_window_and_hold() {
        let t = Takeover::default();
        assert!(!t.maybe_ours(1_000_000, 150_000));
        t.begin_inject();
        assert!(t.maybe_ours(1_000_000, 150_000));
        t.end_inject(1_000_000);
        assert!(t.maybe_ours(1_100_000, 150_000));
        assert!(!t.maybe_ours(1_200_000, 150_000));
        t.hold(2_000_000);
        assert!(t.held(1_999_999) && !t.held(2_000_000));
        t.answered(1_500_000);
        assert!(!t.held(1_500_000));
    }
}
