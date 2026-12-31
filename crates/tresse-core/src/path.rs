//! One path: state machine, validation, anti-amplification, anti-replay,
//! loss and delay measurement, state feedback (BRIEF sections 4 and 5).
//!
//! ```text
//! Probing ──validated + traffic──▶ Active ◀──recovers (warm-up)── Suspect
//!    │                               │                              │  ▲
//!    │                               └──silence / delay shift───────┘  │
//!    │                                                time in Suspect  │ traffic
//!    │                                                              ▼  │
//!    └──────────────────────── very long silence ──────▶ Closed ◀── Standby
//! ```
//!
//! A path that comes back from `Suspect` or `Standby` returns gradually:
//! control first, bulk after `warmup_bulk` clean feedback rounds, interactive
//! after `warmup_rt` rounds.
//!
//! Feedback follows the cadence of ADR 0001: every `feedback_interval` while
//! data flows on the path, every `idle_feedback_interval` otherwise, and at
//! once on a gap. Silence is judged against the cadence the peer follows.
//!
//! `H` is the number of sent packets remembered for loss and RTT accounting;
//! `R` the number of received ranges kept for acknowledgements (ADR 0003).

use core::time::Duration;

use tresse_proto::frame::PathStatus;

use crate::pmtu::{Pmtu, Probe};

/// Loss (Q16) from which a path counts as lossy for the search of its
/// datagram size: 1 %.
const LOSSY_Q16: u32 = 655;
use tresse_proto::{Class, CompactHeader, seq};

use crate::config::PathConfig;
use crate::packet::{AnyHeader, Authenticated};
use crate::ranges::RxRanges;
use crate::replay::{ReplayWindow, Seen};
use crate::ring::Ring;
use crate::rtt::RttEstimator;
use crate::time::{Instant, micros};

/// Size assumed for one control packet when deciding whether the
/// amplification cap allows sending it: header, frame header, largest
/// fixed frame body, with margin.
pub const CONTROL_PACKET_BUDGET: usize = 192;

/// Loss rate scale: 1.0 = `LOSS_ONE`.
pub const LOSS_ONE: u32 = 1 << 16;
/// Smoothing of the loss rate: each resolved packet weighs 1/`LOSS_WEIGHT`.
const LOSS_WEIGHT: u32 = 32;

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
    /// No room left to track one more tagged payload.
    Full,
}

/// Outcome of a received packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RxVerdict {
    /// Accepted. `path_seq` is the full number; `gap` means numbers were
    /// skipped, so feedback goes out at once.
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
    /// A datagram padded to `size`, alone, to try that size (ADR 0032).
    MtuProbe(Probe),
    MtuAck {
        id: u16,
        size: u16,
    },
}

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
struct Sent {
    seq: u32,
    at: Instant,
    bytes: u32,
    fate: Fate,
    /// The caller's tag for a reliable payload: its fate is reported.
    tag: Option<u32>,
    /// Handle of a copy of an unreliable payload kept by the session, to
    /// send it again on another path if this one fails (ADR 0013).
    stash: Option<u32>,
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

/// One path of a session.
#[derive(Debug, Clone)]
pub struct Path<const H: usize = 1024, const R: usize = 32> {
    id: u8,
    role: Role,
    cfg: PathConfig,
    state: PathState,
    created: Instant,
    suspect_since: Instant,
    warmup: u8,

    // Validation and amplification.
    validated: bool,
    challenge: [u8; 8],
    challenge_sent: Option<Instant>,
    pending_response: Option<[u8; 8]>,
    rx_bytes_unvalidated: u64,
    tx_bytes_unvalidated: u64,

    // Activity, for the feedback cadence.
    last_data: Option<Instant>,
    /// Latest instant the session carried data on any path: a standby path
    /// carries none itself, yet must probe fast while the session needs it.
    session_data: Option<Instant>,
    active_since: Instant,

