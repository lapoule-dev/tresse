//! The control frames a path sends, and when: validation, feedback
//! cadence (ADR 0001), search of the datagram size (ADR 0032).

use core::time::Duration;

use tresse_proto::frame::PathStatus;

use super::{CONTROL_PACKET_BUDGET, Need, Path, PathState, Transition};
use crate::pmtu::Pmtu;
use crate::time::{Instant, micros};

/// Loss (Q16) from which a path counts as lossy for the search of its
/// datagram size: 1 %.
const LOSSY_Q16: u32 = 655;

impl<const H: usize, const R: usize> Path<H, R> {
    /// A `PATH_CHALLENGE` arrived on this path: answer it.
    pub fn on_challenge(&mut self, data: [u8; 8]) {
        self.pending_response = Some(data);
    }

    /// A `PATH_RESPONSE` arrived on this path. Returns whether it validated the path.
    pub fn on_response(&mut self, now: Instant, data: [u8; 8]) -> (bool, Option<Transition>) {
        let Some(sent) = self.challenge_sent else {
            return (false, None);
        };
        if self.validated || data != self.challenge {
            return (false, None);
        }
        self.validated = true;
        self.rtt_sample(now, now.saturating_since(sent));
        (true, self.evaluate(now))
    }

    fn status_interval(&self, now: Instant) -> Duration {
        if self.state == PathState::Standby {
            return if self.session_busy(now) {
                self.next_probe_in(now)
            } else {
                self.cfg.idle_feedback_interval
            };
        }
        // A path back from standby earns its return report by report
        // (`warmup`): while the session has traffic for it, they go at the
        // fast cadence, or the return would take as many idle intervals.
        let returning = self.warmup < self.cfg.warmup_rt && self.session_busy(now);
        if self.is_active(now) || returning {
            self.cfg.feedback_interval
        } else {
            self.cfg.idle_feedback_interval
        }
    }

    fn session_busy(&self, now: Instant) -> bool {
        self.session_data
            .is_some_and(|t| now.saturating_since(t) <= self.cfg.active_window)
    }

    /// The session sent or received data, on whatever path. A standby path
    /// then probes as its outage tells (`next_probe_in`) rather than at the
    /// idle cadence: when every path in service fails, the one that comes
    /// back first is found within a share of the outage, not a second
    /// later.
    pub fn note_session_data(&mut self, now: Instant) {
        if self.state == PathState::Standby && !self.session_busy(now) {
            self.next_status = self.next_status.min(now + self.next_probe_in(now));
        }
        self.session_data = Some(now);
    }

    /// Next instant at which [`Path::on_timeout`] or [`Path::poll_transmit`]
    /// has something to do.
    pub fn poll_timeout(&self, now: Instant) -> Option<Instant> {
        if self.state == PathState::Closed {
            return None;
        }
        let tick = Duration::from_micros(1);
        // Every deadline below is one that `on_timeout` or `poll_transmit`
        // acts on and moves; one left in the past would have the host call
        // back at once, again and again, and spin.
        let base = self.last_rx.unwrap_or(self.created);
        let mut t = base + self.cfg.close_after + tick;
        // Control frames held back by the amplification cap wait for the
        // next datagram received, not for a deadline.
        let can_send = self.can_send(CONTROL_PACKET_BUDGET);
        if can_send && (self.pending_response.is_some() || self.pending_mtu_ack.is_some()) {
            t = now;
        } else if can_send && self.last_rx.is_some() {
            // Statuses go only once the peer was heard.
            t = t.min(if self.gap_pending {
                now
            } else {
                self.next_status
            });
        }
        match self.state {
            PathState::Active => {
                let left = self.suspect_after(now).saturating_sub(self.silence(now));
                t = t.min(now + left + tick);
                if can_send
                    && self.validated
                    && let Some(at) = self.pmtu.deadline()
                {
                    t = t.min(at.max(now));
                }
            }
            PathState::Suspect => t = t.min(self.suspect_since + self.cfg.standby_after + tick),
            _ => {}
        }
        if let Some(last) = self.last_data
            && last + self.cfg.active_window >= now
        {
            // The end of the active window changes the expected cadence.
            t = t.min(last + self.cfg.active_window + tick);
        }
        if !self.validated && can_send {
            let at = self
                .challenge_sent
                .map_or(self.created, |s| s + self.cfg.challenge_interval);
            t = t.min(at);
        }
        Some(t)
    }

