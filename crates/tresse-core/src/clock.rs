//! The peer's clock, read from what the packets already carry.
//!
//! Every header holds its sender's time (`ts_tx_us`), and a `PATH_STATUS`
//! echoes ours with the time the peer held it. That makes the four
//! timestamps of an NTP exchange (RFC 5905 section 8): we sent at `t1`,
//! the peer received at `t2` and answered at `t3`, by its clock, and we
//! hear at `t4`. The round trip is `(t4 - t1) - (t3 - t2)` whatever the
//! clocks say; the peer's clock is ahead of ours by `t2 - t1` less the
//! outbound trip, taken as half the round trip.
//!
//! As NTP's clock filter does (RFC 5905 section 10), only the exchange
//! with the shortest round trip of each period is kept: queues inflate
//! one direction more than the other, and the shortest trip has the least
//! of them. The slope between two such points far apart is the skew
//! between the clocks (Moon, Skelly and Towsley, INFOCOM 1999, fit a line
//! under all the samples; two filtered points are the fixed-memory
//! version of it).
//!
//! This measures; it corrects nothing. The delay floor of ADR 0023 bounds
//! what skew can fake without knowing it. ADR 0029.

use core::time::Duration;

use crate::time::Instant;

/// Length of a filter period.
pub const PERIOD: Duration = Duration::from_secs(10);
/// The skew is the slope over at least this long, at most twice it.
pub const BASELINE: Duration = Duration::from_secs(300);

#[derive(Debug, Clone, Copy)]
struct Point {
    at: Instant,
    /// Offset in µs, followed across the wrap of the 32-bit timestamps.
    offset: i64,
    wire: u32,
}

/// What one side knows of the other's clock.
#[derive(Debug, Clone, Copy, Default)]
pub struct PeerClock {
    period_start: Option<Instant>,
    /// The shortest round trip of the period: (round trip µs, offset, when).
    best: Option<(u32, u32, Instant)>,
    last: Option<Point>,
    anchor: Option<Point>,
    middle: Option<Point>,
    skew_ppb: Option<i32>,
}

impl PeerClock {
    pub const fn new() -> Self {
        Self {
            period_start: None,
            best: None,
            last: None,
            anchor: None,
            middle: None,
            skew_ppb: None,
        }
    }

    /// One exchange: `t1`, `t4` by our clock, `t3` by the peer's, and the
    /// time the peer held our packet. Returns true when a period closed
    /// and the estimates moved.
    pub fn on_exchange(&mut self, now: Instant, t1: u32, held_us: u32, t3: u32) -> bool {
        let t4 = now.wire_us();
        let total = t4.wrapping_sub(t1) as i32;
        let Some(rtt) = i64::from(total)
            .checked_sub(i64::from(held_us))
            .and_then(|r| u32::try_from(r).ok())
            .filter(|r| *r > 0 && *r < 60_000_000)
        else {
            return false;
        };
        let t2 = t3.wrapping_sub(held_us);
        let offset = t2.wrapping_sub(t1).wrapping_sub(rtt / 2);
        if self.best.is_none_or(|(r, _, _)| rtt < r) {
            self.best = Some((rtt, offset, now));
        }
        let start = *self.period_start.get_or_insert(now);
        if now.saturating_since(start) < PERIOD {
            return false;
        }
        self.period_start = Some(now);
        let Some((_, wire, at)) = self.best.take() else {
            return false;
        };
        let offset = match self.last {
            Some(l) => l
                .offset
                .saturating_add(i64::from(wire.wrapping_sub(l.wire) as i32)),
            None => i64::from(wire),
        };
        let p = Point { at, offset, wire };
        self.last = Some(p);
        let (Some(anchor), Some(middle)) = (self.anchor, self.middle) else {
            self.anchor = Some(p);
            self.middle = Some(p);
            return true;
        };
        let span = i64::try_from(p.at.saturating_since(anchor.at).as_micros()).unwrap_or(i64::MAX);
        if span > 0 {
            let ppb = p
                .offset
                .saturating_sub(anchor.offset)
                .saturating_mul(1_000_000_000)
                / span;
            self.skew_ppb = Some(ppb.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32);
        }
        if p.at.saturating_since(middle.at) >= BASELINE {
            self.anchor = Some(middle);
            self.middle = Some(p);
        }
        true
    }

    /// The peer's clock minus ours, µs, modulo 2^32 like the timestamps
    /// themselves: add it to one of our `wire_us` to get the peer's.
    pub fn offset_us(&self) -> Option<u32> {
        self.last.map(|p| p.wire).or(self.best.map(|(_, o, _)| o))
    }

    /// How much faster the peer's clock runs than ours, parts per billion.
    /// None until two periods have closed; coarse until [`BASELINE`] has.
    pub fn skew_ppb(&self) -> Option<i32> {
        self.skew_ppb
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    /// A peer whose clock is `offset` ahead and runs `ppm` fast, over a
    /// link of `out`/`back` µs with a queue now and then on the way out.
    fn run(offset: u64, ppm: i64, out: u64, back: u64, seconds: u64) -> PeerClock {
        let mut c = PeerClock::new();
        let peer = |us: u64| (offset as i64 + us as i64 + us as i64 * ppm / 1_000_000) as u64;
        for i in 0..seconds * 50 {
            let sent = 1_000_000 + i * 20_000;
            let queue = if i % 7 == 3 { 0 } else { (i % 5) * 3_000 };
            let received = sent + out + queue;
            let held = 500;
            let t3 = peer(received) + held;
            let heard = received + held + back;
            c.on_exchange(
                Instant::from_micros(heard),
                sent as u32,
                held as u32,
                t3 as u32,
            );
        }
        c
    }

    #[test]
    fn the_offset_is_found_through_queues() {
        let c = run(123_456_789, 0, 10_000, 10_000, 30);
        let off = i64::from(c.offset_us().unwrap());
        assert!((off - 123_456_789).abs() < 50, "{off}");
        assert_eq!(c.skew_ppb().map(|s| s.abs() < 1_000), Some(true));
    }

    #[test]
    fn an_asymmetric_link_shifts_the_offset_by_half_the_difference() {
        let c = run(1_000_000, 0, 30_000, 10_000, 30);
        let off = i64::from(c.offset_us().unwrap());
        assert!((off - 1_010_000).abs() < 50, "{off}");
    }

    #[test]
    fn the_skew_is_the_slope() {
        for ppm in [-80i64, 20, 100] {
            let c = run(5_000_000_000, ppm, 10_000, 10_000, 120);
            let ppb = i64::from(c.skew_ppb().unwrap());
            assert!((ppb - ppm * 1000).abs() < 2_000, "{ppm} ppm read {ppb} ppb");
        }
    }

    #[test]
    fn the_offset_follows_the_wrap_of_the_timestamps() {
        // 80 minutes: the 32-bit timestamps wrap once on each side.
        let c = run(4_000_000_000, 50, 10_000, 10_000, 4_800);
        let ppb = i64::from(c.skew_ppb().unwrap());
        assert!((ppb - 50_000).abs() < 2_000, "{ppb}");
    }

    #[test]
    fn nonsense_is_ignored() {
        let mut c = PeerClock::new();
        // Held longer than the whole trip.
        assert!(!c.on_exchange(Instant::from_micros(2_000), 1_000, 5_000, 9));
        assert_eq!(c.offset_us(), None);
        assert_eq!(c.skew_ppb(), None);
    }
}
