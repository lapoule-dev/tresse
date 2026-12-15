//! Round-trip time estimation (RFC 6298 smoothing) and minimum tracking.

use core::time::Duration;

/// RTT estimator of one path.
#[derive(Debug, Clone)]
pub struct RttEstimator {
    srtt: Duration,
    rttvar: Duration,
    min: Option<Duration>,
    latest: Option<Duration>,
}

impl RttEstimator {
    /// Start from an assumed RTT.
    pub fn new(initial: Duration) -> Self {
        Self {
            srtt: initial,
            rttvar: initial / 2,
            min: None,
            latest: None,
        }
    }

    /// Feed one sample.
    pub fn update(&mut self, sample: Duration) {
        if self.latest.is_none() {
            self.srtt = sample;
            self.rttvar = sample / 2;
        } else {
            let diff = self.srtt.abs_diff(sample);
            self.rttvar = self.rttvar.saturating_mul(3).saturating_add(diff) / 4;
            self.srtt = self.srtt.saturating_mul(7).saturating_add(sample) / 8;
        }
        self.latest = Some(sample);
        self.min = Some(self.min.map_or(sample, |m| m.min(sample)));
    }

    /// Smoothed RTT.
    pub fn srtt(&self) -> Duration {
        self.srtt
    }

    /// RTT variation.
    pub fn rttvar(&self) -> Duration {
        self.rttvar
    }

    /// Minimum RTT seen, if any sample.
    pub fn min(&self) -> Option<Duration> {
        self.min
    }

    /// Latest sample, if any.
    pub fn latest(&self) -> Option<Duration> {
        self.latest
    }

    /// Whether at least one sample arrived.
    pub fn has_sample(&self) -> bool {
        self.latest.is_some()
    }
}
