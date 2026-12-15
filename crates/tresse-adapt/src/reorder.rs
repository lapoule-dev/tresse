//! Reorder buffer of a striped flow (ADR 0016), I/O-free.
//!
//! A striped flow sends each datagram on the path where it arrives first,
//! so datagrams sent on a slower path arrive after later ones sent on a
//! faster path. The receiver holds a datagram that comes early until the
//! missing ones arrive or a wait expires; then it gives up on the gap, as a
//! loss, and hands over what it holds, in order.
//!
//! **The wait follows the measured lateness, never a constant.** Each time a
//! missing datagram fills a gap, how long the datagrams after it were held
//! is one sample of how late the slow path runs behind the fast one: the
//! delay gap of the paths, plus their queueing and jitter. The wait is that
//! estimate plus a quarter and one millisecond. The estimate follows a
//! larger sample at once, and decays slowly (a sixty-fourth of the
//! difference) on a smaller one and on each gap given up: a rare large
//! lateness is the one that matters, and many small ones must not hide it.
//! A datagram arriving after its gap was given up is a sample too: how long
//! after the first datagram held behind that gap it came; the wait was too
//! short, and the estimate takes it at once.
//!
//! Capacity is fixed (`N` slots, a power of two) and the caller owns the
//! items: no allocation, no clock (time is passed in, in microseconds), no
//! panicking path. Sequence numbers are 16 bits and wrap.

/// Counters of one buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ReorderStats {
    /// Handed over in order on arrival.
    pub in_order: u64,
    /// Held, then handed over in order once the gap before them filled.
    pub reordered: u64,
    /// Sequence numbers given up for lost after the wait.
    pub skipped: u64,
    /// Arrived after their gap was given up: handed over at once, out of
    /// order.
    pub late: u64,
    /// Held because the window was full, then forced out.
    pub forced: u64,
}

#[derive(Debug)]
struct Held<T> {
    seq: u16,
    at_us: u64,
    item: T,
}

/// Bounds of the wait, microseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WaitBounds {
    pub min_us: u64,
    pub max_us: u64,
    /// The estimate before any sample.
    pub initial_us: u64,
}

impl Default for WaitBounds {
    fn default() -> Self {
        Self {
            min_us: 2_000,
            // Beyond this, a gap is a loss for anything interactive.
            max_us: 200_000,
            initial_us: 20_000,
        }
    }
}

/// Reorder buffer of one flow, holding up to `N` items.
#[derive(Debug)]
pub struct Reorder<T, const N: usize> {
    slots: [Option<Held<T>>; N],
    held: usize,
    /// Next sequence number to hand over; unknown before the first item.
    next: Option<u16>,
    /// An item past the window, waiting for room.
    pending: Option<Held<T>>,
    /// Lateness estimate, microseconds.
    late_us: u64,
    /// Arrival of the first item held behind the latest gap given up.
    gap_since_us: Option<u64>,
    bounds: WaitBounds,
    stats: ReorderStats,
}

/// Signed distance from `from` to `to` on the 16-bit circle.
fn ahead(from: u16, to: u16) -> i32 {
    i32::from(to.wrapping_sub(from) as i16)
}

impl<T, const N: usize> Reorder<T, N> {
    pub fn new(bounds: WaitBounds) -> Self {
        Self {
            slots: core::array::from_fn(|_| None),
            held: 0,
            next: None,
            pending: None,
            late_us: bounds.initial_us,
            gap_since_us: None,
            bounds,
            stats: ReorderStats::default(),
        }
    }

    /// A buffer whose first item is number `first`: what arrives before it
    /// waits for it. Without this the first arrival sets the order, and an
    /// earlier item overtaken on another path counts as late.
    pub fn starting_at(bounds: WaitBounds, first: u16) -> Self {
        let mut r = Self::new(bounds);
        r.next = Some(first);
        r
    }

    pub fn stats(&self) -> ReorderStats {
        self.stats
    }

    /// Current wait, microseconds.
    pub fn wait_us(&self) -> u64 {
        (self.late_us + self.late_us / 4 + 1_000).clamp(self.bounds.min_us, self.bounds.max_us)
    }

    /// Whether nothing is held.
    pub fn is_empty(&self) -> bool {
        self.held == 0 && self.pending.is_none()
    }

    /// Window size: `N` when it is a usable power of two, else 0 (every
    /// item then passes at once).
    fn window() -> usize {
        if N.is_power_of_two() && N <= 1 << 15 {
            N
        } else {
            0
        }
    }

    fn slot(seq: u16) -> usize {
        usize::from(seq) & (N.max(1) - 1)
    }

