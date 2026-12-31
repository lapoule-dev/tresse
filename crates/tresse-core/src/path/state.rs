//! The state machine: when a path is suspect, and when it is back.

use core::time::Duration;

use super::{Path, PathState, Transition};
use crate::law::{ONE, UNIT};
use crate::time::{Instant, micros};

impl<const H: usize, const R: usize> Path<H, R> {
    /// Longest interval the peer may leave between two packets on this path:
    /// its feedback cadence, the unit silences are counted in. Shorter
    /// gaps between data packets are not learnt from: a peer that only
    /// sends feedback, or whose data pauses, would be declared suspect
    /// wrongly.
    fn expected_interval(&self, now: Instant) -> Duration {
        if self.is_active(now) {
            self.cfg.feedback_interval
        } else {
            self.cfg.idle_feedback_interval
        }
    }

    /// `units` of 1/[`UNIT`] of the cadence the peer follows now.
    fn cadences(&self, now: Instant, units: u64) -> Duration {
        let us = micros(self.expected_interval(now));
        Duration::from_micros(us.saturating_mul(units) / UNIT)
    }

    /// Silence after which the path becomes suspect.
    pub(super) fn suspect_after(&self, now: Instant) -> Duration {
        self.cadences(now, self.suspect_from)
    }

    /// The silence now, in 1/1024 of the interval between two reports the
    /// peer follows: what silences of paths at different cadences compare
    /// by.
    pub fn silence_in_reports(&self, now: Instant) -> u64 {
        let cadence = micros(self.expected_interval(now)).max(1);
        micros(self.silence(now)).saturating_mul(UNIT) / cadence
    }

    /// The same for a suspect path: at least the silence that makes it
    /// suspect, as a path may be suspect for its delay.
    pub fn silence_judged(&self, now: Instant) -> u64 {
        self.silence_in_reports(now).max(self.suspect_from)
    }

    /// Whether the peer was ever heard on this path.
    pub fn heard(&self) -> bool {
        self.last_rx.is_some()
    }

    /// Read the threshold again from the silences seen: the shortest one
    /// that would last as long again as a return to service takes with a
    /// probability of `suspect_pct`.
    pub(super) fn learn_thresholds(&mut self) {
        let back = u64::from(self.cfg.warmup_rt).max(1) * UNIT;
        let p = ONE / 100 * self.cfg.suspect_pct.min(100);
        self.suspect_from = self.silences.doubtful_from(back, p);
    }

    /// A packet arrives at `now`: learn the silence it ends. To be called
    /// before the packet changes anything.
    pub(super) fn learn_silence(&mut self, now: Instant) {
        let Some(last) = self.last_rx else { return };
        if core::mem::take(&mut self.common_silence) {
            return;
        }
        if self.resumed_at.is_some_and(|r| r > last) {
            return; // Our own pause.
        }
        let gap = micros(now.saturating_since(last));
        let window = self.cfg.active_window;
        let was_active = self.last_data.is_some_and(|d| last <= d + window);
        let failed = matches!(self.state, PathState::Suspect | PathState::Standby);
        // A path that went idle meanwhile changed cadence: nothing learnt.
        let cadence = match (was_active, self.is_active(now) || failed) {
            (true, true) if self.active_since <= last => self.cfg.feedback_interval,
            (false, false) => self.cfg.idle_feedback_interval,
            _ => return,
        };
        let x = gap.saturating_mul(UNIT) / micros(cadence).max(1);
        if x >= UNIT {
            self.silences.record(x);
            self.learn_thresholds();
        }
    }

    /// The session found every path silent at once.
    pub fn note_common_silence(&mut self) {
        self.common_silence = true;
    }

    /// When a path out of service is probed again: once its silence had one
    /// chance in `probe_share` to end.
    pub(super) fn next_probe_in(&self, now: Instant) -> Duration {
        let cadence = micros(self.cfg.feedback_interval).max(1);
        let silent = micros(now.saturating_since(self.last_rx.unwrap_or(self.created)));
        let x = silent.saturating_mul(UNIT) / cadence;
        let most = micros(self.cfg.idle_feedback_interval).saturating_mul(UNIT) / cadence;
        let wait = self
            .silences
            .one_chance_in(x, self.cfg.probe_share, most)
            .max(UNIT);
        Duration::from_micros(wait.saturating_mul(cadence) / UNIT)
    }

