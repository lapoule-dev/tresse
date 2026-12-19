//! How much a path may carry: congestion window, striped window, pacing,
//! probe budgets, and the bandwidth and RTT samples they rest on
//! (ADR 0007, 0009, 0021).

use core::time::Duration;

use super::{LOSS_ONE, Path, PathState};
use crate::time::{Instant, micros};

impl<const H: usize, const R: usize> Path<H, R> {
    /// Congestion window, bytes: `cwnd_gain` × estimated bandwidth × (minimum
    /// RTT + feedback interval), at least `min_cwnd` (ADR 0007). Bytes are
    /// acknowledged by `PATH_STATUS`, so they stay in flight up to one
    /// feedback interval longer than the RTT.
    pub fn cwnd(&self) -> u64 {
        let floor = u64::from(self.cfg.min_cwnd);
        if self.bandwidth_kbps == 0 || self.min_rtt_us == 0 {
            return floor;
        }
        let span = self
            .min_rtt_us
            .saturating_add(micros(self.cfg.feedback_interval));
        // kbit/s × µs / 8000 = bytes.
        let bdp = u64::from(self.bandwidth_kbps).saturating_mul(span) / 8_000;
        let gain_pct = if self.startup {
            self.cfg.startup_gain_pct
        } else {
            self.cfg.cwnd_gain.saturating_mul(100)
        };
        (bdp.saturating_mul(u64::from(gain_pct)) / 100).max(floor)
    }

    /// Window for striped payloads, bytes (ADR 0021). Before any measure,
    /// `min_cwnd`. Then one bandwidth-delay product, plus the window gain's
    /// excess capped at half the delay paths are judged by at the measured
    /// rate: a queue that cannot alone make the path look failing. At
    /// least `stripe_min_window`, so losses not yet detected, which stay in
    /// flight, do not close it on a slow, lossy path. What does not fit
    /// waits in the relay's ingress queue (FQ-CoDel), not in the path's.
    pub fn stripe_window(&self) -> u64 {
        self.paced_window(self.cfg.cwnd_gain.saturating_mul(100))
    }

    /// Window for tagged payloads (streams), bytes: as
    /// [`Path::stripe_window`], with a smaller gain. Both count the same
    /// bytes in flight, so the difference is room a download cannot take
    /// from a video next to it (ADR 0034).
    pub fn tagged_window(&self) -> u64 {
        self.paced_window(self.cfg.tagged_gain_pct)
    }

    /// One bandwidth-delay product, plus the excess of the gain within the
    /// delay budget.
    fn paced_window(&self, steady_gain_pct: u32) -> u64 {
        if self.bandwidth_kbps == 0 || self.min_rtt_us == 0 {
            return u64::from(self.cfg.min_cwnd);
        }
        let budget_us = self.delay_threshold_us() / 2;
        let span = self
            .min_rtt_us
            .saturating_add(micros(self.cfg.feedback_interval));
        let bdp = u64::from(self.bandwidth_kbps).saturating_mul(span) / 8_000;
        let gain_pct = if self.startup {
            self.cfg.startup_gain_pct
        } else {
            steady_gain_pct
        };
        let excess = bdp.saturating_mul(u64::from(gain_pct.saturating_sub(100))) / 100;
        let budget = u64::try_from(budget_us).unwrap_or(0);
        let cap = u64::from(self.bandwidth_kbps).saturating_mul(budget) / 8_000;
        bdp.saturating_add(excess.min(cap))
            .max(u64::from(self.cfg.stripe_min_window))
    }

    /// Whether a striped payload of `bytes` fits the path now: within
    /// [`Path::stripe_window`], and while the queue the peer measures
    /// towards it stays within the budget. The window rests on the minimum
    /// RTT, which the reverse direction's queue can inflate for its whole
    /// span; the peer's measure is the queue itself.
    pub fn has_stripe_room(&self, now: Instant, bytes: usize) -> bool {
        self.bytes_in_flight().saturating_add(bytes as u64) <= self.stripe_window()
            && self.stripe_queue_clear(now)
    }

    /// Whether a tagged payload of `bytes` fits in [`Path::tagged_window`].
    pub fn has_tagged_room(&self, bytes: usize) -> bool {
        self.bytes_in_flight().saturating_add(bytes as u64) <= self.tagged_window()
    }

    /// The queue half of [`Path::has_stripe_room`]. A queue of ours drains
    /// within its own length once the path is passed over. A reading that
    /// stays high for an eighth of `delay_rebase` while it is, is not a
    /// queue this sender fills: a longer route, or a floor not yet moved
    /// (ADR 0023). The path is then used again.
    pub fn stripe_queue_clear(&self, now: Instant) -> bool {
        self.queue_held_since
            .is_none_or(|since| now.saturating_since(since) > self.cfg.delay_rebase / 8)
    }

    /// Account a striped payload in the pace (tagged ones are on their own).
    /// It catches up no late timer: a flow of datagrams follows its own
    /// clock, and the burst would only build a queue.
    pub(crate) fn pace_stripe(&mut self, now: Instant, bytes: usize) {
        self.pace(now, u32::try_from(bytes).unwrap_or(u32::MAX), false);
    }

