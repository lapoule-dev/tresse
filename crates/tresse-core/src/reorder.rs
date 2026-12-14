//! Receiver-side reordering of striped traffic (ADR 0009).
//!
//! A striped flow's packets travel over several paths and arrive out of
//! order. Each flow hashes to one of [`STRIPE_LANES`] lanes; every lane has
//! its own sequence (carried in the header's `global_seq` field for class
//! `STRIPE`). Packets are delivered in lane order. A missing packet holds
//! its lane until one of:
//! - it arrives;
//! - every path that could still carry it has delivered something sent
//!   later (paths are FIFO up to their jitter): it is lost (fast release);
//! - the hold expires (the paths' delay skew plus jitter, bounded);
//! - the buffer is full.
//!
//! Then the lane skips to its next buffered packet. Lost packets are the
//! inner transport's to repair; reordering is not.
//!
//! Capacity: `S` packets of at most [`SLOT_LEN`] bytes, owned by the value
//! (ADR 0003). A lane never waits on another lane.

use tresse_proto::seq::diff;
use tresse_proto::{Class, HEADER_LEN, PayloadType};

pub use tresse_proto::STRIPE_LANES;

use crate::session::{Deliver, Delivery, MAX_DATAGRAM};
use crate::time::Instant;

/// Largest payload a slot holds.
pub const SLOT_LEN: usize = MAX_DATAGRAM - HEADER_LEN;

/// A received striped packet, without its payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Item {
    pub path_id: u8,
    pub flow_label: u16,
    pub payload_type: PayloadType,
    /// Send timestamp (µs, wire clock of the sender).
    pub ts_tx: u32,
}

#[derive(Debug, Clone, Copy)]
struct Meta {
    used: bool,
    lane: u8,
    seq: u32,
    len: u16,
    item: Item,
}

const EMPTY: Meta = Meta {
    used: false,
    lane: 0,
    seq: 0,
    len: 0,
    item: Item {
        path_id: 0,
        flow_label: 0,
        payload_type: PayloadType::NONE,
        ts_tx: 0,
    },
};

#[derive(Debug, Clone, Copy, Default)]
struct Lane {
    started: bool,
    next: u32,
    /// Packets buffered for this lane.
    held: u16,
    /// When the current gap opened.
    gap_since: Option<Instant>,
}

/// Counters, for the caller's statistics.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReorderStats {
    /// Packets that waited in the buffer.
    pub reordered: u64,
    /// Gaps skipped: packets given up as lost, by cause.
    pub skipped_fast: u64,
    pub skipped_hold: u64,
    pub skipped_full: u64,
    /// Late or duplicate packets dropped.
    pub late: u64,
}

/// Reorder buffer of `S` packets.
#[derive(Debug, Clone)]
pub struct Reorder<const S: usize = 256> {
    lanes: [Lane; STRIPE_LANES],
    meta: [Meta; S],
    data: [[u8; SLOT_LEN]; S],
    stats: ReorderStats,
}

impl<const S: usize> Default for Reorder<S> {
    fn default() -> Self {
        Self {
            lanes: [Lane::default(); STRIPE_LANES],
            meta: [EMPTY; S],
            data: [[0; SLOT_LEN]; S],
            stats: ReorderStats::default(),
        }
    }
}

/// Lane of a flow label.
pub fn lane_of(flow_label: u16) -> u8 {
    (usize::from(flow_label) % STRIPE_LANES) as u8
}

impl<const S: usize> Reorder<S> {
    pub fn stats(&self) -> ReorderStats {
        self.stats
    }

    /// Packets currently held.
    pub fn held(&self) -> usize {
        self.meta.iter().filter(|m| m.used).count()
    }