    // Transmit side.
    next_seq: u32,
    sent: Ring<Sent, H>,
    in_flight: u64,
    lost_total: u64,
    acked_total: u64,
    loss_q16: u32,
    peer_delivery_kbps: u32,
    /// One-way delay above its floor that the peer measured on this path,
    /// µs: our own queue towards it, as it sees it.
    peer_rel_delay_us: i64,
    /// Since when the peer's queue reading keeps striped traffic off.
    queue_held_since: Option<Instant>,
    /// Windowed maximum of the delivery rates the peer reported, and when it
    /// was set.
    bandwidth_kbps: u32,
    bandwidth_at: Instant,
    /// Windowed minimum RTT (0: no sample yet), and when it was set.
    min_rtt_us: u64,
    min_rtt_at: Instant,
    /// Latest RTT sample, µs: with the minimum, the queue now.
    last_rtt_us: u64,
    /// Start-up (ADR 0007): the window uses `startup_gain_pct` until the
    /// bandwidth estimate stops growing over window-limited rounds.
    startup: bool,
    /// Estimate at the last round that grew it.
    full_bw_kbps: u32,
    /// Window-limited rounds since the estimate last grew.
    plateau_rounds: u8,
    round_end: Instant,
    // Pacing of tagged payloads (ADR 0009), as BBR: start-up at
    // `startup_pacing_pct`, then a drain of the queue start-up built, then
    // a cycle of eight phases of one minimum RTT probing at 125 %, draining
    // at 75 %, cruising at 100 %.
    paced_until: Instant,
    /// The pace refused a payload and has not caught up since: a send after
    /// `paced_until` is then late, not idle (see `pace`).
    pace_held: bool,
    draining: bool,
    cycle_phase: u8,
    cycle_start: Instant,
    /// Bytes in flight reached half the window this round: the inner
    /// sender, not its own demand, was what limited the rate.
    round_full: bool,
    /// The sender was held by this path (window, pace or ingress drop)
    /// since the last bandwidth sample: the next sample measures the link,
    /// not the sender's demand (BBRv3, draft-ietf-ccwg-bbr §4.1.2, §5.5.4).
    limited_since_sample: bool,
    rtt: RttEstimator,
    /// Fates of tagged payloads not yet collected by the session. Together
    /// with the tagged records in `sent`, never more than `H` (see
    /// [`Path::has_tag_room`]), so it never overflows.
    outcomes: Ring<Outcome, H>,

