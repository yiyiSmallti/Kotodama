//! The overlay at work: it hears from the client and keeps the windows drawn.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use std::sync::mpsc::{self, TryRecvError};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use anyhow::Result;
use tracing::debug;

use crate::border::{self, Edge};
use crate::letters::Letters;
use crate::paint::{self, Bitmap};
use crate::scene::{Isle, Look, Mark, Msg, Orb, Reply, Scene, Shot, Tip, World, BEAD};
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
    /// The model is about to click; the island steps aside until then.
    until: Option<Instant>,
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

    /// The model is about to press a mouse button at `at` (device pixels of the monitor): lets it
    /// through to what is under the island. Returns false if the island would not step aside.
    /// After the click, [`Handle::passed`] has to be called.
    pub fn make_way(&self, at: [i32; 2]) -> bool {
        let end = Instant::now() + ASIDE;
        let mut way = lock(&self.shared.way);
        way.until = Some(Instant::now() + AWAY);
        loop {
            let hit = way.caught.is_some_and(|[x, y, w, h]| {
                (x - 2..x + w + 2).contains(&at[0]) && (y - 2..y + h + 2).contains(&at[1])
            });
            if !hit || self.shared.gone.load(Relaxed) {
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
            scene: Scene::new(look),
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
    pub fn run(mut self, mut reply: impl FnMut(Reply)) -> Result<()> {
        let r = self.watch(&mut reply);
        self.shared.gone.store(true, Relaxed);
        lock(&self.shared.way).caught = None;
        self.shared.cleared.notify_all();
        let _ = self.desk.catch(None);
        r
    }

    fn watch(&mut self, reply: &mut dyn FnMut(Reply)) -> Result<()> {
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
            loop {
                match self.rx.try_recv() {
                    Ok(Msg::Quit) | Err(TryRecvError::Disconnected) => return Ok(()),
                    Ok(m) => self.scene.tell(m),
                    Err(TryRecvError::Empty) => break,
                }
            }
            self.desk.pump(&mut events)?;
            for e in events.drain(..) {
                match e {
                    Event::Click(p) => {
                        over = Some(p);
                        if let Some(r) = self.scene.click(p, &world) {
                            reply(r);
                        }
                    }
                    Event::Over(p) => over = p,
                    Event::Lost => lost = true,
                    Event::Back => {
                        lost = false;
                        self.drawn = Drawn::default();
                    }
                }
            }
            world.mic = f32::from_bits(self.shared.mic.load(Relaxed));
            world.voice = f32::from_bits(self.shared.voice.load(Relaxed));
            world.sounding = self.shared.sounding.load(Relaxed);
            self.scene.hover(over.is_some());
            let letters = &mut self.letters;
            let shot = self.scene.step(now, &world, &mut |b, w| letters.lay(b, w));
            if shot.picture.tip != tip {
                (tip, moved) = (shot.picture.tip, now);
            }
            self.catch(&shot, &world)?;
            if !lost {
                self.point(&shot)?;
                if now - shone >= FRAME - 0.002 {
                    let button = over.and_then(|p| self.scene.button(p, &world));
                    if self.shine(now, &shot, &world, button)? {
                        shone = now;
                    }
                }
            }

            let nap = if now - moved.max(shone) < 0.5 { 8 } else { 16 };
            self.desk
                .wait(Duration::from_millis(nap).saturating_sub(tick.elapsed()));
        }
    }

    /// Lets the island take clicks, unless the model is about to make one.
    fn catch(&mut self, s: &Shot, world: &World) -> Result<()> {
        let aside = lock(&self.shared.way)
            .until
            .is_some_and(|t| t > Instant::now());
        let area = (s.clickable && !aside).then(|| self.scene.isle(world));
        let mut caught = self.desk.catch(area)?;
        let mut way = lock(&self.shared.way);
        // The model may have asked in between.
        if caught.is_some() && way.until.is_some_and(|t| t > Instant::now()) {
            caught = self.desk.catch(None)?;
        }
        way.caught = caught;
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

        let sheet = self.around(p.room, world.top);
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
            let at = self
                .scene
                .page_at(world)
                .map(|v| (v * self.density).round() as i32);
            paint::isle(
                &mut self.canvas,
                self.density,
                [x, y],
                [w as u32, h as u32],
                &p.isle,
                &self.words,
                at,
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
    /// size changes in steps, and round the middle of the screen.
    fn around(&self, room: [f32; 2], top: f32) -> [i32; 4] {
        let [w, h] = room.map(|v| ((v + 4.0) * self.density).ceil() as i32);
        let half = (w / 2 + 16) / 16 * 16;
        let y = ((top - 2.0) * self.density).floor() as i32;
        [
            self.place.w as i32 / 2 - half,
            y,
            2 * half,
            (h + 15) / 8 * 8,
        ]
    }
}
