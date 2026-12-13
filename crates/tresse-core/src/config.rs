//! Tunables of a path. Defaults follow BRIEF section 4 ("Rerouting on loss").

use core::time::Duration;

/// Configuration of a path.
#[derive(Debug, Clone, PartialEq)]
pub struct PathConfig {
    /// Interval between `PATH_STATUS` frames while data flows (BRIEF: 10–20 ms).
    pub feedback_interval: Duration,
    /// Interval between `PATH_STATUS` frames on an idle path (ADR 0001).
    pub idle_feedback_interval: Duration,
    /// A path is active while data was sent or received on it this recently.
    pub active_window: Duration,
    /// A path is suspect after this many expected inter-arrival intervals without reception.
    pub suspect_intervals: u32,
    /// Lower bound of the silence that makes a path suspect.
    pub suspect_floor: Duration,
    /// Rise of one-way delay above its minimum that makes a path suspect,
    /// unless four times the delay variation is larger.
    pub delay_shift: Duration,
    /// Time in `Suspect` after which the path goes to standby.
    pub standby_after: Duration,
    /// Silence after which a path is closed.
    pub close_after: Duration,
    /// Interval between probes on a standby path that has traffic to carry.
    pub probe_interval: Duration,
    /// Retransmission interval of an unanswered `PATH_CHALLENGE`.
    pub challenge_interval: Duration,
    /// Good feedback rounds a recovering path needs before carrying bulk.
    pub warmup_bulk: u8,
    /// Good feedback rounds a recovering path needs before carrying interactive traffic.
    pub warmup_rt: u8,
    /// RTT assumed before the first sample.
    pub initial_rtt: Duration,
    /// Packets with a higher number acknowledged before a packet is declared lost.
    pub reorder_threshold: u32,
}

impl Default for PathConfig {
    fn default() -> Self {
        Self {
            feedback_interval: Duration::from_millis(20),
            idle_feedback_interval: Duration::from_secs(1),
            active_window: Duration::from_secs(1),
            suspect_intervals: 3,
            suspect_floor: Duration::from_millis(15),
            delay_shift: Duration::from_millis(60),
            standby_after: Duration::from_millis(500),
            close_after: Duration::from_secs(30),
            probe_interval: Duration::from_millis(100),
            challenge_interval: Duration::from_millis(200),
            warmup_bulk: 2,
            warmup_rt: 5,
            initial_rtt: Duration::from_millis(100),
            reorder_threshold: 3,
        }
    }
}
