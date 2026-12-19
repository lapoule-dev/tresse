//! Which path to trust, for any number of paths: an experiment, not part
//! of the core (`docs/research/path-decision-rule.md`).
//!
//! Every path learns two things from its acknowledgements: how long a
//! packet takes to be acknowledged, and how long the path stays quiet
//! between two acknowledgements. Decisions compare probabilities read from
//! those counts; none compares a duration with a constant.
//!
//! - **Copy** ([`Decider::copy_to`]): a packet with a deadline is copied at
//!   the instant, and to the path, where `risk × chance` less the price is
//!   the largest. Waiting may be better than copying: the packet may be
//!   acknowledged meanwhile, and the copy saved.
//! - **Move** ([`Decider::move_to`]): a packet without one goes where its
//!   median wait is the shortest.
//! - **Probe** ([`Decider::next_probe`]): a quiet path is asked each time
//!   the probability of an ordinary silence has halved.
//!
//! Probabilities are fixed-point, [`ONE`] being certainty. Each function
//! says which property of that sheet it carries.

use core::time::Duration;

use tresse_core::Instant;

fn micros(d: Duration) -> u64 {
    u64::try_from(d.as_micros()).unwrap_or(u64::MAX)
}

/// Certainty.
pub const ONE: u32 = 1 << 16;

/// Four buckets per doubling, from 1 ms to about 65 s.
const BUCKETS: usize = 64;
/// What one observation adds, so that halving the counts keeps the rare
/// ones for a few rounds instead of rounding them away.
const UNIT: u32 = 64;
/// Instants a copy is weighed at, from now to the deadline.
const STEPS: u64 = 8;

/// Tunables. None is a duration a path is judged by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DecideConfig {
    /// Observations after which the counts are halved: how fast the past
    /// is forgotten.
    pub memory: u32,
    /// First probe once an ordinary silence would have ended with
    /// probability `1 − 2^-probe_level`. Probes cost at most
    /// `2^(1 − probe_level)` each per silence (P4).
    pub probe_level: u8,
    /// Scale of the prior, before any observation.
    pub initial: Duration,
    /// Weight of the prior, in observations.
    pub prior: u16,
    /// Weight of the paths' own statistics against what copies between two
    /// paths showed, in copies.
    pub pair_prior: u16,
}

impl Default for DecideConfig {
    fn default() -> Self {
        Self {
            memory: 2048,
            probe_level: 5,
            initial: Duration::from_millis(100),
            prior: 2,
            pair_prior: 8,
        }
    }
}

/// Durations seen: how many lasted at least each bucket.
#[derive(Debug, Clone)]
struct Durations {
    /// `tail[b]` counts the durations of bucket `b` and above; the last one,
    /// those that never end (packets lost). Never increases with `b`.
    tail: [u32; BUCKETS + 1],
    prior_us: u64,
    /// Weight of the prior, in 1/256 of a count.
    prior: u64,
}

/// Bucket of a duration, and how far into it, in 1/256.
fn bucket(us: u64) -> (usize, u64) {
    // In quarter milliseconds, so that the first doubling has its four
    // buckets too.
    let q = us / 250;
    if q < 4 {
        return (0, ((us * 256) / 1000).min(255));
    }
    let top = 63 - q.leading_zeros() as usize;
    let quarter = ((q >> (top - 2)) & 3) as usize;
    let b = (top - 2) * 4 + quarter + 1;
    if b >= BUCKETS {
        return (BUCKETS - 1, 255);
    }
    let low = start_us(b);
    let width = start_us(b + 1) - low;
    (b, ((us.saturating_sub(low) * 256) / width.max(1)).min(255))
}

/// Shortest duration of a bucket.
fn start_us(b: usize) -> u64 {
    if b == 0 {
        return 0;
    }
    let (oct, quarter) = ((b - 1) / 4, ((b - 1) % 4) as u64);
    ((4 + quarter) * 250) << oct.min(40)
}