    /// A striped packet with lane sequence `seq` arrived.
    pub fn on_packet(
        &mut self,
        now: Instant,
        seq: u32,
        item: Item,
        payload: &[u8],
        out: &mut impl Deliver,
    ) {
        let lane = lane_of(item.flow_label);
        let li = usize::from(lane);
        let Some(l) = self.lanes.get_mut(li) else {
            return;
        };
        if !l.started {
            l.started = true;
            l.next = seq;
        }
        let d = diff(seq, l.next);
        if d < 0 {
            self.stats.late += 1;
            return;
        }
        if d == 0 {
            l.next = l.next.wrapping_add(1);
            emit(out, seq, &item, payload);
            self.drain(now, lane, out);
            return;
        }
        // Ahead of a gap: hold it.
        if self.holds(lane, seq) {
            self.stats.late += 1;
            return;
        }
        let Some(free) = self.meta.iter().position(|m| !m.used) else {
            // Full: give up on this lane's gap, then deliver what follows.
            self.stats.skipped_full += 1;
            self.skip(now, lane, Some(seq), out);
            // `seq` is now the next expected, or older: deliver or drop it.
            return self.on_packet(now, seq, item, payload, out);
        };
        let len = payload.len().min(SLOT_LEN);
        if let (Some(m), Some(buf), Some(src)) = (
            self.meta.get_mut(free),
            self.data.get_mut(free),
            payload.get(..len),
        ) {
            if let Some(dst) = buf.get_mut(..len) {
                dst.copy_from_slice(src);
            }
            *m = Meta {
                used: true,
                lane,
                seq,
                len: len as u16,
                item,
            };
            self.stats.reordered += 1;
        }
        if let Some(l) = self.lanes.get_mut(li) {
            l.held = l.held.saturating_add(1);
            if l.gap_since.is_none() {
                l.gap_since = Some(now);
            }
        }
    }

    fn holds(&self, lane: u8, seq: u32) -> bool {
        self.meta
            .iter()
            .any(|m| m.used && m.lane == lane && m.seq == seq)
    }

    /// Deliver the lane's buffered packets that are now in order.
    fn drain(&mut self, now: Instant, lane: u8, out: &mut impl Deliver) {
        let li = usize::from(lane);
        let mut released = false;
        loop {
            let Some(l) = self.lanes.get(li) else { return };
            if l.held == 0 {
                break;
            }
            let next = l.next;
            let Some(i) = self
                .meta
                .iter()
                .position(|m| m.used && m.lane == lane && m.seq == next)
            else {
                break;
            };
            self.release(i, out);
            released = true;
            if let Some(l) = self.lanes.get_mut(li) {
                l.next = l.next.wrapping_add(1);
            }
        }
        if let Some(l) = self.lanes.get_mut(li) {
            if l.held == 0 {
                l.gap_since = None;
            } else if released {
                // A new gap: the previous one just closed.
                l.gap_since = Some(now);
            }
        }
    }

    fn release(&mut self, i: usize, out: &mut impl Deliver) {
        let Some(m) = self.meta.get_mut(i) else { return };
        let meta = *m;
        m.used = false;
        if let Some(l) = self.lanes.get_mut(usize::from(meta.lane)) {
            l.held = l.held.saturating_sub(1);
        }
        let payload = self
            .data
            .get(i)
            .and_then(|b| b.get(..usize::from(meta.len)))
            .unwrap_or_default();
        emit(out, meta.seq, &meta.item, payload);
    }

    /// Skip the lane's gap: jump to its oldest held packet (or to `upto`
    /// when nothing is held) and deliver from there.
    fn skip(&mut self, now: Instant, lane: u8, upto: Option<u32>, out: &mut impl Deliver) {
        let li = usize::from(lane);
        let Some(l) = self.lanes.get(li) else { return };
        let next = l.next;
        let oldest = self
            .meta
            .iter()
            .filter(|m| m.used && m.lane == lane)
            .map(|m| m.seq)
            .min_by_key(|&s| diff(s, next));
        let target = match (oldest, upto) {
            (Some(o), Some(u)) if diff(u, o) < 0 => u,
            (Some(o), _) => o,
            (None, Some(u)) => u,
            (None, None) => return,
        };
        if let Some(l) = self.lanes.get_mut(li) {
            l.next = target;
        }
        self.drain(now, lane, out);
    }

    /// Earliest instant a held gap must be given up.
    pub fn poll_timeout(&self, hold: core::time::Duration) -> Option<Instant> {
        self.lanes
            .iter()
            .filter_map(|l| l.gap_since)
            .min()
            .map(|t| t + hold)
    }

    /// Send timestamp of the oldest packet held in `lane`.
    fn oldest_ts(&self, lane: u8) -> Option<u32> {
        let next = self.lanes.get(usize::from(lane))?.next;
        self.meta
            .iter()
            .filter(|m| m.used && m.lane == lane)
            .min_by_key(|m| diff(m.seq, next))
            .map(|m| m.item.ts_tx)
    }

    /// Give up the gaps that are due: their hold expired, or `sent_later`
    /// says that every path has delivered something sent after the oldest
    /// held packet of the lane (so the missing one, sent before it, is lost).
    pub fn on_timeout(
        &mut self,
        now: Instant,
        hold: core::time::Duration,
        sent_later: impl Fn(u32) -> bool,
        out: &mut impl Deliver,
    ) {
        for lane in 0..STRIPE_LANES as u8 {
            let Some(since) = self.lanes.get(usize::from(lane)).and_then(|l| l.gap_since) else {
                continue;
            };
            if now >= since + hold {
                self.stats.skipped_hold += 1;
                self.skip(now, lane, None, out);
            } else if self.oldest_ts(lane).is_some_and(&sent_later) {
                self.stats.skipped_fast += 1;
                self.skip(now, lane, None, out);
            }
        }
    }
}

