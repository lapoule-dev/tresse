//! Unstable mobile links for the simulator: each link follows a seeded
//! random process, so a scenario is reproducible to the packet.
//!
//! Per link, every millisecond:
//! - capacity drifts: every 200 ms it is multiplied by a factor in
//!   [0.7, 1.4], kept within [5 %, 150 %] of the nominal rate (fading,
//!   cell load);
//! - losses come in bursts (Gilbert-Elliott): a good state with
//!   `good_loss` and a bad state with `bad_loss`, entered on average every
//!   `bad_every` and lasting `bad_for` on average;
//! - handovers: on average every `handover_every`, the delay jumps by 20 to
//!   150 ms for 0.3 to 2 s, with heavy loss during the first 200 ms;
//! - outages: on average every `outage_every`, the link goes down for 0.5 to
//!   5 s (a dead zone of that carrier).
//!
//! Blackouts common to every link (a tunnel) are set on the world.

#![allow(dead_code)]

use std::time::Duration;

use super::Link;

#[derive(Debug, Clone)]
pub struct Mobile {
    pub nominal_kbps: u64,
    pub base_delay: Duration,
    pub good_loss_permille: u32,
    pub bad_loss_permille: u32,
    pub bad_every: Duration,
    pub bad_for: Duration,
    pub handover_every: Duration,
    pub outage_every: Duration,
    rng: u64,
    factor_pct: u64,
    bad_left_ms: u64,
    handover_left_ms: u64,
    handover_extra: Duration,
    handover_lossy_ms: u64,
    outage_left_ms: u64,
    tick: u64,
}

impl Mobile {
    pub fn new(nominal_kbps: u64, base_delay_ms: u64, seed: u64) -> Self {
        Self {
            nominal_kbps,
            base_delay: Duration::from_millis(base_delay_ms),
            good_loss_permille: 5,
            bad_loss_permille: 200,
            bad_every: Duration::from_secs(4),
            bad_for: Duration::from_millis(300),
            handover_every: Duration::from_secs(10),
            outage_every: Duration::from_secs(25),
            rng: seed | 1,
            factor_pct: 100,
            bad_left_ms: 0,
            handover_left_ms: 0,
            handover_extra: Duration::ZERO,
            handover_lossy_ms: 0,
            outage_left_ms: 0,
            tick: 0,
        }
    }

    fn rand(&mut self) -> u64 {
        self.rng ^= self.rng << 13;
        self.rng ^= self.rng >> 7;
        self.rng ^= self.rng << 17;
        self.rng
    }

    /// True with probability 1 / `every_ms` (an event per `every` on average).
    fn chance(&mut self, every: Duration) -> bool {
        let n = every.as_millis().max(1) as u64;
        self.rand().is_multiple_of(n)
    }

    fn between(&mut self, lo: u64, hi: u64) -> u64 {
        lo + self.rand() % (hi - lo + 1)
    }

    /// Whether the link is in a dead zone.
    pub fn in_outage(&self) -> bool {
        self.outage_left_ms > 0
    }

    /// Capacity now, kbit/s (0 when down).
    pub fn capacity_kbps(&self) -> u64 {
        if self.in_outage() {
            0
        } else {
            self.nominal_kbps * self.factor_pct / 100
        }
    }

    /// Advance one millisecond and apply the state to `link`.
    pub fn step(&mut self, link: &mut Link) {
        self.tick += 1;
        if self.tick.is_multiple_of(200) {
            let f = self.between(70, 140);
            self.factor_pct = (self.factor_pct * f / 100).clamp(5, 150);
        }
        if self.bad_left_ms > 0 {
            self.bad_left_ms -= 1;
        } else if self.chance(self.bad_every) {
            let mean = self.bad_for.as_millis() as u64;
            self.bad_left_ms = self.between(mean / 2, mean * 3 / 2);
        }
        if self.handover_left_ms > 0 {
            self.handover_left_ms -= 1;
            self.handover_lossy_ms = self.handover_lossy_ms.saturating_sub(1);
            if self.handover_left_ms == 0 {
                self.handover_extra = Duration::ZERO;
            }
        } else if self.chance(self.handover_every) {
            self.handover_left_ms = self.between(300, 2000);
            self.handover_lossy_ms = 200;
            self.handover_extra = Duration::from_millis(self.between(20, 150));
        }
        if self.outage_left_ms > 0 {
            self.outage_left_ms -= 1;
        } else if self.chance(self.outage_every) {
            self.outage_left_ms = self.between(500, 5000);
        }

        link.up = !self.in_outage();
        link.rate_kbps = self.capacity_kbps().max(1);
        link.delay = self.base_delay + self.handover_extra;
        link.loss_permille = if self.handover_lossy_ms > 0 {
            500
        } else if self.bad_left_ms > 0 {
            self.bad_loss_permille
        } else {
            self.good_loss_permille
        };
    }
}