impl Durations {
    fn new(cfg: &DecideConfig) -> Self {
        Self {
            tail: [0; BUCKETS + 1],
            prior_us: micros(cfg.initial).max(1),
            prior: u64::from(cfg.prior) * u64::from(UNIT) * 256,
        }
    }

    /// Count one duration; `None` is one that never ends.
    fn record(&mut self, us: Option<u64>, memory: u32) {
        let last = us.map_or(BUCKETS, |us| bucket(us).0);
        for t in self.tail.iter_mut().take(last + 1) {
            *t = t.saturating_add(UNIT);
        }
        let total = self.tail.first().copied().unwrap_or(0);
        if total >= memory.clamp(16, 1 << 20).saturating_mul(UNIT) {
            for t in &mut self.tail {
                *t /= 2;
            }
        }
    }

    /// Weight of the durations above `us`, in 1/256 of a count. Never
    /// increases with `us` and never reaches 0 (P1): the prior, whose
    /// probability of lasting halves when the duration doubles, speaks
    /// where nothing was observed.
    fn above(&self, us: u64) -> u64 {
        let (b, into) = bucket(us);
        let at = |b: usize| u64::from(self.tail.get(b).copied().unwrap_or(0));
        let (here, next) = (at(b), at(b + 1));
        let seen = next * 256 + here.saturating_sub(next) * (256 - into);
        seen + (self.prior * self.prior_us / us.max(self.prior_us)).max(1)
    }

    /// Probability that what has lasted `age` lasts `left` more.
    fn lasts(&self, age: u64, left: u64) -> u32 {
        let (then, now) = (self.above(age.saturating_add(left)), self.above(age));
        ((then * u64::from(ONE)) / now.max(1)).min(u64::from(ONE)) as u32
    }

    /// Shortest bucket start whose weight above is at most `weight`.
    fn falls_to(&self, weight: u64) -> u64 {
        // `above` never increases: bisect.
        let (mut low, mut high) = (1, BUCKETS);
        while low < high {
            let mid = (low + high) / 2;
            if self.above(start_us(mid)) <= weight {
                high = mid;
            } else {
                low = mid + 1;
            }
        }
        start_us(low)
    }

    /// Median of what is left after `age`.
    fn median_left(&self, age: u64) -> u64 {
        self.falls_to(self.above(age) / 2).saturating_sub(age)
    }
}

/// Bytes of copies a path may carry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Budget {
    /// Bytes per second; `None` if copies cost nothing there.
    pub rate: Option<u32>,
    /// Bytes that may go at once.
    pub burst: u32,
    /// What a copy must gain per KiB it takes, of [`ONE`]: the price of
    /// bytes (the multiplier of Chou and Miao, 2006).
    pub per_kib: u32,
    /// The same, added in proportion to the path's load: on a busy path a
    /// copy delays what waits behind it (Joshi et al., 2015: redundancy
    /// pays at low load only, unless service times are heavy-tailed).
    pub crowded_per_kib: u32,
}

impl Budget {
    pub const FREE: Budget = Budget {
        rate: None,
        burst: 0,
        per_kib: 0,
        crowded_per_kib: 0,
    };
}

#[derive(Debug, Clone, Copy)]
struct Purse {
    budget: Budget,
    /// Bytes left, in millionths.
    left: u64,
    at: Instant,
}

impl Purse {
    fn full(budget: Budget, now: Instant) -> Self {
        Self {
            budget,
            left: u64::from(budget.burst) * 1_000_000,
            at: now,
        }
    }

    fn refill(&mut self, now: Instant) {
        let Some(rate) = self.budget.rate else { return };
        // An hour fills any purse; the bound keeps the product in 64 bits.
        let us = micros(now.saturating_since(self.at)).min(3_600_000_000);
        self.left = self
            .left
            .saturating_add(us * u64::from(rate))
            .min(u64::from(self.budget.burst) * 1_000_000);
        self.at = self.at.max(now);
    }

