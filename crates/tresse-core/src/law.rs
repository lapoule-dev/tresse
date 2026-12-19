//! How long the silences of a path last, learnt from those it had
//! (ADR 0034).
//!
//! A [`Law`] counts durations in buckets, four per doubling, and answers one
//! question: of what lasted this long, how much lasted that much longer?
//! Where nothing was seen a prior answers, whose survival halves when the
//! duration doubles: it has no scale of its own, so no duration is built in.
//!
//! Properties, each tested below:
//!
//! - **P1** The weight of what lasted more than a duration never rises with
//!   it and is never 0: every probability read from it is defined.
//! - **P2** With nothing seen, the answers are those of the prior alone.
//! - **P3** Long durations seen bring doubt sooner; short ones, later.
//! - **P4** The waits between probes of one outage never sum to more than
//!   the outage and the largest wait.

/// Four buckets per doubling, over twelve doublings.
const BUCKETS: usize = 48;
/// Durations are in 1/`UNIT` of the caller's unit: for silences, the
/// interval between two reports.
pub(crate) const UNIT: u64 = 1024;
/// What one observation adds, so that halving keeps the rare ones for a few
/// rounds instead of rounding them away.
const COUNT: u32 = 64;
/// Scale of the weights, so that the prior still counts after the longest
/// durations.
const FINE: u64 = 1 << 16;
/// Certainty.
pub(crate) const ONE: u32 = 1 << 16;

/// Survival of a kind of duration. See the module documentation.
#[derive(Debug, Clone)]
pub(crate) struct Law {
    /// `tail[b]`: durations that reached bucket `b`. Never increases with
    /// `b`.
    tail: [u32; BUCKETS],
    /// Weight of the prior, in 1/256 of an observation.
    prior: u32,
    /// Observations after which the counts are halved: how fast the past
    /// is forgotten.
    memory: u32,
}

/// Shortest duration of bucket `b`.
fn start(b: usize) -> u64 {
    ((4 + (b % 4) as u64) * (UNIT / 4)) << (b / 4)
}

/// Bucket of a duration of at least [`UNIT`], and how far into it, in 1/256.
fn bucket(x: u64) -> (usize, u64) {
    let q = (x / (UNIT / 4)).max(4);
    let top = 63 - q.leading_zeros() as usize;
    let b = (top - 2) * 4 + ((q >> (top - 2)) & 3) as usize;
    if b >= BUCKETS {
        return (BUCKETS - 1, 256);
    }
    let width = start(b + 1) - start(b);
    (b, x.saturating_sub(start(b)) * 256 / width.max(1))
}

impl Law {
    pub(crate) fn new(prior: u32, memory: u32) -> Self {
        Self {
            tail: [0; BUCKETS],
            prior: prior.max(1),
            memory: memory.clamp(16, 1 << 20),
        }
    }

    /// Count one duration. Those under one unit need not be counted: no
    /// answer depends on them.
    pub(crate) fn record(&mut self, x: u64) {
        for t in self.tail.iter_mut().take(bucket(x).0 + 1) {
            *t = t.saturating_add(COUNT);
        }
        if self.tail.first().copied().unwrap_or(0) >= self.memory.saturating_mul(COUNT) {
            for t in &mut self.tail {
                *t /= 2;
            }
        }
    }

    /// Weight of what lasted more than `x` (P1).
    fn above(&self, x: u64) -> u128 {
        let x = x.max(UNIT);
        let (b, into) = bucket(x);
        let here = u64::from(self.tail.get(b).copied().unwrap_or(0));
        let next = u64::from(self.tail.get(b + 1).copied().unwrap_or(0));
        let seen = next * 256 + here.saturating_sub(next) * (256 - into);
        // An observation weighs COUNT × 256 × FINE, the prior `prior` ×
        // COUNT × FINE: fine enough for the prior to tell long durations
        // apart.
        // In 128 bits: the largest counts and prior, times the scales, do
        // not fit in 64.
        let prior = u128::from(self.prior) * u128::from(COUNT) * u128::from(FINE);
        u128::from(seen) * u128::from(FINE) + (prior * u128::from(UNIT) / u128::from(x)).max(1)
    }

    /// Probability, of [`ONE`], that what lasted `x` lasts `more`.
    pub(crate) fn lasts(&self, x: u64, more: u64) -> u32 {
        let (then, now) = (self.above(x.saturating_add(more)), self.above(x));
        (then * u128::from(ONE) / now.max(1)).min(u128::from(ONE)) as u32
    }

