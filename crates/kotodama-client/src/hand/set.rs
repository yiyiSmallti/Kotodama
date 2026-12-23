//! Keys by their number.

use std::time::{Duration, Instant};

/// Keys, one bit for each.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct Set([u64; 4]);

impl Set {
    pub fn put(&mut self, key: u16, on: bool) {
        let (i, bit) = (usize::from(key) / 64 % 4, 1 << (key % 64));
        match on {
            true => self.0[i] |= bit,
            false => self.0[i] &= !bit,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.0 == [0; 4]
    }

    pub fn or(self, o: Self) -> Self {
        Self(std::array::from_fn(|i| self.0[i] | o.0[i]))
    }

    pub fn and(self, o: Self) -> Self {
        Self(std::array::from_fn(|i| self.0[i] & o.0[i]))
    }

    /// Without these.
    pub fn but(self, o: Self) -> Self {
        Self(std::array::from_fn(|i| self.0[i] & !o.0[i]))
    }
}

/// An X server knows most of this itself.
#[cfg(any(test, not(target_os = "linux")))]
impl Set {
    pub fn has(&self, key: u16) -> bool {
        self.0[usize::from(key) / 64 % 4] >> (key % 64) & 1 != 0
    }

    pub fn iter(self) -> impl Iterator<Item = u16> {
        (0..256).filter(move |key| self.has(*key))
    }
}

impl FromIterator<u16> for Set {
    fn from_iter<T: IntoIterator<Item = u16>>(all: T) -> Self {
        let mut s = Self::default();
        all.into_iter().for_each(|key| s.put(key, true));
        s
    }
}

/// Hardly anybody holds a key for so long. It is stuck, as happens with remote desktops and the
/// like.
const STUCK: Duration = Duration::from_secs(5);
/// Between two looks that are further apart, much may have happened.
const NEAR: Duration = Duration::from_millis(250);

/// What somebody holds.
pub struct Held {
    /// These have been down since then.
    keys: Set,
    since: Instant,
    looked: Instant,
    stuck: Set,
}

impl Held {
    pub fn new(now: Instant) -> Self {
        Self {
            keys: Set::default(),
            since: now,
            looked: now,
            stuck: Set::default(),
        }
    }

    /// Whether they hold any, if these are down now.
    pub fn any(&mut self, down: Set, now: Instant) -> bool {
        self.stuck = self.stuck.and(down);
        let down = down.but(self.stuck);
        let still = self.keys.and(down);
        if still.is_empty() || now - self.looked > NEAR {
            (self.keys, self.since) = (down, now);
        } else {
            self.keys = still;
            if now - self.since > STUCK {
                self.stuck = self.stuck.or(still);
            }
        }
        self.looked = now;
        !down.but(self.stuck).is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sets() {
        let mut s = Set::default();
        for key in [0, 63, 64, 255] {
            s.put(key, true);
        }
        s.put(63, false);
        assert_eq!(s.iter().collect::<Vec<_>>(), [0, 64, 255]);
        assert!(!s.is_empty() && Set::default().is_empty());
        let (a, b) = (Set::from_iter([1, 200]), Set::from_iter([200, 3]));
        assert!(a.and(b) == Set::from_iter([200]) && a.but(b) == Set::from_iter([1]));
    }

    #[test]
    fn stuck() {
        let start = Instant::now();
        let mut held = Held::new(start);
        // Looks at it every tenth of a second.
        let mut during = |from: u32, to: u32, keys: &dyn Fn(u32) -> Vec<u16>| {
            let at = |i| start + Duration::from_millis(100) * i;
            (from..to)
                .map(|i| held.any(Set::from_iter(keys(i)), at(i)))
                .collect::<Vec<_>>()
        };
        // Somebody writes: there is always one down, but not the same.
        let all = during(0, 200, &|i| vec![i as u16 / 3 % 7, (i as u16 + 1) / 3 % 7]);
        assert!(all.iter().all(|any| *any));
        assert!(!during(200, 201, &|_| vec![])[0]);
        let all = during(201, 400, &|_| vec![9]);
        assert!(all[..50].iter().all(|any| *any) && !all[60..].iter().any(|any| *any));
        // Others count, and it does again, once it has been up.
        assert_eq!(during(400, 402, &|i| vec![9, i as u16 % 2]), [true; 2]);
        assert_eq!(during(402, 404, &|_| vec![9]), [false; 2]);
        during(404, 405, &|_| vec![]);
        assert!(during(405, 406, &|_| vec![9])[0]);
        // It need not have been down all the time.
        assert!(during(900, 901, &|_| vec![9])[0]);
    }
}