    /// What a copy of `bytes` must gain on a path loaded at `load`, of
    /// [`ONE`]; `None` if the purse cannot pay. Never falls when the bytes
    /// or the load grow (P5). The emptier the purse, the surer the rescue
    /// must be.
    fn price(&self, bytes: u32, load: u32) -> Option<u32> {
        let one = u64::from(ONE);
        let crowd = u64::from(self.budget.crowded_per_kib) * u64::from(load.min(ONE)) / one;
        let floor = (u64::from(self.budget.per_kib) + crowd) * u64::from(bytes) / 1024;
        let floor = floor.min(one) as u32;
        if self.budget.rate.is_none() {
            return Some(floor);
        }
        if self.left < u64::from(bytes) * 1_000_000 {
            return None;
        }
        let burst = u64::from(self.budget.burst).max(1);
        let full = (self.left / 1_000_000 * u64::from(ONE) / burst).min(u64::from(ONE));
        Some((ONE - full as u32).max(floor))
    }

    fn pay(&mut self, bytes: u32) {
        self.left = self.left.saturating_sub(u64::from(bytes) * 1_000_000);
    }
}

#[derive(Debug, Clone)]
struct Link {
    acks: Durations,
    quiet: Durations,
    /// Since when something is expected and nothing came.
    quiet_since: Option<Instant>,
    /// Probes sent in this silence.
    probes: u8,
    /// Shortest acknowledgement time seen.
    base_us: u64,
    purse: Purse,
    /// Share of its capacity in use, of [`ONE`].
    load: u32,
}

/// Copies sent from one path to another, and those that were in time.
#[derive(Debug, Clone, Copy, Default)]
struct Pair {
    sent: u16,
    in_time: u16,
}

/// What to do with a packet that has a deadline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Copy it to this path now.
    Copy(usize),
    /// Copying is worth more this much later, if nothing came by then.
    Wait(Duration),
    /// No copy is worth its price, now or later, as things stand.
    Never,
}

/// The decisions of one sender over up to `N` paths.
#[derive(Debug, Clone)]
pub struct Decider<const N: usize> {
    cfg: DecideConfig,
    links: [Option<Link>; N],
    pairs: [[Pair; N]; N],
}

impl<const N: usize> Decider<N> {
    pub fn new(cfg: DecideConfig) -> Self {
        Self {
            cfg,
            links: core::array::from_fn(|_| None),
            pairs: [[Pair::default(); N]; N],
        }
    }

    /// Start with path `i`, forgetting what its slot held. False if there
    /// is no such slot.
    pub fn open(&mut self, i: usize, now: Instant, budget: Budget) -> bool {
        let Some(slot) = self.links.get_mut(i) else {
            return false;
        };
        *slot = Some(Link {
            acks: Durations::new(&self.cfg),
            quiet: Durations::new(&self.cfg),
            quiet_since: None,
            probes: 0,
            base_us: u64::MAX,
            purse: Purse::full(budget, now),
            load: 0,
        });
        for (from, row) in self.pairs.iter_mut().enumerate() {
            for (to, p) in row.iter_mut().enumerate() {
                if from == i || to == i {
                    *p = Pair::default();
                }
            }
        }
        true
    }

    pub fn close(&mut self, i: usize) {
        if let Some(l) = self.links.get_mut(i) {
            *l = None;
        }
    }

    fn link(&self, i: usize) -> Option<&Link> {
        self.links.get(i)?.as_ref()
    }

    fn link_mut(&mut self, i: usize) -> Option<&mut Link> {
        self.links.get_mut(i)?.as_mut()
    }

    /// Share of the capacity of `i` in use, of [`ONE`]: bytes in flight
    /// over the congestion window.
    pub fn set_load(&mut self, i: usize, load: u32) {
        if let Some(l) = self.link_mut(i) {
            l.load = load.min(ONE);
        }
    }

    /// Something that asks for an answer left on `i`: data or probe.
    pub fn on_sent(&mut self, i: usize, now: Instant) {
        if let Some(l) = self.link_mut(i) {
            l.quiet_since.get_or_insert(now);
        }
    }