    /// Shortest duration, from one unit on, that lasts `more` with a
    /// probability of at least `p`.
    pub(crate) fn doubtful_from(&self, more: u64, p: u32) -> u64 {
        for b in 0..BUCKETS {
            let (from, to) = (start(b), start(b + 1));
            for k in 0..4 {
                let x = from + (to - from) * k / 4;
                if self.lasts(x, more) >= p {
                    return x;
                }
            }
        }
        start(BUCKETS)
    }

    /// How much longer until what lasted `x` had one chance in `share` to
    /// end, at most `most`.
    pub(crate) fn one_chance_in(&self, x: u64, share: u32, most: u64) -> u64 {
        let left = ONE - ONE / share.max(1);
        let (mut low, mut high) = (0, most);
        for _ in 0..12 {
            let mid = low + (high - low) / 2;
            if self.lasts(x, mid) <= left {
                high = mid;
            } else {
                low = mid;
            }
        }
        high
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the path configuration asks by default: three chances in eight
    /// to last five units more.
    fn doubt(l: &Law) -> u64 {
        l.doubtful_from(UNIT * 5, ONE / 8 * 3)
    }

    #[test]
    fn buckets_are_contiguous_and_ordered() {
        for b in 0..BUCKETS - 1 {
            assert!(start(b) < start(b + 1));
            assert_eq!(bucket(start(b)), (b, 0));
            assert_eq!(bucket(start(b + 1) - 1).0, b);
        }
    }

    /// P1.
    #[test]
    fn survival_never_rises_and_never_ends() {
        let mut l = Law::new(256, 2048);
        for k in 0..5000u64 {
            l.record(UNIT + k * 7919 % (UNIT * 40));
        }
        let mut last = u128::MAX;
        for x in (0..UNIT * 5000).step_by(333) {
            let a = l.above(x);
            assert!(a <= last && a > 0, "{x}");
            last = a;
        }
    }

    /// No setting, count or duration overflows (the core has no panicking
    /// path): run in debug, where an overflow panics.
    #[test]
    fn extremes_do_not_overflow() {
        for prior in [0, 1, u32::MAX] {
            for memory in [0, 1 << 20, u32::MAX] {
                let mut l = Law::new(prior, memory);
                for k in 0..3000u64 {
                    l.record(if k % 2 == 0 { u64::MAX } else { k });
                }
                for x in [0, 1, UNIT, UNIT * 4096, u64::MAX / 2, u64::MAX] {
                    for more in [0, UNIT, u64::MAX] {
                        assert!(l.lasts(x, more) <= ONE);
                    }
                    for share in [0, 1, 2, u32::MAX] {
                        let _ = l.one_chance_in(x, share, u64::MAX);
                    }
                }
                for p in [0, 1, ONE, u32::MAX] {
                    assert!(l.doubtful_from(u64::MAX, p) >= UNIT);
                }
            }
        }
    }

    /// P2: with nothing seen, doubt comes at three units, the brief's
    /// "about three intervals", whatever the weight of the prior.
    #[test]
    fn the_prior_alone_waits_three_units() {
        for prior in [1, 64, 256, 4096] {
            let x = doubt(&Law::new(prior, 2048));
            assert!((UNIT * 3..=UNIT * 33 / 10).contains(&x), "{prior}: {x}");
        }
    }

    /// P3.
    #[test]
    fn it_doubts_sooner_where_silences_last_and_later_where_they_end() {
        let alone = doubt(&Law::new(256, 2048));
        let mut breaks = Law::new(256, 2048);
        for _ in 0..5 {
            breaks.record(UNIT * 100);
        }
        assert!(doubt(&breaks) < alone);
        let mut jitter = Law::new(256, 2048);
        for k in 0..500 {
            jitter.record(UNIT * (1 + k % 5));
        }
        assert!(doubt(&jitter) > alone);
        // And it forgets: after as many ordinary silences as its memory,
        // the outages weigh a thousandth.
        for _ in 0..20_000 {
            breaks.record(UNIT);
        }
        assert!(doubt(&breaks) >= alone);
    }

    /// P4: probes follow the outage, each wait a share of what it lasted.
    #[test]
    fn probes_of_one_outage_are_spaced_by_what_it_lasted() {
        let l = Law::new(256, 2048);
        let most = UNIT * 50;
        let (mut x, mut probes) = (UNIT * 25, 0);
        while x < UNIT * 2500 {
            let wait = l.one_chance_in(x, 16, most).max(UNIT);
            assert!(wait <= most);
            // The prior alone: one sixteenth of the outage so far.
            assert!(
                wait >= (x / 17).min(most) && wait <= (x / 14).max(UNIT),
                "{x} {wait}"
            );
            x += wait;
            probes += 1;
        }
        assert!((60..=110).contains(&probes), "{probes}");
    }
}
