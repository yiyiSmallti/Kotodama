//! Where there are no levels of windows, ours have to come up again above others that want to be on
//! top, too.

use std::time::{Duration, Instant};

pub struct Raises {
    last: Instant,
    /// How often they did, less with time.
    lately: f32,
}

impl Default for Raises {
    fn default() -> Self {
        Self {
            last: Instant::now(),
            lately: 0.0,
        }
    }
}

impl Raises {
    /// Whether they may do so now. They give way for a while to one that insists on it, such as a
    /// screen lock.
    pub fn may(&mut self) -> bool {
        let since = self.last.elapsed();
        self.lately = (self.lately - since.as_secs_f32() / 2.0).max(0.0);
        if self.lately > 6.0 {
            if since < Duration::from_secs(20) {
                return false;
            }
            self.lately = 0.0;
        }
        self.lately += 1.0;
        self.last = Instant::now();
        true
    }
}
