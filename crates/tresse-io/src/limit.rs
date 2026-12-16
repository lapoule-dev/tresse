//! Cap on the datagrams a session sends per second (ADR 0033).
//!
//! A token bucket counted in datagrams, not bytes: cloud providers police
//! the packet rate of a VM, and a bulk download is made of full packets.
//! Over the limit a datagram is dropped, never delayed or queued: the
//! engine sees a loss and the sender's congestion control slows down.
//! Control datagrams (acks, probes, handshakes) are never limited.

use std::time::Duration;

/// Smallest burst, in datagrams, whatever the rate.
const MIN_BURST: u64 = 32;
/// Burst, as a share of one second of the rate: 100 ms.
const BURST_DIVISOR: u64 = 10;
const MICROS: u64 = 1_000_000;

/// Kind of a datagram, from the low nibble of its first byte.
const KIND_MASK: u8 = 0x0F;
const KIND_CONTROL: u8 = 1;

/// A token bucket of datagrams.
#[derive(Debug, Clone)]
pub struct SendLimit {
    /// Datagrams per second.
    rate: u64,
    /// Capacity of the bucket, in datagrams.
    burst: u64,
    /// Tokens held, scaled by `MICROS` so a refill loses nothing.
    tokens: u64,
    /// Time of the last refill.
    last: Duration,
}

impl SendLimit {
    /// A bucket of `pps` datagrams per second, full at `now`; `None` for
    /// `0`, which means no limit.
    pub fn new(pps: u32, now: Duration) -> Option<Self> {
        if pps == 0 {
            return None;
        }
        let rate = u64::from(pps);
        let burst = (rate / BURST_DIVISOR).max(MIN_BURST);
        Some(Self {
            rate,
            burst,
            tokens: burst * MICROS,
            last: now,
        })
    }

    /// Capacity of the bucket, in datagrams.
    pub fn burst(&self) -> u64 {
        self.burst
    }

    /// Whether the datagram may go at `now` (time since a fixed origin);
    /// takes a token if it does.
    pub fn allow(&mut self, now: Duration, datagram: &[u8]) -> bool {
        if datagram
            .first()
            .is_some_and(|b| b & KIND_MASK == KIND_CONTROL)
        {
            return true;
        }
        let elapsed = now.saturating_sub(self.last);
        self.last = self.last.max(now);
        let gained = u64::try_from(elapsed.as_micros())
            .unwrap_or(u64::MAX)
            .saturating_mul(self.rate);
        self.tokens = self.tokens.saturating_add(gained).min(self.burst * MICROS);
        if self.tokens >= MICROS {
            self.tokens -= MICROS;
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    const DATA: [u8; 4] = [0x10, 0, 0, 0];
    const CONTROL: [u8; 4] = [0x11, 0, 0, 0];

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn zero_means_no_limit() {
        assert!(SendLimit::new(0, ms(0)).is_none());
    }

    #[test]
    fn burst_is_a_tenth_of_a_second_and_at_least_32() {
        assert_eq!(SendLimit::new(10_000, ms(0)).unwrap().burst(), 1000);
        assert_eq!(SendLimit::new(100, ms(0)).unwrap().burst(), 32);
    }

    #[test]
    fn the_burst_goes_then_data_is_refused() {
        let mut l = SendLimit::new(1000, ms(0)).unwrap();
        let burst = l.burst();
        for _ in 0..burst {
            assert!(l.allow(ms(0), &DATA));
        }
        assert!(!l.allow(ms(0), &DATA));
    }

    #[test]
    fn it_refills_at_the_rate() {
        let mut l = SendLimit::new(1000, ms(0)).unwrap();
        while l.allow(ms(0), &DATA) {}
        // 1000 per second: ten datagrams in 10 ms.
        let mut ok = 0;
        for _ in 0..20 {
            if l.allow(ms(10), &DATA) {
                ok += 1;
            }
        }
        assert_eq!(ok, 10);
        // A long silence refills no more than the burst.
        let mut ok = 0;
        while l.allow(ms(100_000), &DATA) {
            ok += 1;
        }
        assert_eq!(ok, l.burst());
    }

    #[test]
    fn control_datagrams_are_never_limited_and_take_no_token() {
        let mut l = SendLimit::new(1000, ms(0)).unwrap();
        while l.allow(ms(0), &DATA) {}
        for _ in 0..1000 {
            assert!(l.allow(ms(0), &CONTROL));
        }
        assert!(!l.allow(ms(0), &DATA));
    }

    #[test]
    fn a_clock_going_back_does_not_panic_or_refill() {
        let mut l = SendLimit::new(1000, ms(50)).unwrap();
        while l.allow(ms(50), &DATA) {}
        assert!(!l.allow(ms(10), &DATA));
    }
}
