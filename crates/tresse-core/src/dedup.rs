//! Receiver-side deduplication over `global_seq`: duplicated copies and
//! reinjected packets are delivered once (BRIEF section 4).

use tresse_proto::seq::diff;

/// Sliding window of `64 × W` packet numbers, kept as a ring: bit
/// `n % (64 × W)` stands for `n`. Advancing clears only the bits of the
/// numbers skipped, a word at a time, so the common step of one costs O(1).
/// This is the anti-replay window of RFC 6479 (IPsec, without bit shifting).
#[derive(Debug, Clone)]
pub struct Dedup<const W: usize = 64> {
    highest: u32,
    words: [u64; W],
    started: bool,
}

impl<const W: usize> Default for Dedup<W> {
    fn default() -> Self {
        Self {
            highest: 0,
            words: [0; W],
            started: false,
        }
    }
}

impl<const W: usize> Dedup<W> {
    const BITS: u32 = (64 * W) as u32;

    fn slot(n: u32) -> (usize, u32) {
        let i = n % Self::BITS;
        ((i / 64) as usize, i % 64)
    }

    fn bit(&self, n: u32) -> bool {
        let (w, b) = Self::slot(n);
        self.words.get(w).is_some_and(|x| x & (1 << b) != 0)
    }

    fn set(&mut self, n: u32) {
        let (w, b) = Self::slot(n);
        if let Some(x) = self.words.get_mut(w) {
            *x |= 1 << b;
        }
    }

    /// Clears the bits of the `count` numbers after `from`.
    fn clear_after(&mut self, from: u32, count: u32) {
        if count >= Self::BITS {
            self.words = [0; W];
            return;
        }
        let mut n = from.wrapping_add(1);
        let mut left = count;
        while left > 0 {
            let (w, b) = Self::slot(n);
            let span = (64 - b).min(left);
            let mask = if span == 64 {
                u64::MAX
            } else {
                ((1u64 << span) - 1) << b
            };
            if let Some(x) = self.words.get_mut(w) {
                *x &= !mask;
            }
            n = n.wrapping_add(span);
            left -= span;
        }
    }

    /// Whether `n` is new; records it. Numbers older than the window are
    /// treated as duplicates.
    pub fn first_time(&mut self, n: u32) -> bool {
        if !self.started {
            self.started = true;
            self.highest = n;
            self.words = [0; W];
            self.set(n);
            return true;
        }
        let d = diff(n, self.highest);
        if d > 0 {
            self.clear_after(self.highest, d as u32);
            self.highest = n;
            self.set(n);
            return true;
        }
        if d.unsigned_abs() >= Self::BITS || self.bit(n) {
            return false;
        }
        self.set(n);
        true
    }

    /// Whether `n` was recorded, or is older than the window: what
    /// [`Dedup::first_time`] would refuse, without recording anything.
    pub fn seen(&self, n: u32) -> bool {
        if !self.started {
            return false;
        }
        let d = diff(n, self.highest);
        d <= 0 && (d.unsigned_abs() >= Self::BITS || self.bit(n))
    }

    /// Highest number delivered, if any.
    pub fn highest(&self) -> Option<u32> {
        self.started.then_some(self.highest)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delivers_each_number_once() {
        let mut d: Dedup<2> = Dedup::default();
        assert!(d.first_time(10));
        assert!(!d.first_time(10));
        assert!(d.first_time(200));
        assert!(d.first_time(100));
        assert!(!d.first_time(100));
        assert!(!d.first_time(10), "older than the 128-packet window");
        assert!(d.first_time(201));
        assert!(!d.first_time(200));
    }

    #[test]
    fn wraps() {
        let mut d: Dedup<1> = Dedup::default();
        assert!(d.first_time(u32::MAX));
        assert!(d.first_time(3));
        assert!(!d.first_time(u32::MAX));
        assert!(d.first_time(1));
    }

    /// The previous implementation, which shifted the whole window.
    struct Shifting<const W: usize> {
        highest: u32,
        words: [u64; W],
        started: bool,
    }

    impl<const W: usize> Shifting<W> {
        const BITS: u32 = (64 * W) as u32;
        fn bit(&self, back: u32) -> bool {
            self.words[(back / 64) as usize] & (1 << (back % 64)) != 0
        }
        fn set(&mut self, back: u32) {
            self.words[(back / 64) as usize] |= 1 << (back % 64);
        }
        fn shift(&mut self, by: u32) {
            for _ in 0..by.min(Self::BITS) {
                let mut carry = 0u64;
                for x in self.words.iter_mut() {
                    let next = *x >> 63;
                    *x = (*x << 1) | carry;
                    carry = next;
                }
            }
        }
        fn first_time(&mut self, n: u32) -> bool {
            if !self.started {
                self.started = true;
                self.highest = n;
                self.set(0);
                return true;
            }
            let d = diff(n, self.highest);
            if d > 0 {
                self.shift(d as u32);
                self.highest = n;
                self.set(0);
                return true;
            }
            let back = d.unsigned_abs();
            if back >= Self::BITS || self.bit(back) {
                return false;
            }
            self.set(back);
            true
        }
    }

    #[test]
    fn matches_the_shifting_window() {
        let mut ring: Dedup<2> = Dedup::default();
        let mut model = Shifting::<2> {
            highest: 0,
            words: [0; 2],
            started: false,
        };
        let mut x: u32 = 0x2545_f491;
        let mut base: u32 = u32::MAX - 5000;
        for _ in 0..50_000 {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            let n = match x % 10 {
                0 => base.wrapping_add(x % 300),
                1..=3 => base.wrapping_sub(x % 140),
                _ => base.wrapping_add(1),
            };
            if diff(n, base) > 0 {
                base = n;
            }
            assert_eq!(ring.first_time(n), model.first_time(n), "n = {n}");
        }
    }
}