    /// A packet sent on `i` at `sent` was acknowledged. `more` tells
    /// whether others still are in flight there.
    pub fn on_ack(&mut self, i: usize, now: Instant, sent: Instant, more: bool) {
        let memory = self.cfg.memory;
        if let Some(l) = self.link_mut(i) {
            let us = micros(now.saturating_since(sent));
            l.base_us = l.base_us.min(us);
            l.acks.record(Some(us), memory);
            if let Some(q) = l.quiet_since
                && now > q
            {
                l.quiet
                    .record(Some(micros(now.saturating_since(q))), memory);
            }
            l.quiet_since = more.then_some(now);
            l.probes = 0;
        }
    }

    /// A packet sent on `i` is lost: later ones were acknowledged.
    pub fn on_lost(&mut self, i: usize) {
        let memory = self.cfg.memory;
        if let Some(l) = self.link_mut(i) {
            l.acks.record(None, memory);
        }
    }

    fn quiet_us(l: &Link, now: Instant) -> u64 {
        l.quiet_since.map_or(0, |q| micros(now.saturating_since(q)))
    }

    /// The law that speaks for a packet of age `age` on `l`, and how long it
    /// has run: the packet's own age or the path's silence, whichever makes
    /// it less likely to be there in `left`. With it, that probability.
    fn law(l: &Link, now: Instant, age: u64, left: u64) -> (&Durations, u64, u32) {
        let own = (&l.acks, age, l.acks.lasts(age, left));
        match Self::quiet_us(l, now) {
            0 => own,
            q => {
                let quiet = (&l.quiet, q, l.quiet.lasts(q, left));
                if quiet.2 > own.2 { quiet } else { own }
            }
        }
    }

    /// Acknowledgements tell when the sender knows, half a round trip
    /// after the packet arrived: that half, granted on top of a deadline.
    fn back_us(l: &Link) -> u64 {
        if l.base_us == u64::MAX {
            0
        } else {
            l.base_us / 2
        }
    }

    /// Probability that a packet of age `age` on `i` is not there `left`
    /// from now.
    pub fn risk(&self, i: usize, now: Instant, age: Duration, left: Duration) -> u32 {
        let Some(l) = self.link(i) else { return ONE };
        let left = micros(left).saturating_add(Self::back_us(l));
        Self::law(l, now, micros(age), left).2
    }

    /// Probability that a copy of a packet at risk on `from` is in time on
    /// `to`. What `to` shows alone counts for `pair_prior` copies, what
    /// copies from `from` to `to` did counts for the rest: paths that fail
    /// together are found out by their failed rescues.
    fn chance(&self, from: usize, to: usize, now: Instant, left: Duration) -> u32 {
        let alone = ONE - self.risk(to, now, Duration::ZERO, left).min(ONE);
        let p = self
            .pairs
            .get(from)
            .and_then(|r| r.get(to))
            .copied()
            .unwrap_or_default();
        let seen = u32::from(p.in_time) * ONE / u32::from(p.sent).max(1);
        // Never above what the path shows now: past rescues do not revive
        // a path that went quiet.
        let n = u32::from(p.sent).min(256);
        let own = u32::from(self.cfg.pair_prior.max(1));
        let mixed = (u64::from(alone) * u64::from(own) + u64::from(seen) * u64::from(n))
            / u64::from(own + n);
        (mixed as u32).min(alone)
    }

