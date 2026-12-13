//! Per-path anti-replay window on `path_seq` (BRIEF section 4, "Safety").

use tresse_proto::seq;

/// Width of the window, in packets.
pub const WINDOW: u32 = 128;

/// Sliding window over the highest sequence number seen.
#[derive(Debug, Clone, Default)]
pub struct ReplayWindow {
    highest: u32,
    /// Bit `i` set: `highest - i` was seen. Bit 0 is `highest` itself.
    bitmap: u128,
    started: bool,
}

/// Outcome of a check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Seen {
    /// First time: accepted. `gap` counts numbers skipped above the previous highest.
    Fresh { gap: u32 },
    /// First time, but below the highest (reordered).
    Late,
    /// Already seen, or too old to tell: drop.
    Replay,
}

impl ReplayWindow {
    /// Check `n` and record it if fresh. Call only after the MAC is verified.
    pub fn check(&mut self, n: u32) -> Seen {
        if !self.started {
            self.started = true;
            self.highest = n;
            self.bitmap = 1;
            return Seen::Fresh { gap: 0 };
        }
        let d = seq::diff(n, self.highest);
        if d > 0 {
            let shift = d as u32;
            self.bitmap = if shift >= WINDOW {
                0
            } else {
                self.bitmap << shift
            };
            self.bitmap |= 1;
            self.highest = n;
            return Seen::Fresh { gap: shift - 1 };
        }
        let back = d.unsigned_abs();
        if back >= WINDOW {
            return Seen::Replay;
        }
        let bit = 1u128 << back;
        if self.bitmap & bit != 0 {
            return Seen::Replay;
        }
        self.bitmap |= bit;
        Seen::Late
    }

    /// Highest number seen.
    pub fn highest(&self) -> Option<u32> {
        self.started.then_some(self.highest)
    }

    /// Bit `i` set: `highest - 1 - i` was seen (the layout of `PATH_STATUS.loss_mask`).
    pub fn loss_mask(&self) -> u64 {
        (self.bitmap >> 1) as u64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duplicates_and_old_packets_are_replays() {
        let mut w = ReplayWindow::default();
        assert_eq!(w.check(10), Seen::Fresh { gap: 0 });
        assert_eq!(w.check(10), Seen::Replay);
        assert_eq!(w.check(13), Seen::Fresh { gap: 2 });
        assert_eq!(w.check(11), Seen::Late);
        assert_eq!(w.check(11), Seen::Replay);
        assert_eq!(w.check(13 + WINDOW), Seen::Fresh { gap: WINDOW - 1 });
        assert_eq!(w.check(13), Seen::Replay);
    }

    #[test]
    fn wraps_around() {
        let mut w = ReplayWindow::default();
        w.check(u32::MAX - 1);
        assert_eq!(w.check(1), Seen::Fresh { gap: 2 });
        assert_eq!(w.check(u32::MAX), Seen::Late);
        assert_eq!(w.check(u32::MAX - 1), Seen::Replay);
    }

    #[test]
    fn loss_mask_layout() {
        let mut w = ReplayWindow::default();
        for n in [1, 2, 4, 5] {
            w.check(n);
        }
        // highest 5; 4 seen (bit 0), 3 missing (bit 1), 2 seen (bit 2), 1 seen (bit 3).
        assert_eq!(w.loss_mask() & 0b1111, 0b1101);
    }
}
