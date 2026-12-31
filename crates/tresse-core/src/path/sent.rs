//! What a path sent and what became of it: records, acknowledgements,
//! losses, and what is given back when the path fails (ADR 0013).

use core::time::Duration;

use tresse_proto::frame::PathStatus;
use tresse_proto::seq;

use super::{LOSS_ONE, Path, PathError, PathState, Transition};
use crate::time::Instant;

/// Smoothing of the loss rate: each resolved packet weighs 1/`LOSS_WEIGHT`.
const LOSS_WEIGHT: u32 = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Fate {
    #[default]
    InFlight,
    /// Sent before the path became suspect: no longer counted in flight, so
    /// probes can still go, but kept so a late acknowledgement resolves it.
    /// Given back only when another path can carry it, or once the path's
    /// own feedback declares it lost.
    Suspended,
    Acked,
    Lost,
}

impl Fate {
    fn pending(self) -> bool {
        matches!(self, Fate::InFlight | Fate::Suspended)
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Sent {
    seq: u32,
    at: Instant,
    bytes: u32,
    fate: Fate,
    /// The caller's tag for a reliable payload: its fate is reported.
    tag: Option<u32>,
    /// Handle of a copy of an unreliable payload kept by the session, to
    /// send it again on another path if this one fails (ADR 0013).
    stash: Option<u32>,
    /// The stashed payload is interactive: sent again once lost.
    resend: bool,
}

/// What became of a tagged (reliable) payload sent on a path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Outcome {
    pub tag: u32,
    pub path_id: u8,
    /// Acknowledged by the peer; otherwise lost, or abandoned with its path,
    /// and to be sent again.
    pub acked: bool,
}

impl<const H: usize, const R: usize> Path<H, R> {
    /// Record a datagram of `bytes` about to be sent; return its `path_seq`.
    /// `data` is false for control packets. Fails closed: nothing is recorded
    /// if the cap forbids the send.
    pub fn on_sent(&mut self, now: Instant, bytes: usize, data: bool) -> Result<u32, PathError> {
        self.record_sent(now, bytes, data, None, None, false)
    }

    /// Like [`Path::on_sent`] for a probe of the datagram size.
    pub fn on_sent_probe(&mut self, now: Instant, bytes: usize) -> Result<u32, PathError> {
        let seq = self.record_sent(now, bytes, false, None, None, false)?;
        // Not data and not in flight: a probe takes no room in the
        // windows, and its fate counts neither as a loss nor as an
        // acknowledgement. Its record only keeps the sequence whole.
        if let Some(p) = self.sent.iter_mut().find(|p| p.seq == seq) {
            p.fate = Fate::Suspended;
            self.in_flight = self.in_flight.saturating_sub(u64::from(p.bytes));
        }
        Ok(seq)
    }

    /// Like [`Path::on_sent`] for a reliable data payload: its fate will be
    /// reported as an [`Outcome`] carrying `tag`. Check
    /// [`Path::has_tag_room`] first.
    pub fn on_sent_tagged(
        &mut self,
        now: Instant,
        bytes: usize,
        tag: u32,
    ) -> Result<u32, PathError> {
        if !self.has_tag_room() {
            return Err(PathError::Full);
        }
        self.record_sent(now, bytes, true, Some(tag), None, false)
    }

    /// Whether one more tagged payload can be tracked: its record must not
    /// push an unresolved tagged record out of the history, and its outcome
    /// must have room.
    pub fn has_tag_room(&self) -> bool {
        self.sent.len() + self.outcomes.len() < H
    }

    /// Next fate of a tagged payload, if any.
    pub fn poll_outcome(&mut self) -> Option<Outcome> {
        self.outcomes.pop()
    }

    /// Like [`Path::on_sent`] for an unreliable data payload whose copy the
    /// session keeps under `stash`: it is handed back by
    /// [`Path::give_back`] if this path fails with it in flight.
    pub fn on_sent_stashed(
        &mut self,
        now: Instant,
        bytes: usize,
        stash: u32,
        resend: bool,
    ) -> Result<u32, PathError> {
        self.record_sent(now, bytes, true, None, Some(stash), resend)
    }

    /// Next interactive payload lost on this path while it stays in
    /// service: the handle of its copy (ADR 0034).
    pub fn poll_resend(&mut self) -> Option<u32> {
        self.resend.pop()
    }

