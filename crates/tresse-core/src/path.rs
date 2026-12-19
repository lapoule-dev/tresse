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
//! once on a gap. Silence is counted in intervals of the cadence the peer
//! follows, and judged by what the path's own silences showed (ADR 0034).
//!
//! `H` is the number of sent packets remembered for loss and RTT accounting;
//! `R` the number of received ranges kept for acknowledgements (ADR 0003).

mod control;
mod receive;
mod sent;
mod state;
mod window;

use tresse_proto::Class;
use tresse_proto::frame::PathStatus;

use crate::config::PathConfig;
use crate::law::Law;
use crate::pmtu::{Pmtu, Probe};
use crate::ranges::RxRanges;
use crate::replay::ReplayWindow;
use crate::ring::Ring;
use crate::rtt::RttEstimator;
use crate::time::Instant;

pub use sent::Outcome;
use sent::Sent;

/// Size assumed for one control packet when deciding whether the
/// amplification cap allows sending it: header, frame header, largest
/// fixed frame body, with margin.
pub const CONTROL_PACKET_BUDGET: usize = 192;

/// Loss rate scale: 1.0 = `LOSS_ONE`.
pub const LOSS_ONE: u32 = 1 << 16;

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
    /// Interactive payloads lost while the path stays in service, to send
    /// again: handles of their copies (ADR 0034).
    resend: Ring<u32, 32>,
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

    /// Silences of the path, in feedback intervals; shorter ones are not
    /// counted, they say nothing of the longer.
    silences: Law,
    /// Silence from which the path is suspect, in 1/1024 of a report
    /// interval: read from `silences` each time it learns one.
    suspect_from: u64,
    /// Every path of the session is silent with this one: most likely the
    /// peer, and nothing to learn about the path.
    common_silence: bool,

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
        let mut path = Self {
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
            resend: Ring::default(),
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
            silences: Law::new(cfg.silence_prior_pct.saturating_mul(256) / 100, 2048),
            suspect_from: 0,
            common_silence: false,
            cfg,
        };
        path.learn_thresholds();
        path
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
}