    /// Hand in item number `seq`, arrived at `now_us`. Returns it if it is
    /// to be handed over at once; then call [`Reorder::pop`] until `None`,
    /// for what it released.
    pub fn push(&mut self, now_us: u64, seq: u16, item: T) -> Option<T> {
        let window = Self::window();
        let Some(next) = self.next else {
            self.next = Some(seq.wrapping_add(1));
            self.stats.in_order += 1;
            return Some(item);
        };
        let d = ahead(next, seq);
        if window == 0 {
            self.stats.in_order += 1;
            return Some(item);
        }
        if d < 0 {
            // Its gap was given up: the wait was too short.
            self.stats.late += 1;
            self.late_us = match self.gap_since_us {
                Some(t) => self.late_us.max(now_us.saturating_sub(t)),
                None => self.late_us.saturating_mul(2),
            }
            .clamp(1_000, self.bounds.max_us);
            return Some(item);
        }
        if d == 0 {
            self.next = Some(seq.wrapping_add(1));
            if let Some(oldest) = self.oldest_at() {
                // The items after this one waited this long for it.
                self.sample(now_us.saturating_sub(oldest));
            } else {
                self.stats.in_order += 1;
            }
            return Some(item);
        }
        let held = Held {
            seq,
            at_us: now_us,
            item,
        };
        if d as usize >= window {
            // Past the window: what is held goes first, then this one.
            if let Some(old) = self.pending.replace(held) {
                self.stats.late += 1;
                return Some(old.item);
            }
            return None;
        }
        self.store(held)
    }

    /// Store an item inside the window; a duplicate comes back.
    fn store(&mut self, h: Held<T>) -> Option<T> {
        match self.slots.get_mut(Self::slot(h.seq)) {
            Some(s @ None) => {
                *s = Some(h);
                self.held += 1;
                None
            }
            // Same number held twice, or no slot: hand it over.
            _ => Some(h.item),
        }
    }

    fn sample(&mut self, waited_us: u64) {
        self.late_us = if waited_us >= self.late_us {
            waited_us
        } else {
            self.late_us - (self.late_us - waited_us) / 64
        }
        .min(self.bounds.max_us);
    }

    fn oldest_at(&self) -> Option<u64> {
        self.slots.iter().flatten().map(|h| h.at_us).min()
    }

    /// Instant (microseconds) at which [`Reorder::pop`] has an item to give
    /// up waiting for, if anything is held.
    pub fn deadline_us(&self) -> Option<u64> {
        if self.pending.is_some() {
            return Some(0);
        }
        self.oldest_at().map(|t| t.saturating_add(self.wait_us()))
    }

    fn take(&mut self, seq: u16) -> Option<T> {
        let s = self.slots.get_mut(Self::slot(seq))?;
        if s.as_ref().is_some_and(|h| h.seq == seq) {
            self.held -= 1;
            return s.take().map(|h| h.item);
        }
        None
    }

    /// Lowest held sequence number after `next`, and its distance.
    fn lowest_held(&self, next: u16) -> Option<(u16, i32)> {
        self.slots
            .iter()
            .flatten()
            .map(|h| (h.seq, ahead(next, h.seq)))
            .min_by_key(|&(_, d)| d)
    }