    /// Whether, where and when to copy a packet of `bytes` sent on `from`
    /// `age` ago, worth nothing `left` from now. `lost` tells it is known
    /// to be.
    ///
    /// Copying to `j` in `d`, if nothing came by then, is worth
    ///
    /// ```text
    /// risk × chance(j, left − d) − P(nothing came by d) × price(j)
    /// ```
    ///
    /// for a packet at risk with probability `risk`: waiting costs chance,
    /// and saves the copies of packets that were only slow. The verdict is
    /// the largest of these values over every path and [`STEPS`] instants,
    /// the earliest on a tie, and `Never` if none is positive (P2).
    pub fn copy_to(
        &self,
        now: Instant,
        from: usize,
        age: Duration,
        left: Duration,
        bytes: u32,
        lost: bool,
    ) -> Verdict {
        let left = micros(left);
        let law = self
            .link(from)
            .filter(|_| !lost)
            .map(|l| Self::law(l, now, micros(age), left.saturating_add(Self::back_us(l))));
        let risk = law.map_or(ONE, |x| x.2);
        let mut best: (i64, u64, Option<usize>) = (0, 0, None);
        for to in (0..N).filter(|&to| to != from) {
            let Some(price) = self.link(to).and_then(|l| {
                let mut purse = l.purse;
                purse.refill(now);
                purse.price(bytes, l.load)
            }) else {
                continue;
            };
            for k in 0..STEPS {
                let d = left * k / STEPS;
                let chance = self.chance(from, to, now, Duration::from_micros(left - d));
                let still = law.map_or(ONE, |(law, run, _)| law.lasts(run, d));
                let value = (i64::from(risk) * i64::from(chance)
                    - i64::from(still) * i64::from(price))
                    / i64::from(ONE);
                let better = value > best.0;
                if better {
                    best = (value, d, Some(to));
                }
            }
        }
        match best {
            (_, 0, Some(to)) => Verdict::Copy(to),
            (_, d, Some(_)) => Verdict::Wait(Duration::from_micros(d)),
            (_, _, None) => Verdict::Never,
        }
    }

    /// A copy of `bytes` left on `to`. False, and nothing paid, if the
    /// budget does not allow it (P3).
    pub fn pay(&mut self, to: usize, now: Instant, bytes: u32) -> bool {
        let Some(l) = self.link_mut(to) else {
            return false;
        };
        l.purse.refill(now);
        if l.purse.price(bytes, l.load).is_none() {
            return false;
        }
        if l.purse.budget.rate.is_some() {
            l.purse.pay(bytes);
        }
        true
    }

    /// Whether a copy of a packet at risk on `from`, sent on `to`, was in
    /// time.
    pub fn on_copy(&mut self, from: usize, to: usize, in_time: bool) {
        if let Some(p) = self.pairs.get_mut(from).and_then(|r| r.get_mut(to)) {
            if p.sent >= 256 {
                p.sent /= 2;
                p.in_time /= 2;
            }
            p.sent += 1;
            p.in_time += u16::from(in_time);
        }
    }

    /// Path on which a new packet due in `left` has the best chance.
    pub fn first(
        &self,
        now: Instant,
        left: Duration,
        usable: impl Fn(usize) -> bool,
    ) -> Option<usize> {
        (0..N)
            .filter(|&i| self.link(i).is_some() && usable(i))
            .min_by_key(|&i| {
                (
                    self.risk(i, now, Duration::ZERO, left),
                    self.wait(i, now, Duration::ZERO),
                )
            })
    }

    /// Median wait before a packet of age `age` on `i` is acknowledged.
    pub fn wait(&self, i: usize, now: Instant, age: Duration) -> Duration {
        let Some(l) = self.link(i) else {
            return Duration::MAX;
        };
        let own = l.acks.median_left(micros(age));
        Duration::from_micros(match Self::quiet_us(l, now) {
            0 => own,
            q => own.max(l.quiet.median_left(q)),
        })
    }

    /// Where a packet without deadline, sent on `from` `age` ago, would be
    /// sooner than by waiting.
    pub fn move_to(
        &self,
        now: Instant,
        from: usize,
        age: Duration,
        usable: impl Fn(usize) -> bool,
    ) -> Option<usize> {
        let stay = self.wait(from, now, age);
        (0..N)
            .filter(|&i| i != from && self.link(i).is_some() && usable(i))
            .map(|i| (self.wait(i, now, Duration::ZERO), i))
            .min()
            .filter(|&(w, _)| w < stay)
            .map(|(_, i)| i)
    }

