//! The overlay at work: it hears from the client and keeps the windows drawn.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use std::sync::mpsc::{self, TryRecvError};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use anyhow::Result;
use tracing::debug;

use crate::annotations::Dismiss;
use crate::border::{self, Edge};
use crate::letters::Letters;
use crate::paint::{self, Bitmap};
use crate::scene::{Body, Isle, Look, Mark, Msg, Orb, Reply, Scene, Shot, Tip, World, BEAD};
use crate::window::{Desk, Event, Place, Sheet, SIDES};

/// Seconds between two pictures of the island while it moves, and of the lights, which are slower.
const FRAME: f64 = 1.0 / 60.0;
const SLOW: f64 = 1.0 / 30.0;

/// The island steps aside for the model within this time, if at all.
const ASIDE: Duration = Duration::from_millis(250);
/// It stays away until the model has clicked, but not for longer than this,
const AWAY: Duration = Duration::from_secs(3);
/// and a moment after that, for a system that is slow.
const AFTER: Duration = Duration::from_millis(150);

#[derive(Clone, Debug)]
pub struct Options {
    /// The monitor the model sees.
    pub place: Place,
    pub look: Look,
    /// Open even where the model may end up seeing the overlay.
    pub force: bool,
    /// What the model's own clicks bear, where a system has room for a mark. The island does not
    /// take them for the person's.
    pub mark: u32,
}

#[derive(Default)]
struct Way {
    /// Where the island takes clicks: x, y, width, height in device pixels of the monitor.
    caught: Option<[i32; 4]>,
    /// A native pointer grab may extend beyond the visible island.
    pressed: bool,
    /// A button on X11 may have an implicit grab, even outside its bounds.
    dismiss: bool,
    /// The model is about to click; the island steps aside until then.
    until: Option<Instant>,
    /// An unchanged input region that every outstanding click misses.
    clear: Option<[i32; 4]>,
}

impl Way {
    fn aside(&self) -> bool {
        self.until.is_some_and(|t| t > Instant::now())
    }

    fn reserve(&mut self, at: [i32; 2]) {
        // Keep a stationary stop button usable during clicks elsewhere.
        // Never expand into a reserved click, including rapid successive clicks.
        self.clear = self.caught.filter(|&area| {
            !self.pressed && !Self::hit(area, at) && (!self.aside() || self.clear == Some(area))
        });
        self.until = Some(Instant::now() + AWAY);
    }

    fn hit([x, y, w, h]: [i32; 4], at: [i32; 2]) -> bool {
        (x - 2..x + w + 2).contains(&at[0]) && (y - 2..y + h + 2).contains(&at[1])
    }

    fn allows(&self, area: [i32; 4], stop: bool) -> bool {
        !self.aside() || stop && self.clear == Some(area)
    }

    fn can_dismiss(&self, question: bool) -> bool {
        self.caught.is_some() && !self.pressed && !question && !self.aside()
    }
}

#[derive(Default)]
struct Shared {
    mic: AtomicU32,
    voice: AtomicU32,
    sounding: AtomicBool,
    way: Mutex<Way>,
    cleared: Condvar,
    gone: AtomicBool,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// How the rest of the client talks to the overlay, from any thread. Nothing here blocks except
/// [`Handle::make_way`], and everything is ignored once the overlay is gone.
#[derive(Clone)]
pub struct Handle {
    tx: mpsc::Sender<Msg>,
    shared: Arc<Shared>,
    windows: Vec<u32>,
    density: f32,
    start: [i32; 2],
}

impl Handle {
    pub fn tell(&self, msg: Msg) {
        let _ = self.tx.send(msg);
    }

    /// How loud the person is, 0 to 1.
    pub fn mic(&self, level: f32) {
        self.shared.mic.store(level.to_bits(), Relaxed);
    }

