//! Receiver-side deduplication over `global_seq`: duplicated copies and
//! reinjected packets are delivered once (BRIEF section 4).

use tresse_proto::seq::diff;

/// Sliding window of `64 × W` packet numbers.
#[derive(Debug, Clone)]
pub struct Dedup<const W: usize = 64> {
    highest: u32,
    /// Bit `i` of the window: `highest - i` was delivered.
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

    fn bit(&self, back: u32) -> bool {
        let (w, b) = ((back / 64) as usize, back % 64);
        self.words.get(w).is_some_and(|x| x & (1 << b) != 0)
    }

    fn set(&mut self, back: u32) {
        let (w, b) = ((back / 64) as usize, back % 64);
        if let Some(x) = self.words.get_mut(w) {
            *x |= 1 << b;
        }
    }

    fn shift(&mut self, by: u32) {
        if by >= Self::BITS {
            self.words = [0; W];
            return;
        }
        let (words, bits) = ((by / 64) as usize, by % 64);
        if words > 0 {
            self.words.copy_within(..W - words, words);
            for x in self.words.iter_mut().take(words) {
                *x = 0;
            }
        }
        if bits > 0 {
            let mut carry = 0u64;
            for x in self.words.iter_mut() {
                let next = *x >> (64 - bits);
                *x = (*x << bits) | carry;
                carry = next;
            }
        }
    }

    /// Whether `n` is new; records it. Numbers older than the window are
    /// treated as duplicates.
    pub fn first_time(&mut self, n: u32) -> bool {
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
}