    fn record_sent(
        &mut self,
        now: Instant,
        bytes: usize,
        data: bool,
        tag: Option<u32>,
        stash: Option<u32>,
        resend: bool,
    ) -> Result<u32, PathError> {
        if self.state == PathState::Closed {
            return Err(PathError::Closed);
        }
        if !self.can_send(bytes) {
            return Err(PathError::Amplification);
        }
        if !self.validated {
            self.tx_bytes_unvalidated = self.tx_bytes_unvalidated.saturating_add(bytes as u64);
        }
        if data {
            self.mark_data(now);
        }
        let seq = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1);
        let bytes32 = u32::try_from(bytes).unwrap_or(u32::MAX);
        let evicted = self.sent.push(Sent {
            seq,
            at: now,
            bytes: bytes32,
            fate: Fate::InFlight,
            tag,
            stash,
            resend,
        });
        if tag.is_some() {
            self.pace(now, bytes32, true);
        }
        if let Some(old) = evicted.filter(|p| p.fate.pending()) {
            if old.fate == Fate::InFlight {
                self.in_flight = self.in_flight.saturating_sub(u64::from(old.bytes));
            }
            // Only untagged sends can get here with a full history (tagged
            // ones check `has_tag_room`): report the record pushed out as
            // lost so its payload is sent again.
            if let Some(tag) = old.tag {
                self.outcomes.push(Outcome {
                    tag,
                    path_id: self.id,
                    acked: false,
                });
            }
        }
        self.in_flight = self.in_flight.saturating_add(u64::from(bytes32));
        if data && self.in_flight.saturating_mul(2) >= self.cwnd().min(self.stripe_window()) {
            self.round_full = true;
            self.limited_since_sample = true;
        }
        Ok(seq)
    }

    fn resolve(&mut self, lost: bool) {
        // Fixed-point exponential smoothing over resolved packets.
        self.loss_q16 -= self.loss_q16 / LOSS_WEIGHT;
        if lost {
            self.loss_q16 = (self.loss_q16 + LOSS_ONE / LOSS_WEIGHT).min(LOSS_ONE);
            self.lost_total = self.lost_total.saturating_add(1);
        } else {
            self.acked_total = self.acked_total.saturating_add(1);
        }
    }

    /// A `PATH_STATUS` about this path arrived from the peer.
    pub fn on_status(&mut self, now: Instant, s: &PathStatus) -> Option<Transition> {
        // RTT from the echoed timestamp, minus the time the peer held it.
        let raw = i64::from(now.wire_us().wrapping_sub(s.echo_ts_us) as i32);
        let sample = raw.saturating_sub(i64::from(s.echo_delay_us));
        // A status that waited in our queue during a host pause carries an
        // RTT inflated by the pause; its acknowledgements still count.
        if !self.rx_backlog {
            if s.received > 0 && sample > 0 && sample < 60_000_000 {
                self.rtt_sample(now, Duration::from_micros(sample as u64));
            }
            self.peer_delivery_kbps = s.delivery_rate_kbps;
            self.peer_rel_delay_us = i64::from(s.relative_delay_us);
            if self.peer_rel_delay_us <= self.delay_threshold_us() / 2 {
                self.queue_held_since = None;
            } else if self.queue_held_since.is_none() {
                self.queue_held_since = Some(now);
            }
            self.bandwidth_sample(now, s.delivery_rate_kbps);
        }

        let largest = s.acks.largest;
        let smallest = s.acks.smallest();
        let stale_after = self
            .rtt
            .srtt()
            .saturating_mul(2)
            .saturating_add(self.cfg.feedback_interval);
        let reorder = self.cfg.reorder_threshold;
        // A packet overtaken by later ones is lost only once it is also
        // older than 9/8 RTT (as QUIC): links with jitter reorder, and
        // reordering must not read as loss (ADR 0007).
        let srtt = self.rtt.srtt();
        let reorder_time = srtt.saturating_add((srtt / 8).max(Duration::from_millis(1)));
        let (mut acked, mut lost_n, mut freed) = (0u32, 0u32, 0u64);
        for p in self.sent.iter_mut().filter(|p| p.fate.pending()) {
            if seq::diff(largest, p.seq) < 0 {
                continue; // sent after the largest acknowledged packet
            }
            let lost = if s.acks.contains(p.seq) {
                false
            } else if seq::diff(p.seq, smallest) >= 0 {
                // Inside the reported span and not acknowledged.
                if (seq::diff(largest, p.seq) as u32) < reorder
                    || now.saturating_since(p.at) <= reorder_time
                {
                    continue;
                }
                true
            } else if now.saturating_since(p.at) > stale_after {
                // Below the reported span: lost once clearly stale.
                true
            } else {
                continue;
            };
            let counted = p.fate == Fate::InFlight;
            p.fate = if lost { Fate::Lost } else { Fate::Acked };
            if let Some(tag) = p.tag {
                self.outcomes.push(Outcome {
                    tag,
                    path_id: self.id,
                    acked: !lost,
                });
            }
            if !counted {
                // Sent before the path became suspect: resolved, but says
                // nothing of the path's congestion now.
                continue;
            }
            if lost
                && p.resend
                && let Some(h) = p.stash
            {
                self.resend.push(h);
            }
            freed = freed.saturating_add(u64::from(p.bytes));
            self.pmtu.on_fate(p.bytes as usize, lost);
            if lost {
                lost_n += 1;
            } else {
                acked += 1;
            }
        }
        self.in_flight = self.in_flight.saturating_sub(freed);
        // Interleave losses among acknowledgements so the smoothing does not
        // depend on the order the ring was walked in.
        let total = acked + lost_n;
        for i in 0..total {
            let lost = lost_n > 0
                && (u64::from(i) * u64::from(lost_n)) / u64::from(total)
                    != (u64::from(i + 1) * u64::from(lost_n)) / u64::from(total);
            self.resolve(lost);
        }
        self.trim_sent();

        if self.warmup < self.cfg.warmup_rt {
            self.warmup = if lost_n > 0 { 0 } else { self.warmup + 1 };
        }
        self.evaluate(now)
    }