    // Receive side.
    replay: ReplayWindow,
    rx_ranges: RxRanges<R>,
    received: u32,
    last_rx: Option<Instant>,
    highest_ts_tx: u32,
    highest_rx_at: Instant,
    /// The delay floor: the lowest clock offset seen over the last
    /// `delay_base_window`, kept as two half-window buckets so that it
    /// follows clock drift and route changes (ADR 0023).
    owd_min: Option<i64>,
    owd_min_prev: Option<i64>,
    owd_min_cur: Option<i64>,
    owd_bucket_at: Option<Instant>,
    owd_rel_us: i64,
    /// `owd_rel_us` smoothed (7/8): the queue that lasts, not one late
    /// packet (a host that missed a beat).
    owd_queue_us: i64,
    owd_var_us: u64,
    /// Since when the delay is shifted without a break (see `delay_rebase`).
    owd_shift_since: Option<Instant>,
    /// The host resumed at this instant after a pause (`on_host_resume`):
    /// packets that would have arrived before it waited in our own queue.
    resumed_at: Option<Instant>,
    /// The packet being processed waited in our queue during a host pause:
    /// its delay, and the feedback it carries, measure us, not the path.
    rx_backlog: bool,
    /// The search of the largest datagram (ADR 0032), and the answer owed
    /// to the peer's last probe.
    pmtu: Pmtu,
    pending_mtu_ack: Option<(u16, u16)>,
    rx_window_bytes: u64,
    rx_window_start: Instant,
    rx_rate_kbps: u32,
    gap_pending: bool,
    next_status: Instant,
    /// Data packets received since the last `PATH_STATUS` was built.
    rx_since_status: u32,
}

impl<const H: usize, const R: usize> Path<H, R> {
    /// Open a path. `challenge` is 8 random bytes from the caller, used to
    /// validate the path.
    pub fn new(id: u8, role: Role, cfg: PathConfig, now: Instant, challenge: [u8; 8]) -> Self {
        Self {
            id,
            role,
            state: PathState::Probing,
            created: now,
            suspect_since: now,
            warmup: cfg.warmup_rt,
            validated: false,
            challenge,
            challenge_sent: None,
            pending_response: None,
            rx_bytes_unvalidated: 0,
            tx_bytes_unvalidated: 0,
            last_data: None,
            session_data: None,
            active_since: now,
            next_seq: 0,
            sent: Ring::default(),
            in_flight: 0,
            lost_total: 0,
            acked_total: 0,
            loss_q16: 0,
            peer_delivery_kbps: 0,
            peer_rel_delay_us: 0,
            queue_held_since: None,
            bandwidth_kbps: 0,
            bandwidth_at: now,
            min_rtt_us: 0,
            min_rtt_at: now,
            last_rtt_us: 0,
            startup: true,
            full_bw_kbps: 0,
            plateau_rounds: 0,
            round_end: now,
            paced_until: now,
            pace_held: false,
            draining: false,
            cycle_phase: 0,
            cycle_start: now,
            round_full: false,
            limited_since_sample: false,
            rtt: RttEstimator::new(cfg.initial_rtt),
            outcomes: Ring::default(),
            replay: ReplayWindow::default(),
            rx_ranges: RxRanges::default(),
            received: 0,
            last_rx: None,
            highest_ts_tx: 0,
            highest_rx_at: now,
            owd_min: None,
            owd_min_prev: None,
            owd_min_cur: None,
            owd_bucket_at: None,
            owd_rel_us: 0,
            owd_queue_us: 0,
            owd_var_us: 0,
            owd_shift_since: None,
            resumed_at: None,
            rx_backlog: false,
            pmtu: Pmtu::new(cfg.max_datagram),
            pending_mtu_ack: None,
            rx_window_bytes: 0,
            rx_window_start: now,
            rx_rate_kbps: 0,
            gap_pending: false,
            next_status: now,
            rx_since_status: 0,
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

    /// Smoothed loss rate of packets sent on this path, in units of 1/[`LOSS_ONE`].
    pub fn loss_q16(&self) -> u32 {
        self.loss_q16
    }

    /// Bytes sent and neither acknowledged nor declared lost.
    pub fn bytes_in_flight(&self) -> u64 {
        self.in_flight
    }

    /// Delivery rate reported by the peer for this path.
    pub fn peer_delivery_kbps(&self) -> u32 {
        self.peer_delivery_kbps
    }

    /// The last packet waited in our own queue through a host pause: its
    /// arrival time says nothing of the network.
    pub fn rx_backlog(&self) -> bool {
        self.rx_backlog
    }

    /// Current one-way delay above the path's minimum, in microseconds.
    pub fn relative_delay_us(&self) -> i64 {
        self.owd_rel_us
    }

    /// One-way delay above the minimum, smoothed: the standing queue of
    /// the path, in microseconds. A single late packet moves it by an
    /// eighth of its lateness.
    pub fn queue_delay_us(&self) -> i64 {
        self.owd_queue_us
    }

    /// Counters for logs and reports: (acked, lost) packets since the path opened.
    pub fn counters(&self) -> (u64, u64) {
        (self.acked_total, self.lost_total)
    }

    /// Bytes sent to and received from the remote address before validation:
    /// `(sent, received)`. For a responder, `sent ≤ 3 × received` always holds.
    pub fn unvalidated_bytes(&self) -> (u64, u64) {
        (self.tx_bytes_unvalidated, self.rx_bytes_unvalidated)
    }

    /// Whether data flowed on this path within the active window.
    pub fn is_active(&self, now: Instant) -> bool {
        self.last_data
            .is_some_and(|t| now.saturating_since(t) <= self.cfg.active_window)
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
            self.cfg.cwnd_gain.saturating_mul(100)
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
    fn pace(&mut self, now: Instant, bytes: u32, catch_up: bool) {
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

    fn rtt_sample(&mut self, now: Instant, sample: Duration) {
        self.rtt.update(sample);
        let us = micros(sample).max(1);
        self.last_rtt_us = us;
        let expired = now.saturating_since(self.min_rtt_at) >= self.cfg.min_rtt_window;
        if self.min_rtt_us == 0 || us <= self.min_rtt_us || expired {
            self.min_rtt_us = us;
            self.min_rtt_at = now;
        }
    }

    fn bandwidth_sample(&mut self, now: Instant, kbps: u32) {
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

    fn mark_data(&mut self, now: Instant) {
        if !self.is_active(now) {
            // Waking from idle: return to the fast feedback cadence at once,
            // or the peer would judge this path on our slow idle reports.
            self.active_since = now;
            self.next_status = self.next_status.min(now + self.cfg.feedback_interval);
        }
        self.last_data = Some(now);
    }

    /// Record a datagram of `bytes` about to be sent; return its `path_seq`.
    /// `data` is false for control packets. Fails closed: nothing is recorded
    /// if the cap forbids the send.
    pub fn on_sent(&mut self, now: Instant, bytes: usize, data: bool) -> Result<u32, PathError> {
        self.record_sent(now, bytes, data, None, None)
    }

    /// Like [`Path::on_sent`] for a probe of the datagram size.
    pub fn on_sent_probe(&mut self, now: Instant, bytes: usize) -> Result<u32, PathError> {
        let seq = self.record_sent(now, bytes, false, None, None)?;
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
        self.record_sent(now, bytes, true, Some(tag), None)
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
    ) -> Result<u32, PathError> {
        self.record_sent(now, bytes, true, None, Some(stash))
    }

    fn record_sent(
        &mut self,
        now: Instant,
        bytes: usize,
        data: bool,
        tag: Option<u32>,
        stash: Option<u32>,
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
        self.rx_ranges.insert(path_seq);
        let wire_len = pkt.wire_len() as u64;
        if !self.validated {
            self.rx_bytes_unvalidated = self.rx_bytes_unvalidated.saturating_add(wire_len);
        }
        if !pkt.is_control() {
            self.mark_data(now);
            self.rx_since_status = self.rx_since_status.saturating_add(1);
            if self.rx_since_status >= self.cfg.ack_every {
                self.gap_pending = true;
            }
        }
        self.received = self.received.wrapping_add(1);
        self.last_rx = Some(now);
        self.rx_backlog = self.waited_in_our_queue(now, ts_tx);
        if !self.rx_backlog {
            self.update_owd(now, ts_tx);
            self.update_rx_rate(now, wire_len);
        }
        if gap {
            self.gap_pending = true;
        }
        let transition = self.evaluate(now);
        (RxVerdict::Accept { path_seq, gap }, transition)
    }

    /// Whether a packet sent at `ts_tx` would have arrived, at its path's
    /// minimum delay, before the host resumed from a pause: it then waited
    /// in our own queue.
    fn waited_in_our_queue(&self, now: Instant, ts_tx: u32) -> bool {
        let (Some(resumed), Some(min)) = (self.resumed_at, self.owd_min) else {
            return false;
        };
        let offset = i64::from(now.wire_us().wrapping_sub(ts_tx) as i32);
        let rel = u64::try_from(offset.saturating_sub(min)).unwrap_or(0);
        // Earliest arrival: `rel` before now.
        micros(now.saturating_since(resumed)) < rel
    }

    fn update_owd(&mut self, now: Instant, ts_tx: u32) {
        // Clocks are not synchronised: only variations of the offset matter.
        let offset = i64::from(now.wire_us().wrapping_sub(ts_tx) as i32);
        let half = self.cfg.delay_base_window / 2;
        match self.owd_bucket_at {
            Some(at) if now.saturating_since(at) <= half => {}
            Some(_) => {
                self.owd_min_prev = self.owd_min_cur.take();
                self.owd_bucket_at = Some(now);
            }
            None => self.owd_bucket_at = Some(now),
        }
        let cur = self.owd_min_cur.map_or(offset, |m| m.min(offset));
        self.owd_min_cur = Some(cur);
        let min = self.owd_min_prev.map_or(cur, |p| p.min(cur));
        self.owd_min = Some(min);
        let rel = offset.saturating_sub(min);
        let step = rel.abs_diff(self.owd_rel_us);
        self.owd_var_us = self.owd_var_us.saturating_mul(7).saturating_add(step) / 8;
        self.owd_rel_us = rel;
        self.owd_queue_us = (self.owd_queue_us.saturating_mul(7).saturating_add(rel)) / 8;
        if self.delay_settled() {
            self.owd_shift_since = None;
        } else if let Some(since) = self.owd_shift_since {
            // Counted until the delay settles, not merely until it dips
            // under the threshold: a delay hovering there is a lasting shift.
            if now.saturating_since(since) > self.cfg.delay_rebase {
                // A lasting shift is the new normal: measure from here.
                self.owd_min = Some(offset);
                self.owd_min_prev = None;
                self.owd_min_cur = Some(offset);
                self.owd_bucket_at = Some(now);
                self.owd_rel_us = 0;
                self.owd_queue_us = 0;
                self.owd_shift_since = None;
            }
        } else if self.delay_shifted() {
            self.owd_shift_since = Some(now);
        }
    }

    fn update_rx_rate(&mut self, now: Instant, bytes: u64) {
        self.rx_window_bytes = self.rx_window_bytes.saturating_add(bytes);
        let elapsed = micros(now.saturating_since(self.rx_window_start));
        if elapsed >= micros(self.cfg.feedback_interval).saturating_mul(2) {
            // bytes × 8 / µs = Mbit/s; × 1000 = kbit/s.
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

    /// Longest interval the peer may leave between two packets on this path:
    /// its feedback cadence. The observed inter-arrival time is not used to
    /// shorten it: a peer that only sends feedback, or whose data pauses,
    /// would be declared suspect wrongly. A faster detector for dense traffic
    /// is a research item (BRIEF section 14).
    fn expected_interval(&self, now: Instant) -> Duration {
        if self.is_active(now) {
            self.cfg.feedback_interval
        } else {
            self.cfg.idle_feedback_interval
        }
    }

    /// Whether the peer was heard on this path within half the silence
    /// that makes it suspect: a path in service but already quiet may be
    /// about to go suspect too, as when the peer itself paused.
    pub fn heard_lately(&self, now: Instant) -> bool {
        self.last_rx.is_some() && self.silence(now) <= self.suspect_after(now) / 2
    }

    /// Silence threshold after which the path becomes suspect.
    fn suspect_after(&self, now: Instant) -> Duration {
        self.expected_interval(now)
            .saturating_mul(self.cfg.suspect_intervals)
            .max(self.cfg.suspect_floor)
    }

    /// Silence measured from the later of the last reception and the start of
    /// activity, so a path waking from idle is not judged on idle silence.
    fn silence(&self, now: Instant) -> Duration {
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

    pub fn delay_threshold_us(&self) -> i64 {
        let threshold = micros(self.cfg.delay_shift).max(self.owd_var_us.saturating_mul(4));
        i64::try_from(threshold).unwrap_or(i64::MAX)
    }

    /// The one-way delay rose well above its floor: a queue is building.
    fn delay_shifted(&self) -> bool {
        self.owd_rel_us > self.delay_threshold_us()
    }

    /// The delay is back near its floor: half the threshold, so a delay
    /// hovering at the threshold does not take the path in and out of
    /// service at every report (each exit gives back what is in flight).
    fn delay_settled(&self) -> bool {
        self.owd_rel_us <= self.delay_threshold_us() / 2
    }

    /// Recompute the state; return the transition if it changed.
    fn evaluate(&mut self, now: Instant) -> Option<Transition> {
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

    fn status_interval(&self, now: Instant) -> Duration {
        if self.state == PathState::Standby {
            return if self.session_busy(now) {
                self.cfg.probe_interval
            } else {
                self.cfg.idle_feedback_interval
            };
        }
        if self.is_active(now) {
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
    /// then probes every `probe_interval` rather than at the idle cadence:
    /// when every path in service fails, the one that comes back first is
    /// found within that interval, not a second later.
    pub fn note_session_data(&mut self, now: Instant) {
        if self.state == PathState::Standby && !self.session_busy(now) {
            self.next_status = self.next_status.min(now + self.cfg.probe_interval);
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

    /// Report every tagged payload still in flight as not delivered, and stop
    /// counting it in flight. The path went out of service: this is not a
    /// congestion signal, so the loss rate is left as it is (BRIEF 4c).
    /// Drop every record still in flight, tagged ones reported lost,
    /// without counting them in the loss rate.
    fn forget_in_flight(&mut self) {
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
    fn suspend_in_flight(&mut self) {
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

    fn abandon_tagged(&mut self) {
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