    /// Let time pass: re-evaluate the state.
    pub fn on_timeout(&mut self, now: Instant) -> Option<Transition> {
        if self.state == PathState::Closed {
            return None;
        }
        self.evaluate(now)
    }

    /// Next control frame this path needs sent, if any. Call until `None`.
    ///
    /// Nothing is returned while the amplification cap would refuse a control
    /// packet: a need is never consumed without being sendable.
    pub fn poll_transmit(&mut self, now: Instant) -> Option<Need> {
        if self.state == PathState::Closed || !self.can_send(CONTROL_PACKET_BUDGET) {
            return None;
        }
        if let Some(data) = self.pending_response.take() {
            return Some(Need::Response(data));
        }
        if let Some((id, size)) = self.pending_mtu_ack.take() {
            return Some(Need::MtuAck { id, size });
        }
        if !self.validated
            && self
                .challenge_sent
                .is_none_or(|s| now >= s + self.cfg.challenge_interval)
        {
            self.challenge_sent = Some(now);
            return Some(Need::Challenge(self.challenge));
        }
        // A status only makes sense once something was received.
        if self.last_rx.is_some() && (self.gap_pending || now >= self.next_status) {
            self.gap_pending = false;
            self.rx_since_status = 0;
            self.next_status = now + self.status_interval(now);
            return self.build_status(now).map(Need::Status);
        }
        // The datagram size is searched on a path in service only: a
        // suspect path loses probes for other reasons.
        if self.validated && self.state == PathState::Active && self.pmtu.due(now) {
            self.pmtu.start(now);
            let lossy = self.loss_q16() >= LOSSY_Q16;
            return self
                .pmtu
                .poll(now, self.mtu_timeout(), lossy)
                .map(Need::MtuProbe);
        }
        None
    }

    /// How long a probe's answer is waited for: a few round trips.
    fn mtu_timeout(&self) -> Duration {
        self.rtt
            .srtt()
            .saturating_mul(3)
            .saturating_add(Duration::from_millis(50))
            .clamp(Duration::from_millis(100), Duration::from_secs(2))
    }

    /// Largest datagram this path may be given (ADR 0032).
    pub fn mtu(&self) -> usize {
        self.pmtu.limit()
    }

    /// The search of this path's datagram size.
    pub fn pmtu(&self) -> &Pmtu {
        &self.pmtu
    }

    /// A probe arrived in a datagram of `size` bytes: answer it.
    pub fn on_mtu_probe(&mut self, id: u16, size: usize) {
        self.pending_mtu_ack = Some((id, u16::try_from(size).unwrap_or(u16::MAX)));
    }

    /// The peer answered a probe.
    pub fn on_mtu_ack(&mut self, now: Instant, id: u16, size: u16) {
        self.pmtu.on_ack(now, id, size);
    }

    fn build_status(&self, now: Instant) -> Option<PathStatus> {
        Some(PathStatus {
            path_id: self.id,
            acks: self.rx_ranges.to_ack()?,
            received: self.received,
            echo_ts_us: self.highest_ts_tx,
            echo_delay_us: u32::try_from(micros(now.saturating_since(self.highest_rx_at)))
                .unwrap_or(u32::MAX),
            delivery_rate_kbps: self.rx_rate_kbps,
            relative_delay_us: i32::try_from(self.owd_rel_us).unwrap_or(i32::MAX),
        })
    }
}
