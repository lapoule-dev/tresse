//! One path: state machine, validation, anti-amplification, anti-replay,
//! loss and delay measurement, state feedback (BRIEF sections 4 and 5).
//!
//! ```text
//! Probing ──validated + traffic──▶ Active ◀──recovers (warm-up)── Suspect
//!    │                               │                              │  ▲
//!    │                               └──silence / delay shift───────┘  │
//!    │                                                   long silence  │ traffic
//!    │                                                              ▼  │
//!    └──────────────────────── very long silence ──────▶ Closed ◀── Standby
//! ```
//!
//! A path that comes back from `Suspect` or `Standby` returns gradually:
//! control first, bulk after `warmup_bulk` clean feedback rounds, interactive
//! after `warmup_rt` rounds.

use std::collections::VecDeque;
use std::time::Duration;

use tresse_proto::frame::PathStatus;
use tresse_proto::{Class, CompactHeader, seq};

use crate::config::PathConfig;
use crate::packet::{AnyHeader, Authenticated};
use crate::replay::{ReplayWindow, Seen};
use crate::rtt::RttEstimator;
use crate::time::{Instant, micros};

/// Which side opened the path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// The side that chose the remote address (the client towards its PoP).
    /// It is not subject to the amplification cap.
    Initiator,
    /// The side that learnt the remote address from an incoming packet (the
    /// PoP). It sends at most 3× what it received until the path is validated.
    Responder,
}

/// State of a path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PathState {
    Probing,
    Active,
    Suspect,
    Standby,
    Closed,
}

impl PathState {
    /// Whether `self → to` is an edge of the state machine.
    pub fn can_go_to(self, to: PathState) -> bool {
        use PathState::*;
        matches!(
            (self, to),
            (Probing, Active)
                | (Probing, Closed)
                | (Active, Suspect)
                | (Active, Closed)
                | (Suspect, Active)
                | (Suspect, Standby)
                | (Suspect, Closed)
                | (Standby, Active)
                | (Standby, Closed)
        )
    }
}

/// A change of state, reported to the session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Transition {
    pub path_id: u8,
    pub from: PathState,
    pub to: PathState,
    pub at: Instant,
}

/// Errors when sending on a path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathError {
    /// Sending would exceed 3× the bytes received from an unvalidated address.
    Amplification,
    /// The path is closed.
    Closed,
}

/// Outcome of a received packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RxVerdict {
    /// Accepted. `path_seq` is the full number; `gap` means numbers were
    /// skipped, so feedback should be sent now.
    Accept { path_seq: u32, gap: bool },
    /// Already seen or too old: drop silently.
    Replay,
    /// The path is closed: drop silently.
    Closed,
}

/// A control frame the path wants sent, returned by [`Path::poll_transmit`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Need {
    Challenge([u8; 8]),
    Response([u8; 8]),
    Status(PathStatus),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fate {
    InFlight,
    Acked,
    Lost,
}

#[derive(Debug, Clone, Copy)]
struct Sent {
    seq: u32,
    at: Instant,
    bytes: u32,
    fate: Fate,
}

/// One path of a session.
#[derive(Debug)]
pub struct Path {
    id: u8,
    role: Role,
    cfg: PathConfig,
    state: PathState,
    created: Instant,
    warmup: u8,

    // Validation and amplification.
    validated: bool,
    challenge: [u8; 8],
    challenge_sent: Option<Instant>,
    pending_response: Option<[u8; 8]>,
    rx_bytes_unvalidated: u64,
    tx_bytes_unvalidated: u64,

    // Transmit side.
    next_seq: u32,
    sent: VecDeque<Sent>,
    in_flight: u64,
    lost_total: u64,
    acked_total: u64,
    loss_rate: f64,
    peer_delivery_kbps: u32,
    rtt: RttEstimator,

    // Receive side.
    replay: ReplayWindow,
    received: u32,
    last_rx: Option<Instant>,
    interarrival_us: Option<u64>,
    highest_ts_tx: u32,
    highest_rx_at: Instant,
    owd_min: Option<i64>,
    owd_rel_us: i64,
    owd_var_us: u64,
    rx_window_bytes: u64,
    rx_window_start: Instant,
    rx_rate_kbps: u32,
    gap_pending: bool,
    next_status: Instant,
}