    /// When to ask `i` whether it is alive: each time the probability that
    /// an ordinary silence lasts this long has halved again (P4). `None`
    /// while nothing is expected from it.
    pub fn next_probe(&self, i: usize) -> Option<Instant> {
        let l = self.link(i)?;
        let since = l.quiet_since?;
        let level = u32::from(self.cfg.probe_level) + u32::from(l.probes);
        let weight = l.quiet.above(0).checked_shr(level).unwrap_or(0);
        let us = if weight == 0 {
            start_us(BUCKETS)
        } else {
            l.quiet.falls_to(weight)
        };
        // Past what was ever seen, silences double.
        let over = level.saturating_sub(16).min(8);
        Some(since + Duration::from_micros(us << over))
    }

    pub fn on_probe(&mut self, i: usize, now: Instant) {
        if let Some(l) = self.link_mut(i) {
            l.quiet_since.get_or_insert(now);
            l.probes = l.probes.saturating_add(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec::Vec;

    fn at(ms: u64) -> Instant {
        Instant::from_micros(ms * 1000)
    }
    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn buckets_are_contiguous_and_ordered() {
        for b in 1..BUCKETS {
            assert!(start_us(b) < start_us(b + 1));
            assert_eq!(bucket(start_us(b)), (b, 0));
            assert_eq!(bucket(start_us(b) - 1).0, b - 1);
        }
    }

    /// A path answering in 30 ms, then quiet.
    fn steady<const N: usize>(budget: Budget) -> Decider<N> {
        let mut d = Decider::new(DecideConfig::default());
        for i in 0..N {
            d.open(i, at(0), budget);
            for k in 0..500u64 {
                let t = k * 20;
                d.on_sent(i, at(t));
                d.on_ack(i, at(t + 30), at(t), true);
            }
        }
        d
    }

    #[test]
    fn a_quiet_path_loses_its_packets_to_another() {
        let mut d = steady::<10>(Budget::FREE);
        let t = at(10_010);
        assert!(d.risk(0, t, Duration::ZERO, ms(150)) < ONE / 20);
        // 300 ms later, only path 7 was heard again.
        let later = at(10_310);
        d.on_ack(7, later, at(10_280), true);
        assert!(d.risk(0, later, Duration::ZERO, ms(100)) > ONE / 2);
        assert_eq!(
            d.copy_to(later, 0, ms(50), ms(60), 200, false),
            Verdict::Copy(7)
        );
        assert_eq!(d.move_to(later, 0, ms(50), |_| true), Some(7));
    }

    #[test]
    fn paths_all_quiet_do_not_spend_a_budget() {
        let d = steady::<4>(Budget {
            rate: Some(10_000),
            burst: 20_000,
            per_kib: ONE,
            crowded_per_kib: 0,
        });
        let later = at(15_000);
        assert_eq!(
            d.copy_to(later, 0, ms(50), ms(100), 200, false),
            Verdict::Never
        );
    }

    #[test]
    fn a_copy_avoids_a_crowded_path() {
        let mut d = steady::<3>(Budget {
            crowded_per_kib: ONE / 2,
            ..Budget::FREE
        });
        let later = at(10_310);
        for i in [1, 2] {
            d.on_ack(i, later, at(10_280), true);
        }
        d.set_load(1, ONE);
        assert_eq!(
            d.copy_to(later, 0, ms(50), ms(60), 1200, false),
            Verdict::Copy(2)
        );
    }

    #[test]
    fn probes_of_one_silence_are_spaced_out() {
        let mut d = steady::<1>(Budget::FREE);
        let mut times = Vec::new();
        for _ in 0..12 {
            let t = d.next_probe(0).unwrap();
            times.push(t);
            d.on_probe(0, t);
        }
        assert!(times.windows(2).all(|w| w[0] <= w[1]), "{times:?}");
    }
}