fn emit(out: &mut impl Deliver, seq: u32, item: &Item, payload: &[u8]) {
    out.deliver(Delivery {
        path_id: item.path_id,
        class: Class::Stripe,
        flow_label: item.flow_label,
        payload_type: item.payload_type,
        global_seq: seq,
        payload,
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::time::Duration;
    use std::vec::Vec;

    #[derive(Default)]
    struct Got(Vec<u32>);
    impl Deliver for Got {
        fn deliver(&mut self, d: Delivery<'_>) {
            self.0.push(d.global_seq);
        }
    }

    fn item(ts: u32) -> Item {
        Item {
            path_id: 0,
            flow_label: 5,
            payload_type: PayloadType::IP,
            ts_tx: ts,
        }
    }

    const T0: Instant = Instant::from_micros(1_000_000);
    const HOLD: Duration = Duration::from_millis(50);

    #[test]
    fn delivers_in_order_across_a_swap() {
        let mut r = Reorder::<8>::default();
        let mut got = Got::default();
        for s in [0u32, 2, 1, 3] {
            r.on_packet(T0, s, item(s), &[s as u8], &mut got);
        }
        assert_eq!(got.0, [0, 1, 2, 3]);
        assert_eq!(r.held(), 0);
        assert_eq!(r.poll_timeout(HOLD), None);
    }

    #[test]
    fn a_lost_packet_is_skipped_after_the_hold() {
        let mut r = Reorder::<8>::default();
        let mut got = Got::default();
        for s in [0u32, 2, 3] {
            r.on_packet(T0, s, item(s), &[], &mut got);
        }
        assert_eq!(got.0, [0]);
        assert_eq!(r.poll_timeout(HOLD), Some(T0 + HOLD));
        r.on_timeout(T0 + (HOLD - Duration::from_millis(1)), HOLD, |_| false, &mut got);
        assert_eq!(got.0, [0]);
        r.on_timeout(T0 + HOLD, HOLD, |_| false, &mut got);
        assert_eq!(got.0, [0, 2, 3]);
        // The lost packet, if it shows up after all, is late.
        r.on_packet(T0 + HOLD, 1, item(1), &[], &mut got);
        assert_eq!(got.0, [0, 2, 3]);
        assert_eq!(r.stats().late, 1);
    }

    #[test]
    fn fast_release_when_every_path_is_past_the_gap() {
        let mut r = Reorder::<8>::default();
        let mut got = Got::default();
        r.on_packet(T0, 0, item(100), &[], &mut got);
        r.on_packet(T0, 2, item(300), &[], &mut got);
        r.on_timeout(T0, HOLD, |ts| ts < 250, &mut got);
        assert_eq!(got.0, [0]);
        r.on_timeout(T0, HOLD, |ts| ts < 400, &mut got);
        assert_eq!(got.0, [0, 2]);
        assert_eq!(r.stats().skipped_fast, 1);
    }

    #[test]
    fn a_full_buffer_skips_rather_than_blocks() {
        let mut r = Reorder::<2>::default();
        let mut got = Got::default();
        for s in [0u32, 2, 3, 4] {
            r.on_packet(T0, s, item(s), &[], &mut got);
        }
        assert_eq!(got.0, [0, 2, 3, 4]);
        assert_eq!(r.stats().skipped_full, 1);
    }

    #[test]
    fn lanes_are_independent() {
        let mut r = Reorder::<8>::default();
        let mut got = Got::default();
        let other = Item {
            flow_label: 6,
            ..item(0)
        };
        r.on_packet(T0, 10, item(0), &[], &mut got);
        r.on_packet(T0, 12, item(0), &[], &mut got); // lane of 5 waits for 11
        r.on_packet(T0, 70, other, &[], &mut got);
        r.on_packet(T0, 71, other, &[], &mut got);
        assert_eq!(got.0, [10, 70, 71]);
    }

    #[test]
    fn sequence_wraps() {
        let mut r = Reorder::<8>::default();
        let mut got = Got::default();
        for s in [u32::MAX - 1, 0, u32::MAX, 1] {
            r.on_packet(T0, s, item(0), &[], &mut got);
        }
        assert_eq!(got.0, [u32::MAX - 1, u32::MAX, 0, 1]);
    }
}