impl Path {
    /// Open a path. `challenge` is 8 random bytes from the caller, used to
    /// validate the path.
    pub fn new(id: u8, role: Role, cfg: PathConfig, now: Instant, challenge: [u8; 8]) -> Self {
        let rtt = RttEstimator::new(cfg.initial_rtt);
        Self {
            id,
            role,
            state: PathState::Probing,
            created: now,
            warmup: cfg.warmup_rt,
            validated: false,
            challenge,
            challenge_sent: None,
            pending_response: None,
            rx_bytes_unvalidated: 0,
            tx_bytes_unvalidated: 0,
            next_seq: 0,
            sent: VecDeque::with_capacity(cfg.sent_history.min(4096)),
            in_flight: 0,
            lost_total: 0,
            acked_total: 0,
            loss_rate: 0.0,
            peer_delivery_kbps: 0,
            rtt,
            replay: ReplayWindow::default(),
            received: 0,
            last_rx: None,
            interarrival_us: None,
            highest_ts_tx: 0,
            highest_rx_at: now,
            owd_min: None,
            owd_rel_us: 0,
            owd_var_us: 0,
            rx_window_bytes: 0,
            rx_window_start: now,
            rx_rate_kbps: 0,
            gap_pending: false,
            next_status: now,
            cfg,
        }
    }

    pub fn id(&self) -> u8 {
        self.id
    }

    pub fn state(&self) -> PathState {
        self.state
    }

    pub fn is_validated(&self) -> bool {
        self.validated
    }

    pub fn rtt(&self) -> &RttEstimator {
        &self.rtt
    }

    /// Smoothed loss rate of packets sent on this path, 0–1.
    pub fn loss_rate(&self) -> f64 {
        self.loss_rate
    }

    /// Bytes sent and neither acknowledged nor declared lost.
    pub fn bytes_in_flight(&self) -> u64 {
        self.in_flight
    }

    /// Delivery rate reported by the peer for this path.
    pub fn peer_delivery_kbps(&self) -> u32 {
        self.peer_delivery_kbps
    }

    /// Current one-way delay above the path's minimum, in microseconds.
    pub fn relative_delay_us(&self) -> i64 {
        self.owd_rel_us
    }

    /// Whether this path may carry traffic of `class` now.
    pub fn usable_for(&self, class: Class) -> bool {
        match class {
            Class::Ctrl => self.state != PathState::Closed,
            Class::Bulk => self.state == PathState::Active && self.warmup >= self.cfg.warmup_bulk,
            Class::Rt | Class::Stripe => {
                self.state == PathState::Active && self.warmup >= self.cfg.warmup_rt
            }
        }
    }

    /// Whether `bytes` may be sent now without breaking the amplification cap.
    pub fn can_send(&self, bytes: usize) -> bool {
        if self.state == PathState::Closed {
            return false;
        }
        if self.validated || self.role == Role::Initiator {
            return true;
        }
        self.tx_bytes_unvalidated.saturating_add(bytes as u64)
            <= self.rx_bytes_unvalidated.saturating_mul(3)
    }