    /// Drop every record still in flight, tagged ones reported lost,
    /// without counting them in the loss rate.
    pub(super) fn forget_in_flight(&mut self) {
        self.abandon_tagged();
        for p in self.sent.iter_mut() {
            if p.fate.pending() {
                p.fate = Fate::Lost;
            }
        }
        self.in_flight = 0;
        self.trim_sent();
    }

    /// Stop counting what is in flight, but keep it for a late
    /// acknowledgement (see `Fate::Suspended`).
    pub(super) fn suspend_in_flight(&mut self) {
        for p in self.sent.iter_mut() {
            if p.fate == Fate::InFlight {
                p.fate = Fate::Suspended;
            }
        }
        self.in_flight = 0;
    }

    /// Give back the tagged payloads set aside when this path became
    /// suspect, reported not delivered, to be sent on another path. Called
    /// by the session once another path is in service. Unreliable payloads
    /// sent within `max_age` whose copy the session kept are handed to
    /// `reinject`, oldest first, to be sent again on that path (ADR 0013);
    /// older ones, the sender's transport has already given up on.
    pub fn give_back(&mut self, now: Instant, max_age: Duration, mut reinject: impl FnMut(u32)) {
        for p in self.sent.iter_mut() {
            if p.fate != Fate::Suspended {
                continue;
            }
            p.fate = Fate::Lost;
            if let Some(h) = p.stash
                && now.saturating_since(p.at) <= max_age
            {
                reinject(h);
            }
            if let Some(tag) = p.tag {
                self.outcomes.push(Outcome {
                    tag,
                    path_id: self.id,
                    acked: false,
                });
            }
        }
        self.trim_sent();
    }

    fn trim_sent(&mut self) {
        while self.sent.front().is_some_and(|p| !p.fate.pending()) {
            self.sent.pop();
        }
    }

    /// Outcomes of tagged payloads not yet polled.
    pub fn has_outcomes(&self) -> bool {
        !self.outcomes.is_empty()
    }

    /// Report every tagged payload still in flight as not delivered, and stop
    /// counting it in flight. The path went out of service: this is not a
    /// congestion signal, so the loss rate is left as it is (BRIEF 4c).
    pub(super) fn abandon_tagged(&mut self) {
        let mut freed = 0u64;
        for p in self.sent.iter_mut() {
            if !p.fate.pending() {
                continue;
            }
            if let Some(tag) = p.tag {
                if p.fate == Fate::InFlight {
                    freed = freed.saturating_add(u64::from(p.bytes));
                }
                p.fate = Fate::Lost;
                self.outcomes.push(Outcome {
                    tag,
                    path_id: self.id,
                    acked: false,
                });
            }
        }
        self.in_flight = self.in_flight.saturating_sub(freed);
    }

    /// Age of the oldest packet still in flight, if any: the sender-side
    /// signal that feedback has stopped.
    pub fn oldest_in_flight_age(&self, now: Instant) -> Option<Duration> {
        self.sent
            .iter()
            .find(|p| p.fate == Fate::InFlight)
            .map(|p| now.saturating_since(p.at))
    }
}