    /// How loud the model's voice is, and whether it is still talking.
    pub fn voice(&self, level: f32, sounding: bool) {
        self.shared.voice.store(level.to_bits(), Relaxed);
        self.shared.sounding.store(sounding, Relaxed);
    }

    /// The overlay's windows, which a picture of the desktop leaves out.
    pub fn windows(&self) -> &[u32] {
        &self.windows
    }

    /// Where the model's pointer comes from at first, just below the island: device pixels of the
    /// monitor.
    pub fn start(&self) -> [i32; 2] {
        self.start
    }

    /// Where the island takes clicks, if it does: x, y, width and height in device pixels of the
    /// monitor.
    pub fn caught(&self) -> Option<[i32; 4]> {
        lock(&self.shared.way).caught
    }

    /// Device pixels of the monitor to the overlay's own units.
    pub fn logical(&self, at: [i32; 2]) -> [f32; 2] {
        at.map(|v| v as f32 / self.density)
    }

    /// The model is about to press a mouse button at `at` (device pixels of the monitor).
    /// Returns false if the interactive windows could not step aside.
    /// After the click, [`Handle::passed`] has to be called.
    pub fn make_way(&self, at: [i32; 2]) -> bool {
        let end = Instant::now() + ASIDE;
        let mut way = lock(&self.shared.way);
        // Don't hide the pad under an existing press. Hiding it cancels
        // the native grab and discards the person's Stop on mouse-up.
        // Wait for release before reserving, with the same bounded timeout.
        let mut reserved = false;
        loop {
            if !reserved && !way.pressed {
                way.reserve(at);
                reserved = true;
            }
            let hit = way.caught.is_some_and(|r| Way::hit(r, at));
            if (!hit && !way.pressed && !way.dismiss) || self.shared.gone.load(Relaxed) {
                return true;
            }
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            way = self
                .shared
                .cleared
                .wait_timeout(way, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }

    /// The model has clicked, or will not.
    pub fn passed(&self) {
        let mut way = lock(&self.shared.way);
        way.until = way.until.map(|t| t.min(Instant::now() + AFTER));
    }
}

/// What the windows show, so that nothing is drawn twice.
#[derive(Default)]
struct Drawn {
    dismiss: Dismiss,
    edge: Option<Edge>,
    /// When it was drawn.
    edge_at: f64,
    isle: Option<(Isle, [i32; 4])>,
    isle_at: f64,
    mark: Option<Mark>,
    tip: Option<Tip>,
}

pub struct Overlay {
    scene: Scene,
    letters: Letters,
    rx: mpsc::Receiver<Msg>,
    shared: Arc<Shared>,
    desk: Desk,
    place: Place,
    density: f32,
    drawn: Drawn,
    canvas: Bitmap,
    words: Bitmap,
    /// Where in its window the pointer points, in device pixels.
    hot: [i32; 2],
}

/// Reserve an expanding caption before its first frame. During a collapse,
/// wait for the measured height to settle so a toolbar below the island
/// doesn't move on every animation tick.
#[derive(Default)]
struct IslandHeight {
    sent: Option<u32>,
    shrinking: Option<(u32, f64)>,
}

impl IslandHeight {
    fn update(&mut self, room: f32, now: f64) -> Option<u32> {
        let height = room.max(BEAD[1]).ceil() as u32;
        if self.sent == Some(height) {
            self.shrinking = None;
            return None;
        }
        if self.sent.is_some_and(|previous| height < previous) {
            match self.shrinking {
                Some((pending, since)) if pending == height && now - since >= 0.12 => {}
                Some((pending, _)) if pending == height => return None,
                _ => {
                    self.shrinking = Some((height, now));
                    return None;
                }
            }
        }
        self.sent = Some(height);
        self.shrinking = None;
        Some(height)
    }
}

impl Overlay {
    /// Opens the windows. Has to be called, and [`Overlay::run`] too, on the main thread: macOS
    /// allows windows nowhere else.
    pub fn open(o: Options) -> Result<(Self, Handle)> {
        let desk = Desk::open(o.place, o.force, o.mark)?;
        let density = desk.density();
        let letters = Letters::new(density);
        debug!(density, font = letters.family(), "overlay ready");
        let mut look = o.look;
        look.calm |= desk.calm();
        let (tx, rx) = mpsc::channel();
        let shared = Arc::new(Shared::default());
        let handle = Handle {
            tx,
            shared: shared.clone(),
            windows: desk.windows(),
            density,
            start: [
                o.place.w as i32 / 2,
                ((desk.top() + BEAD[1] + 8.0) * density).round() as i32,
            ],
        };
        let overlay = Self {
            scene: Scene::with_density(look, density),
            letters,
            rx,
            shared,
            desk,
            place: o.place,
            density,
            drawn: Drawn::default(),
            canvas: Bitmap::default(),
            words: Bitmap::default(),
            hot: [0; 2],
        };
        Ok((overlay, handle))
    }

    /// Runs until it hears [`Msg::Quit`] or every [`Handle`] is gone. `reply` gets what the person
    /// does to the island.
    pub fn run(self, reply: impl FnMut(Reply)) -> Result<()> {
        self.run_with_height(reply, |_| {})
    }

    /// Also report changes to the space occupied below the menu bar, in points.
    pub fn run_with_height(
        mut self,
        mut reply: impl FnMut(Reply),
        mut height: impl FnMut(u32),
    ) -> Result<()> {
        let r = self.watch(&mut reply, &mut height);
        let _ = self.desk.hide(Sheet::Dismiss);
        let _ = self.desk.catch(None);
        *lock(&self.shared.way) = Way::default();
        self.shared.gone.store(true, Relaxed);
        self.shared.cleared.notify_all();
        r
    }

    fn watch(&mut self, reply: &mut dyn FnMut(Reply), height: &mut dyn FnMut(u32)) -> Result<()> {
        let mut reserved = IslandHeight::default();
        let start = Instant::now();
        let mut events = Vec::new();
        let mut over: Option<[f32; 2]> = None;
        let mut world = World {
            size: [self.place.w, self.place.h].map(|v| v as f32 / self.density),
            top: self.desk.top(),
            mic: 0.0,
            voice: 0.0,
            sounding: false,
        };
        // When the pointer moved last, and when anything else changed.
        let (mut moved, mut shone) = (f64::MIN, f64::MIN);
        let mut tip = None;
        let mut lost = false;
        loop {
            let tick = Instant::now();
            let now = (tick - start).as_secs_f64();
            // Bound the work between native input polls even if an input
            // driver is streaming pointer positions faster than we paint.
            let mut backlog = true;
            for _ in 0..128 {
                match self.rx.try_recv() {
                    Ok(Msg::Quit) | Err(TryRecvError::Disconnected) => return Ok(()),
                    Ok(m) => self.scene.tell(m),
                    Err(TryRecvError::Empty) => {
                        backlog = false;
                        break;
                    }
                }
            }
            let cursor = self
                .desk
                .pump(&mut events, !self.scene.annotations.is_empty())?;
            for e in events.drain(..) {
                match e {
                    Event::Dismiss { at, down } => {
                        if !lost && !self.scene.pressed() && !lock(&self.shared.way).aside() {
                            self.drawn
                                .dismiss
                                .input(&mut self.scene.annotations, at, down);
                        }
                    }
                    Event::Down(p) => self.scene.begin(p, &world),
                    Event::Drag(p) => self.scene.drag(p),
                    Event::Up(p) => {
                        if let Some(r) = self.scene.release(p, &world) {
                            reply(r);
                        }
                    }
                    #[cfg(windows)]
                    Event::EndDrag(p) => {
                        if let Some(r) = self.scene.end_drag(p, &world) {
                            reply(r);
                        }
                    }
                    Event::Cancel => self.scene.cancel_gesture(),
                    Event::Clear => self.scene.dismiss_annotations(),
                    Event::Over(p) => over = p,
                    Event::Lost => {
                        lost = true;
                        over = None;
                        self.scene.cancel_gesture();
                    }
                    Event::Back => {
                        lost = false;
                        self.drawn = Drawn::default();
                        self.scene.annotations.invalidate();
                    }
                }
            }
            world.mic = f32::from_bits(self.shared.mic.load(Relaxed));
            world.voice = f32::from_bits(self.shared.voice.load(Relaxed));
            world.sounding = self.shared.sounding.load(Relaxed);
            self.scene.hover(over.is_some());
            let letters = &mut self.letters;
            let shot = self.scene.step(now, &world, &mut |b, w| letters.lay(b, w));
            if let Some(points) = reserved.update(shot.picture.room[1], now) {
                height(points);
            }
            if shot.picture.tip != tip {
                (tip, moved) = (shot.picture.tip, now);
            }
            if !lost {
                self.point(&shot)?;
                // Input is updated on every tick. Keep both controls painted
                // at their current hit targets, even during expansion.
                let isle = shot.picture.isle;
                if now - shone >= FRAME - 0.002
                    || self
                        .drawn
                        .isle
                        .is_none_or(|(i, _)| i.stop != isle.stop || i.mic != isle.mic)
                {
                    let button = over.and_then(|p| self.scene.button(p, &world));
                    if self.shine(now, &shot, &world, button)? {
                        shone = now;
                    }
                }
            }
            if !lost && self.scene.annotations.dirty() {
                let size = [self.place.w, self.place.h];
                let at = self.scene.annotations.paint(
                    &mut self.canvas,
                    &mut self.letters,
                    size,
                    self.density,
                );
                if let Some(at) = at {
                    self.desk.put(Sheet::Annotations, at, &self.canvas)?;
                } else {
                    self.desk.hide(Sheet::Annotations)?;
                }
            }
            // The island window must move before installing its X11 input
            // region. Note bounds also have to be laid out before hover.
            self.catch(&shot, &world, cursor.filter(|_| !lost))?;

            if backlog {
                continue;
            }
            let nap = if now - moved.max(shone) < 0.5 { 8 } else { 16 };
            self.desk
                .wait(Duration::from_millis(nap).saturating_sub(tick.elapsed()));
        }
    }

    /// Input windows in the way step aside before a model click.
    fn catch(&mut self, s: &Shot, world: &World, cursor: Option<[i32; 2]>) -> Result<()> {
        let stop = s.picture.isle.stop.is_some();
        let area = s.clickable.then(|| self.scene.isle(world)).filter(|&r| {
            lock(&self.shared.way).allows(crate::window::cover(r, self.density), stop)
        });
        let mut caught = self.desk.catch(area)?;
        let mut way = lock(&self.shared.way);
        // The model may have asked in between.
        if caught.is_some_and(|r| !way.allows(r, stop)) {
            caught = self.desk.catch(None)?;
        }
        if caught.is_none() {
            self.scene.cancel_gesture();
        }
        way.pressed = self.scene.pressed();
        way.caught = caught;
        let question =
            s.picture.isle.words > 0.0 && matches!(self.scene.body(), Body::Question { .. });
        let cursor = cursor.filter(|_| way.can_dismiss(question));
        if self.drawn.dismiss.update(
            &self.scene.annotations,
            cursor,
            [self.place.w, self.place.h],
            self.density,
            caught.unwrap_or_default(),
        ) {
            // Reserve the input region before mapping it. Keep it reserved
            // until the OS acknowledges hiding it, without locking across
            // the window-server round trip.
            way.dismiss = true;
            drop(way);
            if let Some(button) = self.drawn.dismiss.shown {
                button.paint(&mut self.canvas, self.density);
                self.desk.put(Sheet::Dismiss, button.at, &self.canvas)?;
            } else {
                self.desk.hide(Sheet::Dismiss)?;
            }
            way = lock(&self.shared.way);
        }
        way.dismiss = self.drawn.dismiss.shown.is_some();
        self.shared.cleared.notify_all();
        Ok(())
    }

    /// Moves the pointer, and draws it again if it looks different.
    fn point(&mut self, s: &Shot) -> Result<()> {
        match s.picture.tip {
            Some(t) => {
                let look = Tip { at: [0.0; 2], ..t };
                let new = self.drawn.tip != Some(look);
                if new {
                    self.hot = paint::tip(&mut self.canvas, self.density, &t);
                    self.drawn.tip = Some(look);
                }
                // Whole pixels, so that the picture stays the same while its window moves.
                let at = [0, 1].map(|i| (t.at[i] * self.density).round() as i32 - self.hot[i]);
                if new {
                    self.desk.put(Sheet::Tip, at, &self.canvas)?;
                } else {
                    self.desk.slide(Sheet::Tip, at)?;
                }
            }
            None => {
                self.drawn.tip = None;
                self.desk.hide(Sheet::Tip)?;
            }
        }
        Ok(())
    }

    /// Draws whatever else changed. Returns whether anything did.
    fn shine(&mut self, now: f64, s: &Shot, world: &World, button: Option<bool>) -> Result<bool> {
        let p = &s.picture;
        let mut news = false;

        if self.drawn.edge != Some(p.edge) {
            news = true;
            if now - self.drawn.edge_at >= SLOW - 0.004 {
                (self.drawn.edge, self.drawn.edge_at) = (Some(p.edge), now);
                let size = [self.place.w, self.place.h];
                for (i, sheet) in SIDES.into_iter().enumerate() {
                    if p.edge.dark() {
                        self.desk.hide(sheet)?;
                        continue;
                    }
                    let [x, y, ..] = border::sheet(i, size, self.density);
                    p.edge.paint(&mut self.canvas, i, size, self.density);
                    self.desk.put(sheet, [x, y], &self.canvas)?;
                }
            }
        }

        let sheet = self.around(p.room, &p.isle);
        let words = self.letters.paint(&mut self.words, button);
        // Between two pictures of its lights, the island is drawn only if it moves, too.
        let light = self.drawn.isle.is_some_and(|(was, at)| {
            let orb = Orb {
                time: was.orb.time,
                ..p.isle.orb
            };
            let voice = was.voice;
            at == sheet
                && was
                    == Isle {
                        orb,
                        voice,
                        ..p.isle
                    }
        });
        let due = !light || now - self.drawn.isle_at >= SLOW - 0.004;
        if words || due && self.drawn.isle != Some((p.isle, sheet)) {
            news = true;
            (self.drawn.isle, self.drawn.isle_at) = (Some((p.isle, sheet)), now);
            let [x, y, w, h] = sheet;
            let at = self.scene.page_pixels(world);
            paint::isle(
                &mut self.canvas,
                self.density,
                [x, y],
                [w as u32, h as u32],
                &p.isle,
                (&self.words, at),
                &self.letters.stop_label,
            );
            self.desk.put(Sheet::Isle, [x, y], &self.canvas)?;
        }

        if self.drawn.mark != p.mark {
            news = true;
            self.drawn.mark = p.mark;
            match &p.mark {
                Some(m) => {
                    paint::mark(&mut self.canvas, self.density, m);
                    let half = self.canvas.w as i32 / 2;
                    let at = m.at.map(|v| (v * self.density).round() as i32 - half);
                    self.desk.put(Sheet::Mark, at, &self.canvas)?;
                }
                None => self.desk.hide(Sheet::Mark)?,
            }
        }
        Ok(news)
    }

    /// A window in which the island has `room` to grow: x, y, width, height in device pixels. Its
    /// size changes in steps around its current center.
    fn around(&self, room: [f32; 2], isle: &Isle) -> [i32; 4] {
        let [w, h] = room.map(|v| ((v + 4.0) * self.density).ceil() as i32);
        let half = (w / 2 + 16) / 16 * 16;
        let y = ((isle.y - 2.0) * self.density).floor() as i32;
        let mid = ((isle.x + isle.w / 2.0) * self.density).round() as i32;
        [mid - half, y, 2 * half, (h + 15) / 8 * 8]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn captions_grow_immediately_and_collapse_once_after_settling() {
        let mut h = IslandHeight::default();
        assert_eq!(h.update(BEAD[1], 0.), Some(BEAD[1] as u32));
        assert_eq!(h.update(45.4, 0.1), Some(46));
        assert_eq!(h.update(46., 0.2), None);
        assert_eq!(h.update(48., 0.3), Some(48));
        for (t, size) in [(0.4, 42.), (0.45, 33.), (0.50, 26.), (0.55, 26.)] {
            assert_eq!(h.update(size, t), None);
        }
        assert_eq!(h.update(48., 0.59), None);
        assert_eq!(h.update(26., 0.62), None);
        assert_eq!(h.update(26., 0.80), Some(26));
        assert_eq!(h.update(26., 1.), None);
    }

    #[test]
    fn only_an_unchanged_stop_region_outside_all_model_clicks_can_stay() {
        let area = [100, 20, 300, 60];
        let mut way = Way {
            caught: Some(area),
            ..Way::default()
        };
        way.reserve([600, 400]);
        way.reserve([420, 40]);
        assert!(way.allows(area, true));
        assert!(!way.allows(area, false));
        assert!(!way.allows([100, 20, 340, 60], true));
        way.reserve([400, 40]); // within the native rounding margin
        way.reserve([600, 400]);
        assert!(!way.allows(area, true));
        way.until = None;
        way.pressed = true;
        way.reserve([600, 400]);
        assert!(
            !way.allows(area, true),
            "a grab may extend outside the island"
        );
    }

    #[test]
    fn a_model_click_requires_the_native_button_to_be_gone() {
        let handle = Handle {
            tx: mpsc::channel().0,
            shared: Arc::new(Shared::default()),
            windows: vec![],
            density: 1.0,
            start: [0; 2],
        };
        lock(&handle.shared.way).dismiss = true;
        // No desk is pumping. Even away from the island an implicit
        // button grab must time out safely, never swallow model input.
        assert!(!handle.make_way([600, 400]));
        lock(&handle.shared.way).dismiss = false;
        assert!(handle.make_way([600, 400]));
        handle.passed();
        assert!(lock(&handle.shared.way).aside());
    }

    #[test]
    fn a_held_stop_has_priority_over_a_model_click_even_elsewhere() {
        let handle = Handle {
            tx: mpsc::channel().0,
            shared: Arc::new(Shared::default()),
            windows: vec![],
            density: 1.0,
            start: [0; 2],
        };
        let area = [100, 20, 300, 60];
        {
            let mut way = lock(&handle.shared.way);
            way.pressed = true;
            way.caught = Some(area);
        }
        assert!(!handle.make_way([600, 400]));
        {
            let mut way = lock(&handle.shared.way);
            assert!(!way.aside());
            assert!(way.allows(area, true));
            way.pressed = false;
        }
        assert!(handle.make_way([600, 400]));
        assert!(lock(&handle.shared.way).allows(area, true));
        handle.passed();
    }

    #[test]
    fn dismissal_defers_to_approvals_dragging_and_model_input() {
        let mut way = Way::default();
        assert!(!way.can_dismiss(false));
        way.caught = Some([300, 10, 200, 60]);
        assert!(way.can_dismiss(false));
        assert!(!way.can_dismiss(true));
        way.pressed = true;
        assert!(!way.can_dismiss(false));
        way.pressed = false;
        way.until = Some(Instant::now() + AWAY);
        assert!(!way.can_dismiss(false));
        way.until = Some(Instant::now());
        assert!(way.can_dismiss(false));
    }
}