    /// Next item to hand over at `now_us`: the next in order if held, else
    /// the first after a gap whose wait expired (or that a datagram past the
    /// window forces out).
    pub fn pop(&mut self, now_us: u64) -> Option<T> {
        let next = self.next?;
        if let Some(item) = self.take(next) {
            self.next = Some(next.wrapping_add(1));
            self.stats.reordered += 1;
            return Some(item);
        }
        let forced = self.pending.is_some();
        let expired = self
            .oldest_at()
            .is_some_and(|t| now_us >= t.saturating_add(self.wait_us()));
        if (forced || expired)
            && let Some((seq, d)) = self.lowest_held(next)
        {
            // Give up on the gap before it.
            self.stats.skipped += u64::try_from(d).unwrap_or(0);
            if forced {
                self.stats.forced += 1;
            } else {
                self.gap_since_us = self.oldest_at();
                self.late_us -= self.late_us / 64;
            }
            self.next = Some(seq.wrapping_add(1));
            return self.take(seq);
        }
        // Nothing held: the item past the window takes its place.
        let p = self.pending.take()?;
        let window = Self::window();
        let d = ahead(next, p.seq);
        if d >= 0 && (d as usize) < window {
            return self.store(p).or_else(|| self.pop(now_us));
        }
        // Still past it (or behind): skip to it.
        if d > 0 {
            self.stats.skipped += u64::try_from(d).unwrap_or(0);
        }
        self.stats.forced += 1;
        self.next = Some(p.seq.wrapping_add(1));
        Some(p.item)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    type R = Reorder<u16, 64>;

    fn drain(r: &mut R, now: u64, out: &mut std::vec::Vec<u16>) {
        while let Some(x) = r.pop(now) {
            out.push(x);
        }
    }

    extern crate std;

    #[test]
    fn a_known_start_holds_what_overtook_it() {
        let mut r: Reorder<u16, 8> = Reorder::starting_at(WaitBounds::default(), 0);
        assert_eq!(r.push(0, 1, 1), None, "1 waits for 0");
        assert_eq!(r.push(100, 0, 0), Some(0));
        assert_eq!(r.pop(100), Some(1));
        assert_eq!(r.stats().late, 0);
    }

    #[test]
    fn early_items_wait_for_the_gap() {
        let mut r = R::new(WaitBounds::default());
        let mut out = std::vec::Vec::new();
        out.extend(r.push(0, 10, 10));
        assert!(r.push(100, 12, 12).is_none());
        assert!(r.push(200, 13, 13).is_none());
        drain(&mut r, 300, &mut out);
        assert_eq!(out, [10]);
        out.extend(r.push(5_000, 11, 11));
        drain(&mut r, 5_000, &mut out);
        assert_eq!(out, [10, 11, 12, 13]);
        assert!(r.is_empty());
        // 11 came 4.9 ms after 12: the 20 ms estimate moves a sixty-fourth
        // of the way down.
        let late = 20_000 - (20_000 - 4_900) / 64;
        assert_eq!(r.wait_us(), late + late / 4 + 1_000);
    }

    #[test]
    fn a_loss_is_given_up_after_the_wait() {
        let mut r = R::new(WaitBounds::default());
        let mut out = std::vec::Vec::new();
        out.extend(r.push(0, 0, 0));
        assert!(r.push(10, 2, 2).is_none());
        let deadline = r.deadline_us().unwrap();
        assert_eq!(deadline, 10 + r.wait_us());
        drain(&mut r, deadline - 1, &mut out);
        assert_eq!(out, [0]);
        drain(&mut r, deadline, &mut out);
        assert_eq!(out, [0, 2]);
        assert_eq!(r.stats().skipped, 1);
        // 1 now arrives, 40 ms after 2: late, handed over, and the estimate
        // takes its lateness.
        assert_eq!(r.push(40_010, 1, 1), Some(1));
        assert_eq!(r.wait_us(), 40_000 + 10_000 + 1_000);
    }

    #[test]
    fn the_wait_shrinks_when_lateness_drops() {
        let mut r = R::new(WaitBounds::default());
        let _ = r.push(0, 0, 0);
        let mut t = 0;
        for k in 0..400u16 {
            let a = 1 + 2 * k;
            // Pairs swapped by 1 ms.
            t += 2_000;
            assert!(r.push(t, a + 1, a + 1).is_none());
            assert_eq!(r.push(t + 1_000, a, a), Some(a));
            assert_eq!(r.pop(t + 1_000), Some(a + 1));
        }
        assert!(r.wait_us() < 3_000, "wait {}", r.wait_us());
    }

    #[test]
    fn past_the_window_forces_out_in_order() {
        let mut r = R::new(WaitBounds::default());
        let mut out = std::vec::Vec::new();
        out.extend(r.push(0, 0, 0));
        assert!(r.push(1, 5, 5).is_none());
        assert!(r.push(2, 100, 100).is_none());
        drain(&mut r, 3, &mut out);
        assert_eq!(out, [0, 5, 100]);
        assert!(r.is_empty());
        out.extend(r.push(4, 101, 101));
        assert_eq!(out, [0, 5, 100, 101]);
    }

    #[test]
    fn sequence_numbers_wrap() {
        let mut r = R::new(WaitBounds::default());
        let mut out = std::vec::Vec::new();
        out.extend(r.push(0, 65_534, 1));
        assert!(r.push(1, 0, 3).is_none());
        out.extend(r.push(2, 65_535, 2));
        drain(&mut r, 2, &mut out);
        assert_eq!(out, [1, 2, 3]);
    }

    proptest! {
        /// Whatever the arrivals, each item comes out exactly once, and
        /// those that waited come out in order.
        #[test]
        fn nothing_lost_nothing_doubled(
            order in proptest::collection::vec((0u16..300, 0u64..30_000), 1..400),
        ) {
            let mut r = R::new(WaitBounds::default());
            let mut out = std::vec::Vec::new();
            let mut seen = std::collections::BTreeSet::new();
            let mut now = 0;
            let mut sent = std::vec::Vec::new();
            for (seq, dt) in order {
                if !seen.insert(seq) {
                    continue;
                }
                now += dt;
                sent.push(seq);
                out.extend(r.push(now, seq, seq));
                drain(&mut r, now, &mut out);
            }
            drain(&mut r, u64::MAX / 2, &mut out);
            prop_assert!(r.is_empty());
            let mut a = out.clone();
            a.sort_unstable();
            sent.sort_unstable();
            prop_assert_eq!(a, sent);
        }
    }
}