    /// Silence measured from the later of the last reception and the start of
    /// activity, so a path waking from idle is not judged on idle silence.
    pub fn silence(&self, now: Instant) -> Duration {
        let mut since = self.last_rx.unwrap_or(self.created);
        if self.is_active(now) && self.active_since > since {
            since = self.active_since;
        }
        // Our own pause is no silence of the peer: what it sent meanwhile
        // may wait unread. It gets a full window from the resumption.
        if let Some(r) = self.resumed_at
            && r > since
        {
            since = r;
        }
        now.saturating_since(since)
    }

    /// The host was paused from `since` and runs again at `now` (it called
    /// back much later than asked). Silence is counted again from `now`,
    /// and packets that would have arrived meanwhile neither move the
    /// delay, the receive rate nor the RTT: they measure the pause.
    pub fn on_host_resume(&mut self, since: Instant, now: Instant) {
        let _ = since;
        self.resumed_at = Some(now);
    }

    /// Recompute the state; return the transition if it changed.
    pub(super) fn evaluate(&mut self, now: Instant) -> Option<Transition> {
        use PathState::*;
        let since_rx = now.saturating_since(self.last_rx.unwrap_or(self.created));
        let silent = self.last_rx.is_none() || self.silence(now) > self.suspect_after(now);
        // Leaving Suspect or Standby needs fresh evidence: a packet received
        // after the path became suspect. Becoming idle meanwhile raises the
        // silence threshold, which alone must never revive a dead path.
        let heard_since_suspect = self.last_rx.is_some_and(|t| t > self.suspect_since);
        let next = if since_rx > self.cfg.close_after {
            Closed
        } else {
            match self.state {
                Probing if self.validated && self.last_rx.is_some() => Active,
                Probing => Probing,
                Active if silent || self.delay_shifted() => Suspect,
                Active => Active,
                Suspect if heard_since_suspect && !silent && self.delay_settled() => Active,
                Suspect if now.saturating_since(self.suspect_since) > self.cfg.standby_after => {
                    Standby
                }
                Suspect => Suspect,
                Standby if heard_since_suspect && !silent => Active,
                Standby => Standby,
                Closed => Closed,
            }
        };
        if next == self.state {
            return None;
        }
        if !self.state.can_go_to(next) {
            return None; // unreachable by construction; never panic
        }
        if matches!(next, Standby | Closed) {
            // Given up: what this path still carries is given back at once,
            // to be sent on the others (reinjection), copies included.
            self.forget_in_flight();
        } else if self.state == Active && next == Suspect {
            // Perhaps only a pause, of the peer or of the link: what is in
            // flight is set aside, not given back. It stops counting in
            // flight, so probes can go and the path be judged again; a late
            // acknowledgement still resolves it. The session gives it back
            // as soon as another path can carry it (`give_back`).
            self.suspend_in_flight();
        }
        match (self.state, next) {
            (_, Suspect) => self.suspect_since = now,
            (Standby, Active) => {
                // Back in service, perhaps a different link or cell: what
                // was measured before says little. Measure again, from
                // scratch, rather than carry a stale loss rate, bandwidth
                // or minimum RTT for their whole windows.
                self.warmup = 0;
                self.startup = true;
                self.draining = false;
                self.full_bw_kbps = 0;
                self.plateau_rounds = 0;
                self.loss_q16 = 0;
                self.bandwidth_kbps = 0;
                self.min_rtt_us = 0;
                // What was in flight before will not be acknowledged: left
                // counted, it would fill the probe budget and keep the path
                // from being re-evaluated.
                self.forget_in_flight();
            }
            _ => {}
        }
        let t = Transition {
            path_id: self.id,
            from: self.state,
            to: next,
            at: now,
        };
        self.state = next;
        Some(t)
    }

    /// Close the path now.
    pub fn close(&mut self, now: Instant) -> Option<Transition> {
        if self.state == PathState::Closed {
            return None;
        }
        let t = Transition {
            path_id: self.id,
            from: self.state,
            to: PathState::Closed,
            at: now,
        };
        self.abandon_tagged();
        self.state = PathState::Closed;
        Some(t)
    }
}