    /// Record a datagram of `bytes` about to be sent; return its `path_seq`.
    /// Fails closed: nothing is recorded if the cap forbids the send.
    pub fn on_sent(&mut self, now: Instant, bytes: usize) -> Result<u32, PathError> {
        if self.state == PathState::Closed {
            return Err(PathError::Closed);
        }
        if !self.can_send(bytes) {
            return Err(PathError::Amplification);
        }
        if !self.validated {
            self.tx_bytes_unvalidated = self.tx_bytes_unvalidated.saturating_add(bytes as u64);
        }
        let seq = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1);
        if self.sent.len() >= self.cfg.sent_history
            && let Some(old) = self.sent.pop_front()
            && old.fate == Fate::InFlight
        {
            self.in_flight = self.in_flight.saturating_sub(u64::from(old.bytes));
        }
        let bytes32 = u32::try_from(bytes).unwrap_or(u32::MAX);
        self.sent.push_back(Sent {
            seq,
            at: now,
            bytes: bytes32,
            fate: Fate::InFlight,
        });
        self.in_flight = self.in_flight.saturating_add(u64::from(bytes32));
        Ok(seq)
    }

    /// Full `path_seq` and `ts_tx_us` of a compact header, expanded against
    /// this path's latest values.
    pub fn expand_compact(&self, h: &CompactHeader) -> (u32, u32) {
        let reference = self.replay.highest().unwrap_or(0);
        let path_seq = seq::expand(reference, u32::from(h.path_seq16), 16);
        let ts_units = seq::expand(
            self.highest_ts_tx >> CompactHeader::TS_SHIFT,
            u32::from(h.ts_tx16),
            16,
        );
        (path_seq, ts_units << CompactHeader::TS_SHIFT)
    }

    /// Account for an authenticated packet received on this path.
    pub fn on_packet(
        &mut self,
        now: Instant,
        pkt: &Authenticated<'_>,
    ) -> (RxVerdict, Option<Transition>) {
        if self.state == PathState::Closed {
            return (RxVerdict::Closed, None);
        }
        let (path_seq, ts_tx) = match pkt.header() {
            AnyHeader::Full(h) => (h.path_seq, h.ts_tx_us),
            AnyHeader::Compact(h) => self.expand_compact(h),
        };
        let gap = match self.replay.check(path_seq) {
            Seen::Replay => return (RxVerdict::Replay, None),
            Seen::Late => false,
            Seen::Fresh { gap } => {
                self.highest_ts_tx = ts_tx;
                self.highest_rx_at = now;
                gap > 0
            }
        };
        let wire_len = pkt.wire_len() as u64;
        if !self.validated {
            self.rx_bytes_unvalidated = self.rx_bytes_unvalidated.saturating_add(wire_len);
        }
        self.received = self.received.wrapping_add(1);
        if let Some(last) = self.last_rx {
            let ia = micros(now - last).min(1_000_000);
            self.interarrival_us = Some(match self.interarrival_us {
                None => ia,
                Some(prev) => (prev * 7 + ia) / 8,
            });
        }
        self.last_rx = Some(now);
        self.update_owd(now, ts_tx);
        self.update_rx_rate(now, wire_len);
        if gap {
            self.gap_pending = true;
        }
        let transition = self.evaluate(now);
        (RxVerdict::Accept { path_seq, gap }, transition)
    }

    fn update_owd(&mut self, now: Instant, ts_tx: u32) {
        // Clocks are not synchronised: only variations of the offset matter.
        let offset = i64::from(now.wire_us().wrapping_sub(ts_tx) as i32);
        let min = self.owd_min.map_or(offset, |m| m.min(offset));
        self.owd_min = Some(min);
        let rel = offset - min;
        let step = rel.abs_diff(self.owd_rel_us);
        self.owd_var_us = (self.owd_var_us * 7 + step) / 8;
        self.owd_rel_us = rel;
    }

    fn update_rx_rate(&mut self, now: Instant, bytes: u64) {
        self.rx_window_bytes += bytes;
        let elapsed = micros(now - self.rx_window_start);
        if elapsed >= micros(self.cfg.feedback_interval) * 5 {
            // bytes * 8 / µs = Mbit/s; × 1000 = kbit/s.
            let kbps = self.rx_window_bytes.saturating_mul(8_000) / elapsed.max(1);
            self.rx_rate_kbps = u32::try_from(kbps).unwrap_or(u32::MAX);
            self.rx_window_bytes = 0;
            self.rx_window_start = now;
        }
    }

    /// A `PATH_CHALLENGE` arrived on this path: answer it.
    pub fn on_challenge(&mut self, data: [u8; 8]) {
        self.pending_response = Some(data);
    }

    /// A `PATH_RESPONSE` arrived on this path. Returns whether it validated the path.
    pub fn on_response(&mut self, now: Instant, data: [u8; 8]) -> (bool, Option<Transition>) {
        if self.validated || data != self.challenge || self.challenge_sent.is_none() {
            return (false, None);
        }
        self.validated = true;
        if let Some(sent) = self.challenge_sent {
            self.rtt.update(now - sent);
        }
        (true, self.evaluate(now))
    }

    /// A `PATH_STATUS` about this path arrived from the peer.
    pub fn on_status(&mut self, now: Instant, s: &PathStatus) -> Option<Transition> {
        // RTT from the echoed timestamp, minus the time the peer held it.
        let raw = now.wire_us().wrapping_sub(s.echo_ts_us) as i32;
        let sample = i64::from(raw) - i64::from(s.echo_delay_us);
        if sample > 0 && sample < 60_000_000 && s.received > 0 {
            self.rtt.update(Duration::from_micros(sample as u64));
        }
        self.peer_delivery_kbps = s.delivery_rate_kbps;

        let mut newly_lost = 0u32;
        for p in self.sent.iter_mut().filter(|p| p.fate == Fate::InFlight) {
            let behind = seq::diff(s.highest_seq, p.seq);
            if behind < 0 {
                continue;
            }
            let acked = behind == 0 || (behind <= 64 && s.loss_mask & (1u64 << (behind - 1)) != 0);
            if acked {
                p.fate = Fate::Acked;
                self.acked_total += 1;
                self.loss_rate *= 0.95;
            } else if behind as u32 >= self.cfg.reorder_threshold {
                p.fate = Fate::Lost;
                self.lost_total += 1;
                newly_lost += 1;
                self.loss_rate = self.loss_rate * 0.95 + 0.05;
            } else {
                continue;
            }
            self.in_flight = self.in_flight.saturating_sub(u64::from(p.bytes));
        }
        while self.sent.front().is_some_and(|p| p.fate != Fate::InFlight) {
            self.sent.pop_front();
        }

        if self.warmup < self.cfg.warmup_rt {
            self.warmup = if newly_lost > 0 { 0 } else { self.warmup + 1 };
        }
        self.evaluate(now)
    }

    /// Silence threshold after which the path becomes suspect.
    fn suspect_after(&self) -> Duration {
        let expected = self
            .interarrival_us
            .map_or(self.cfg.feedback_interval, Duration::from_micros)
            .min(self.cfg.feedback_interval);
        (expected * self.cfg.suspect_intervals).max(self.cfg.suspect_floor)
    }

    fn delay_shifted(&self) -> bool {
        let threshold = micros(self.cfg.delay_shift).max(self.owd_var_us.saturating_mul(4));
        self.owd_rel_us > threshold as i64
    }

    /// Recompute the state; return the transition if it changed.
    fn evaluate(&mut self, now: Instant) -> Option<Transition> {
        use PathState::*;
        let silence = now - self.last_rx.unwrap_or(self.created);
        let silent = self.last_rx.is_none() || silence > self.suspect_after();
        let next = if silence > self.cfg.close_after {
            Closed
        } else {
            match self.state {
                Probing if self.validated && self.last_rx.is_some() => Active,
                Probing => Probing,
                Active if silent || self.delay_shifted() => Suspect,
                Active => Active,
                Suspect if !silent && !self.delay_shifted() => {
                    self.warmup = 0;
                    Active
                }
                Suspect if silence > self.cfg.standby_after => Standby,
                Suspect => Suspect,
                Standby if !silent => {
                    self.warmup = 0;
                    Active
                }
                Standby => Standby,
                Closed => Closed,
            }
        };
        if next == self.state {
            return None;
        }
        debug_assert!(self.state.can_go_to(next));
        let t = Transition {
            path_id: self.id,
            from: self.state,
            to: next,
            at: now,
        };
        self.state = next;
        Some(t)
    }

    /// Next instant at which [`Path::on_timeout`] or [`Path::poll_transmit`]
    /// has something to do.
    pub fn poll_timeout(&self) -> Option<Instant> {
        if self.state == PathState::Closed {
            return None;
        }
        let base = self.last_rx.unwrap_or(self.created);
        let mut t = self.status_due_at();
        let mut consider = |d: Duration| {
            let at = base + d;
            if at < t {
                t = at;
            }
        };
        match self.state {
            PathState::Active => consider(self.suspect_after() + Duration::from_micros(1)),
            PathState::Suspect => consider(self.cfg.standby_after + Duration::from_micros(1)),
            _ => {}
        }
        consider(self.cfg.close_after + Duration::from_micros(1));
        if !self.validated {
            let at = self
                .challenge_sent
                .map_or(self.created, |s| s + self.cfg.challenge_interval);
            t = t.min(at);
        }
        Some(t)
    }

    fn status_due_at(&self) -> Instant {
        if self.gap_pending {
            return Instant::ZERO;
        }
        self.next_status
    }

    /// Let time pass: re-evaluate the state.
    pub fn on_timeout(&mut self, now: Instant) -> Option<Transition> {
        if self.state == PathState::Closed {
            return None;
        }
        self.evaluate(now)
    }

    /// Next control frame this path needs sent, if any. Call until `None`.
    pub fn poll_transmit(&mut self, now: Instant) -> Option<Need> {
        if self.state == PathState::Closed {
            return None;
        }
        if let Some(data) = self.pending_response.take() {
            return Some(Need::Response(data));
        }
        if !self.validated
            && self
                .challenge_sent
                .is_none_or(|s| now >= s + self.cfg.challenge_interval)
        {
            self.challenge_sent = Some(now);
            return Some(Need::Challenge(self.challenge));
        }
        if self.gap_pending || now >= self.next_status {
            self.gap_pending = false;
            let interval = match self.state {
                PathState::Standby => self.cfg.probe_interval,
                _ => self.cfg.feedback_interval,
            };
            self.next_status = now + interval;
            return Some(Need::Status(self.build_status(now)));
        }
        None
    }

    fn build_status(&self, now: Instant) -> PathStatus {
        PathStatus {
            path_id: self.id,
            highest_seq: self.replay.highest().unwrap_or(0),
            loss_mask: self.replay.loss_mask(),
            received: self.received,
            echo_ts_us: self.highest_ts_tx,
            echo_delay_us: u32::try_from(micros(now - self.highest_rx_at)).unwrap_or(u32::MAX),
            delivery_rate_kbps: self.rx_rate_kbps,
            relative_delay_us: i32::try_from(self.owd_rel_us).unwrap_or(i32::MAX),
        }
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
        self.state = PathState::Closed;
        Some(t)
    }

    /// Age of the oldest packet still in flight, if any: the sender-side
    /// signal that feedback has stopped.
    pub fn oldest_in_flight_age(&self, now: Instant) -> Option<Duration> {
        self.sent
            .iter()
            .find(|p| p.fate == Fate::InFlight)
            .map(|p| now - p.at)
    }

    /// Counters for logs and reports: (acked, lost) packets since the path opened.
    pub fn counters(&self) -> (u64, u64) {
        (self.acked_total, self.lost_total)
    }
}
