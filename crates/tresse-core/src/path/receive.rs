//! What a path receives: anti-replay, one-way delay above its floor
//! (ADR 0023), delivery rate.

use tresse_proto::{CompactHeader, seq};

use super::{Path, PathState, RxVerdict, Transition};
use crate::packet::{AnyHeader, Authenticated};
use crate::replay::Seen;
use crate::time::{Instant, micros};

impl<const H: usize, const R: usize> Path<H, R> {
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
        self.learn_silence(now);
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

    pub fn delay_threshold_us(&self) -> i64 {
        let threshold = micros(self.cfg.delay_shift).max(self.owd_var_us.saturating_mul(4));
        i64::try_from(threshold).unwrap_or(i64::MAX)
    }

    /// The one-way delay rose well above its floor: a queue is building.
    pub(super) fn delay_shifted(&self) -> bool {
        self.owd_rel_us > self.delay_threshold_us()
    }

    /// The delay is back near its floor: half the threshold, so a delay
    /// hovering at the threshold does not take the path in and out of
    /// service at every report (each exit gives back what is in flight).
    pub(super) fn delay_settled(&self) -> bool {
        self.owd_rel_us <= self.delay_threshold_us() / 2
    }
}
