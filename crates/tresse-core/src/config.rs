//! Tunables of a path. Defaults follow BRIEF section 4 ("Rerouting on loss").

use core::time::Duration;

/// Configuration of a path.
#[derive(Debug, Clone, PartialEq)]
pub struct PathConfig {
    /// Largest datagram tried on the path (ADR 0032): the search of the
    /// path's MTU never goes above it.
    pub max_datagram: u16,
    /// Interval between `PATH_STATUS` frames while data flows (BRIEF: 10–20 ms).
    pub feedback_interval: Duration,
    /// A `PATH_STATUS` also goes after this many data packets received
    /// since the last one, so the sender's window drains under load
    /// (ADR 0007).
    pub ack_every: u32,
    /// Interval between `PATH_STATUS` frames on an idle path (ADR 0001).
    pub idle_feedback_interval: Duration,
    /// A path is active while data was sent or received on it this recently.
    pub active_window: Duration,
    /// A path is suspect once its silence would last as long again as a
    /// return to service takes (`warmup_rt` feedback intervals) with this
    /// probability, in percent, read from the silences the path had
    /// (ADR 0034): leaving then costs less than staying. With no silence
    /// seen yet, 37 % is reached after three intervals (BRIEF section 4).
    pub suspect_pct: u32,
    /// Weight of the law assumed before silences were seen, in percent of
    /// one observed silence.
    pub silence_prior_pct: u32,
    /// A standby path that has traffic to carry is probed each time its
    /// outage had one chance in this many to end: often where outages
    /// usually end, seldom where they never did.
    pub probe_share: u32,
    /// Rise of one-way delay above its minimum that makes a path suspect,
    /// unless four times the delay variation is larger.
    pub delay_shift: Duration,
    /// A delay shift that lasts this long while packets keep arriving is
    /// the path's new normal (another cell, a slower route): its minimum is
    /// reset to the current delay. Without it, a lasting rise would keep
    /// the path suspect for good.
    pub delay_rebase: Duration,
    /// Span over which the lowest one-way delay is the floor delays are
    /// measured from. A floor kept for ever drifts with the two clocks
    /// (50 ppm is 30 ms in ten minutes) and never follows a route change.
    /// 10 s: Copa's window for its minimum RTT; LEDBAT (RFC 6817) keeps a
    /// history for the same reasons.
    pub delay_base_window: Duration,
    /// Time in `Suspect` after which the path goes to standby.
    pub standby_after: Duration,
    /// Silence after which a path is closed.
    pub close_after: Duration,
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
    /// Floor of the per-path congestion window, bytes: also the window
    /// before the first rate measurement.
    pub min_cwnd: u32,
    /// Floor of the window that holds striped payloads once the path's
    /// rate is measured, bytes. `min_cwnd` is sized for a fast link before
    /// any measure; on a slow one it is far more than its buffer, and a
    /// striped flow held only by it fills the queue until the path looks
    /// failing (ADR 0021). 16 KiB starved a 2.4 Mbit/s flow on paths with
    /// 8 % loss; 32 KiB does not.
    pub stripe_min_window: u32,
    /// Congestion window over the estimated bandwidth-delay product, ×.
    /// Above 1 so the sending rate can exceed the last measure and find
    /// the link's capacity.
    pub cwnd_gain: u32,
    /// Window of tagged payloads (streams) over the bandwidth-delay product
    /// once start-up is over, in percent (ADR 0034). What exceeds 100 is a
    /// queue in front of the link, which every packet behind it waits for,
    /// interactive ones included; a little of it keeps the link busy.
    pub tagged_gain_pct: u32,
    /// Window of the bandwidth estimate (maximum of the delivery rates the
    /// peer reported). Short, as cellular capacity moves within a second
    /// (`docs/reports/streams.md`).
    pub bandwidth_window: Duration,
    /// Window of the minimum RTT.
    pub min_rtt_window: Duration,
    /// Window gain during start-up, in percent (ADR 0007): high enough to
    /// keep up with an inner TCP doubling its rate every RTT while the
    /// delivery rate we measure lags by about two RTTs.
    pub startup_gain_pct: u32,
    /// Growth of the bandwidth estimate over one round, in percent, below
    /// which the round counts towards the plateau.
    pub startup_growth_pct: u32,
    /// Window-limited rounds without that growth that end start-up.
    pub startup_rounds: u8,
    /// Pacing of tagged (stream) payloads, ADR 0009: rate over the
    /// bandwidth estimate during start-up, in percent (BBR's 2/ln 2).
    pub startup_pacing_pct: u32,
    /// Burst allowed ahead of the pace: the granularity of the caller's
    /// timers. Senders may go up to this much earlier than the pace.
    pub pacing_quantum: Duration,
    /// Tagged bytes a path may carry while warming up after a return to
    /// service: real data as probe, so feedback flows at the fast cadence
    /// and the path is re-evaluated in a few feedback intervals. Losses
    /// there are repaired on other paths.
    pub probe_bytes: u32,
    /// Follow a fall of capacity at once: when a queue builds while the
    /// link delivers less than the bandwidth estimate, take the delivery
    /// rate (see `Path::bandwidth_sample`).
    pub follow_drops: bool,
}

impl Default for PathConfig {
    fn default() -> Self {
        Self {
            max_datagram: crate::pmtu::CEILING,
            feedback_interval: Duration::from_millis(20),
            ack_every: 16,
            idle_feedback_interval: Duration::from_secs(1),
            active_window: Duration::from_secs(1),
            suspect_pct: 37,
            silence_prior_pct: 100,
            probe_share: 256,
            delay_shift: Duration::from_millis(60),
            delay_rebase: Duration::from_secs(2),
            delay_base_window: Duration::from_secs(10),
            standby_after: Duration::from_millis(500),
            close_after: Duration::from_secs(30),
            challenge_interval: Duration::from_millis(200),
            warmup_bulk: 2,
            warmup_rt: 5,
            initial_rtt: Duration::from_millis(100),
            reorder_threshold: 3,
            min_cwnd: 256 * 1024,
            stripe_min_window: 32 * 1024,
            cwnd_gain: 2,
            tagged_gain_pct: 110,
            bandwidth_window: Duration::from_secs(1),
            min_rtt_window: Duration::from_secs(10),
            startup_gain_pct: 400,
            startup_growth_pct: 125,
            startup_rounds: 3,
            startup_pacing_pct: 289,
            pacing_quantum: Duration::from_millis(1),
            probe_bytes: 16 * 1024,
            follow_drops: true,
        }
    }
}