    /// Whether the path is in start-up (ADR 0007).
    pub fn in_startup(&self) -> bool {
        self.startup
    }

    /// End of a round of `min RTT + feedback interval` (at least two
    /// feedback intervals): decide start-up from the bandwidth estimate.
    /// Rounds where the sender did not fill half the window say nothing
    /// about the link (the sender was idle or limited itself).
    fn end_round(&mut self, now: Instant) {
        if now < self.round_end {
            return;
        }
        let span = Duration::from_micros(self.min_rtt_us)
            .saturating_add(self.cfg.feedback_interval)
            .max(self.cfg.feedback_interval.saturating_mul(2));
        self.round_end = now + span;
        let full = core::mem::take(&mut self.round_full);
        if !full {
            return;
        }
        let bw = self.bandwidth_kbps;
        // The windowed maximum can fall (link slower): compare with it.
        self.full_bw_kbps = self.full_bw_kbps.min(bw);
        let grown = u64::from(bw) * 100
            >= u64::from(self.full_bw_kbps) * u64::from(self.cfg.startup_growth_pct);
        if grown && bw > 0 {
            // Still growing: (back) in start-up. A later rise of demand
            // above the plateau starts it again.
            self.full_bw_kbps = bw;
            self.plateau_rounds = 0;
            self.startup = true;
        } else {
            self.plateau_rounds = self.plateau_rounds.saturating_add(1);
            // Loss above 2 % in a full round: the bottleneck queue
            // overflows, the capacity is reached (as BBRv2).
            if self.startup
                && (self.plateau_rounds >= self.cfg.startup_rounds || self.loss_q16 > LOSS_ONE / 50)
            {
                self.startup = false;
                self.draining = true;
            }
        }
    }

    /// Pacing gains of the probing cycle, percent.
    const CYCLE: [u32; 8] = [125, 75, 100, 100, 100, 100, 100, 100];

    /// Rate at which tagged payloads are paced now, kbit/s (0: not paced,
    /// before any bandwidth estimate: the window floor bounds the burst).
    pub fn pacing_rate_kbps(&self) -> u32 {
        let bw = u64::from(self.bandwidth_kbps);
        let pct = if self.startup {
            u64::from(self.cfg.startup_pacing_pct)
        } else if self.draining {
            // The inverse of the start-up gain.
            10_000 / u64::from(self.cfg.startup_pacing_pct.max(1))
        } else {
            let i = usize::from(self.cycle_phase) % Self::CYCLE.len();
            u64::from(Self::CYCLE.get(i).copied().unwrap_or(100))
        };
        let rate = bw.saturating_mul(pct) / 100;
        let rate = if self.startup {
            // Before the estimate means anything, the window floor per RTT
            // (the burst the window allows anyway), so start-up measures
            // the link rather than its own slow start.
            let rtt = match self.min_rtt_us {
                0 => micros(self.rtt.srtt()),
                r => r,
            }
            .max(1_000);
            let floor = u64::from(self.cfg.min_cwnd).saturating_mul(8_000) / rtt;
            rate.max(floor)
        } else {
            rate
        };
        u32::try_from(rate).unwrap_or(u32::MAX)
    }

    /// Whether the pace allows a tagged payload now.
    pub fn pacing_ready(&self, now: Instant) -> bool {
        self.pacing_rate_kbps() == 0 || self.paced_until <= now + self.cfg.pacing_quantum
    }

    /// When the pace next allows a tagged payload, if it does not now.
    pub fn pacing_release(&self, now: Instant) -> Option<Instant> {
        if self.pacing_ready(now) {
            return None;
        }
        let ahead = self.paced_until.saturating_since(now);
        Some(now + ahead.saturating_sub(self.cfg.pacing_quantum))
    }

    /// The sender had more to send than this path allowed: the rounds that
    /// follow tell what the link can carry (see `end_round`).
    pub fn note_limited(&mut self, now: Instant) {
        self.round_full = true;
        self.limited_since_sample = true;
        self.pace_held |= !self.pacing_ready(now);
    }

    /// Account a payload of `bytes` in the pace, and move the phases.
    /// `catch_up`: make up for the timer that woke the sender late.
    pub(super) fn pace(&mut self, now: Instant, bytes: u32, catch_up: bool) {
        let bdp = u64::from(self.bandwidth_kbps).saturating_mul(
            self.min_rtt_us
                .saturating_add(micros(self.cfg.feedback_interval)),
        ) / 8_000;
        if self.draining && self.in_flight <= bdp {
            self.draining = false;
            self.cycle_phase = 0;
            self.cycle_start = now;
        }
        let phase = Duration::from_micros(self.min_rtt_us).max(Duration::from_millis(10));
        if !self.startup && !self.draining && now.saturating_since(self.cycle_start) >= phase {
            self.cycle_phase = (self.cycle_phase + 1) % Self::CYCLE.len() as u8;
            self.cycle_start = now;
        }
        let rate = u64::from(self.pacing_rate_kbps());
        if rate == 0 {
            return;
        }
        // bits / (kbit/s) = ms; × 1000 = µs.
        let us = u64::from(bytes).saturating_mul(8_000) / rate;
        // Held by the pace, the sender waits for a timer, and timers fire
        // late: it goes on from where the pace stood, so the time missed is
        // caught up. Dropping it makes the link carry less than the pace,
        // that shortfall becomes the next bandwidth estimate, and the rate
        // falls without end on an idle link. A sender the pace did not hold
        // had nothing to send: it earns no burst. Nor does a delay of a
        // feedback interval or more, a pause rather than a late timer.
        let behind = now.saturating_since(self.paced_until);
        self.pace_held &= self.paced_until < now && behind < self.cfg.feedback_interval;
        let from = if catch_up && self.pace_held {
            self.paced_until
        } else {
            self.paced_until.max(now)
        };
        self.paced_until = from + Duration::from_micros(us);
    }

