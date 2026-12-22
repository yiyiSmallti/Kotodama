//! Keys by their number.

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

    pub fn has(&self, key: u16) -> bool {
        self.0[usize::from(key) / 64 % 4] >> (key % 64) & 1 != 0
    }

    pub fn iter(self) -> impl Iterator<Item = u16> {
        (0..256).filter(move |key| self.has(*key))
    }

    pub fn is_empty(&self) -> bool {
        self.0 == [0; 4]
    }

    pub fn or(self, o: Self) -> Self {
        Self(std::array::from_fn(|i| self.0[i] | o.0[i]))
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
    }
}
