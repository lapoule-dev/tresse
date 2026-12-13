//! Tunables of a path. Defaults follow BRIEF section 4 ("Rerouting on loss").

use core::time::Duration;

/// Configuration of a path.
#[derive(Debug, Clone, PartialEq)]
pub struct PathConfig {
    /// Interval between `PATH_STATUS` frames (BRIEF: 10–20 ms).
    pub feedback_interval: Duration,
    /// A path is suspect after this many expected inter-arrival intervals without reception.
    pub suspect_intervals: u32,
    /// Lower bound of the silence that makes a path suspect.
    pub suspect_floor: Duration,
    /// Rise of one-way delay above its minimum that makes a path suspect,
    /// unless four times the delay variation is larger.
    pub delay_shift: Duration,
    /// Silence after which a suspect path goes to standby.
    pub standby_after: Duration,
    /// Silence after which a path is closed.
    pub close_after: Duration,
    /// Interval between probes on a suspect or standby path.
    pub probe_interval: Duration,
    /// Retransmission interval of an unanswered `PATH_CHALLENGE`.
    pub challenge_interval: Duration,
    /// Good feedback rounds a recovering path needs before carrying bulk.
    pub warmup_bulk: u8,
    /// Good feedback rounds a recovering path needs before carrying interactive traffic.
    pub warmup_rt: u8,
    /// RTT assumed before the first sample.
    pub initial_rtt: Duration,
    /// Number of sent packets remembered for loss and RTT accounting.
    pub sent_history: usize,
    /// Packets with a higher number acknowledged before a packet is declared lost.
    pub reorder_threshold: u32,
}

impl Default for PathConfig {
    fn default() -> Self {
        Self {
            feedback_interval: Duration::from_millis(20),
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
            sent_history: 1024,
            reorder_threshold: 3,
        }
    }
}