    /// Whether this path, back in service and warming up, may carry `bytes`
    /// more of tagged data as a probe (see `PathConfig::probe_bytes`).
    pub fn can_probe(&self, bytes: usize) -> bool {
        self.state == PathState::Active
            && self.warmup < self.cfg.warmup_bulk
            && self.validated
            && self.bytes_in_flight().saturating_add(bytes as u64)
                <= u64::from(self.cfg.probe_bytes)
    }

    /// Whether this suspect path may carry `bytes` more of tagged data as a
    /// probe when no path is in service: something must be sent for fresh
    /// feedback to come back, or a session whose paths are all suspect
    /// would wait for good. Bounded like any probe.
    pub fn can_rescue(&self, bytes: usize) -> bool {
        self.state == PathState::Suspect
            && self.validated
            && self.bytes_in_flight().saturating_add(bytes as u64)
                <= u64::from(self.cfg.probe_bytes)
    }

    /// Whether this path may carry `bytes` more of shadow copies: copies of
    /// tagged payloads sent on another path, which make a warming-up or
    /// suspect path receive data, and so feedback at the fast cadence,
    /// without anything depending on it (see `PathConfig::probe_bytes`).
    pub fn can_shadow(&self, bytes: usize) -> bool {
        let warming = self.state == PathState::Active && self.warmup < self.cfg.warmup_bulk;
        (warming || self.state == PathState::Suspect)
            && self.validated
            && self.can_send(bytes)
            && self.bytes_in_flight().saturating_add(bytes as u64)
                <= u64::from(self.cfg.probe_bytes)
    }

    /// Whether `bytes` more of bulk traffic fit in the congestion window.
    /// Interactive and control traffic do not ask: they always go.
    pub fn has_room(&self, bytes: usize) -> bool {
        self.bytes_in_flight().saturating_add(bytes as u64) <= self.cwnd()
    }

    /// Estimated bandwidth of the path, kbit/s (0 before any report).
    pub fn bandwidth_kbps(&self) -> u32 {
        self.bandwidth_kbps
    }

    pub(super) fn rtt_sample(&mut self, now: Instant, sample: Duration) {
        self.rtt.update(sample);
        let us = micros(sample).max(1);
        self.last_rtt_us = us;
        let expired = now.saturating_since(self.min_rtt_at) >= self.cfg.min_rtt_window;
        if self.min_rtt_us == 0 || us <= self.min_rtt_us || expired {
            self.min_rtt_us = us;
            self.min_rtt_at = now;
        }
    }

    pub(super) fn bandwidth_sample(&mut self, now: Instant, kbps: u32) {
        let expired = now.saturating_since(self.bandwidth_at) >= self.cfg.bandwidth_window;
        // A queue is building (the last RTT is well above the minimum)
        // while the link delivers less than the estimate: the capacity
        // fell (fading, cell load). Follow it down at once instead of
        // pacing at a stale maximum for the whole window.
        let queue = self.last_rtt_us.saturating_sub(self.min_rtt_us);
        let queued = self.min_rtt_us > 0
            && queue
                > (self.min_rtt_us / 2).max(micros(self.cfg.feedback_interval).saturating_mul(2));
        let fell = self.cfg.follow_drops
            && !self.startup
            && queued
            && kbps > 0
            && kbps < self.bandwidth_kbps;
        // An application-limited sample measures the sender, not the link:
        // it may raise the estimate, never replace it once the window
        // expired (BBRv3 §5.5.4: the filter advances only on samples that
        // are not application-limited). A flow that sends little on a path
        // keeps the capacity last measured there, which it needs the moment
        // another path fails.
        let app_limited = !core::mem::take(&mut self.limited_since_sample);
        let expired = expired && !app_limited;
        if kbps >= self.bandwidth_kbps || expired {
            self.bandwidth_kbps = kbps;
            self.bandwidth_at = now;
        } else if fell {
            // At most a quarter per sample: a single short dip of the
            // delivery rate (a burst of loss) must not halve the pace.
            self.bandwidth_kbps = kbps.max(self.bandwidth_kbps - self.bandwidth_kbps / 4);
            self.bandwidth_at = now;
        }
        self.end_round(now);
    }
}
