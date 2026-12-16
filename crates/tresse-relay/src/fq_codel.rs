//! The ingress queue of striped frames (ADR 0021): FQ-CoDel.
//!
//! A striped flow has no window of its own end to end; the paths' windows
//! (`Path::stripe_window`) keep their queues short, and what does not fit
//! waits here, not in a path's bottleneck. This is FQ-CoDel as RFC 8290
//! specifies it, with CoDel (RFC 8289) on each flow's queue:
//!
//! - one queue per flow (hashed), served by deficit round robin with a
//!   quantum of one MTU; a flow that becomes active goes first (new
//!   list), so sparse flows (a call, a DNS query) pass before backlogged
//!   ones (RFC 8290 §4.2);
//! - CoDel on each queue: the minimum sojourn time over an interval
//!   against a target; once above for a whole interval, drops spaced by
//!   `interval / sqrt(count)` (RFC 8289 §3, §5). The flows inside the
//!   tunnel run their own congestion control (QUIC, RTP with GCC), which
//!   reads these drops as the bottleneck's;
//! - over the memory limit, drops from the head of the fattest queue
//!   (RFC 8290 §4.1), never from a sparse flow.
//!
//! The target is not CoDel's 5 ms: room in the paths' windows comes back
//! with their acknowledgements, once per feedback interval, so a frame
//! waits that long without any standing queue; RFC 8290 §5.2.2 asks for a
//! target of at least the link's own granularity (the transmission time
//! of one MTU, there).

use std::collections::VecDeque;
use std::time::Duration;

use tresse_core::Instant;

/// Queues (flows hashed into them). RFC 8290 uses 1024 for a router; one
/// session carries far fewer flows at once.
pub const QUEUES: usize = 64;
/// Deficit round robin quantum: one Ethernet MTU (RFC 8290 §5.2.4).
const QUANTUM: i64 = 1514;
/// A queue holding no more than this is never dropped from by CoDel: an
/// MTU (RFC 8289 §4.1).
const MAX_PACKET: usize = 1514;

/// Parameters of the queue.
#[derive(Debug, Clone, Copy)]
pub struct FqCodelConfig {
    /// CoDel target (see the module documentation).
    pub target: Duration,
    /// CoDel interval: about the largest RTT of the flows (RFC 8289 §4.2).
    pub interval: Duration,
    /// Bytes all queues together may hold (RFC 8290 §4.1).
    pub limit: usize,
}

impl Default for FqCodelConfig {
    fn default() -> Self {
        Self {
            target: Duration::from_millis(20),
            interval: Duration::from_millis(100),
            limit: 1024 * 1024,
        }
    }
}

/// One waiting frame.
#[derive(Debug)]
pub struct Item {
    pub flow: u32,
    pub frame: Vec<u8>,
    at: Instant,
}

/// Counters of the queue.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FqCodelStats {
    pub enqueued: u64,
    /// Dropped by CoDel (a standing queue).
    pub codel_drops: u64,
    /// Dropped from the fattest queue at the memory limit.
    pub overlimit_drops: u64,
    /// Dropped because no path can carry anything.
    pub flushed: u64,
}

#[derive(Debug, Default)]
struct Codel {
    first_above: Option<Instant>,
    dropping: bool,
    count: u32,
    lastcount: u32,
    drop_next: Instant,
}

#[derive(Debug, Default)]
struct FlowQueue {
    items: VecDeque<Item>,
    bytes: usize,
    deficit: i64,
    listed: bool,
    codel: Codel,
}

/// FQ-CoDel over [`QUEUES`] queues.
#[derive(Debug)]
pub struct FqCodel {
    cfg: FqCodelConfig,
    queues: Vec<FlowQueue>,
    new_flows: VecDeque<usize>,
    old_flows: VecDeque<usize>,
    bytes: usize,
    stats: FqCodelStats,
}

impl FqCodel {
    pub fn new(cfg: FqCodelConfig) -> Self {
        Self {
            cfg,
            queues: (0..QUEUES).map(|_| FlowQueue::default()).collect(),
            new_flows: VecDeque::new(),
            old_flows: VecDeque::new(),
            bytes: 0,
            stats: FqCodelStats::default(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.bytes == 0
    }

    /// Bytes waiting.
    pub fn bytes(&self) -> usize {
        self.bytes
    }

    /// How long the oldest frame has waited.
    pub fn oldest(&self, now: Instant) -> Duration {
        self.queues
            .iter()
            .filter_map(|q| q.items.front())
            .map(|i| now.saturating_since(i.at))
            .max()
            .unwrap_or_default()
    }

    pub fn stats(&self) -> FqCodelStats {
        self.stats
    }

    fn bucket(flow: u32) -> usize {
        // Fibonacci hashing of the flow id (chosen by the client).
        (flow.wrapping_mul(0x9E37_79B1) >> 26) as usize % QUEUES
    }

    /// Queue a frame of `flow` (RFC 8290 §4.1).
    pub fn enqueue(&mut self, now: Instant, flow: u32, frame: Vec<u8>) {
        let b = Self::bucket(flow);
        let len = frame.len();
        let Some(q) = self.queues.get_mut(b) else {
            return;
        };
        q.items.push_back(Item {
            flow,
            frame,
            at: now,
        });
        q.bytes += len;
        self.bytes += len;
        self.stats.enqueued += 1;
        if !q.listed {
            q.listed = true;
            q.deficit = QUANTUM;
            self.new_flows.push_back(b);
        }
        while self.bytes > self.cfg.limit {
            self.drop_from_fattest();
        }
    }

    /// Over the limit: the head of the queue holding the most bytes.
    fn drop_from_fattest(&mut self) {
        let Some((b, _)) = self.queues.iter().enumerate().max_by_key(|(_, q)| q.bytes) else {
            return;
        };
        if let Some(q) = self.queues.get_mut(b)
            && let Some(it) = q.items.pop_front()
        {
            q.bytes -= it.frame.len();
            self.bytes -= it.frame.len();
            self.stats.overlimit_drops += 1;
        } else {
            // Nothing anywhere: the count is wrong; start again.
            self.bytes = 0;
        }
    }

    /// Next frame to send (RFC 8290 §4.2), CoDel applied to its queue.
    pub fn dequeue(&mut self, now: Instant) -> Option<Item> {
        loop {
            let (b, from_new) = match (self.new_flows.front(), self.old_flows.front()) {
                (Some(&b), _) => (b, true),
                (None, Some(&b)) => (b, false),
                (None, None) => return None,
            };
            let q = self.queues.get_mut(b)?;
            if q.deficit <= 0 {
                q.deficit += QUANTUM;
                let list = if from_new {
                    &mut self.new_flows
                } else {
                    &mut self.old_flows
                };
                list.pop_front();
                self.old_flows.push_back(b);
                continue;
            }
            let item = self.codel_dequeue(b, now);
            let q = self.queues.get_mut(b)?;
            match item {
                Some(it) => {
                    q.deficit -= it.frame.len() as i64;
                    return Some(it);
                }
                None => {
                    // Empty: a new queue goes to the old list once, so it
                    // cannot jump the line again at once (§4.2); an old
                    // one leaves the lists.
                    if from_new {
                        self.new_flows.pop_front();
                        self.old_flows.push_back(b);
                    } else {
                        self.old_flows.pop_front();
                        q.listed = false;
                    }
                }
            }
        }
    }

    /// RFC 8289 §5.5 `dodequeue`: the head, and whether its queue has
    /// stayed above the target for an interval.
    fn do_dequeue(&mut self, b: usize, now: Instant) -> (Option<Item>, bool) {
        let (target, interval) = (self.cfg.target, self.cfg.interval);
        let Some(q) = self.queues.get_mut(b) else {
            return (None, false);
        };
        let Some(it) = q.items.pop_front() else {
            q.codel.first_above = None;
            return (None, false);
        };
        q.bytes -= it.frame.len();
        self.bytes -= it.frame.len();
        let sojourn = now.saturating_since(it.at);
        let mut ok_to_drop = false;
        if sojourn < target || q.bytes <= MAX_PACKET {
            q.codel.first_above = None;
        } else {
            match q.codel.first_above {
                None => q.codel.first_above = Some(now + interval),
                Some(t) if now >= t => ok_to_drop = true,
                Some(_) => {}
            }
        }
        (Some(it), ok_to_drop)
    }

    /// RFC 8289 §5.6 `dequeue`, on queue `b`.
    fn codel_dequeue(&mut self, b: usize, now: Instant) -> Option<Item> {
        let interval = self.cfg.interval;
        let (mut item, mut ok) = self.do_dequeue(b, now);
        let dropping = self.queues.get(b).is_some_and(|q| q.codel.dropping);
        if dropping {
            if !ok {
                self.codel_mut(b).dropping = false;
            }
            while self
                .codel(b)
                .is_some_and(|c| c.dropping && now >= c.drop_next)
            {
                if item.take().is_some() {
                    self.stats.codel_drops += 1;
                }
                let c = self.codel_mut(b);
                c.count = c.count.saturating_add(1);
                (item, ok) = self.do_dequeue(b, now);
                let c = self.codel_mut(b);
                if ok {
                    c.drop_next = control_law(c.drop_next, interval, c.count);
                } else {
                    c.dropping = false;
                }
            }
        } else if ok {
            if item.take().is_some() {
                self.stats.codel_drops += 1;
            }
            (item, _) = self.do_dequeue(b, now);
            let c = self.codel_mut(b);
            c.dropping = true;
            // Re-entering soon after the last drop state: start from its
            // drop rate (§5.5).
            let delta = c.count.saturating_sub(c.lastcount);
            c.count = 1;
            if delta > 1 && now.saturating_since(c.drop_next) < interval.saturating_mul(16) {
                c.count = delta;
            }
            c.drop_next = control_law(now, interval, c.count);
            c.lastcount = c.count;
        }
        item
    }

    fn codel(&self, b: usize) -> Option<&Codel> {
        self.queues.get(b).map(|q| &q.codel)
    }

    fn codel_mut(&mut self, b: usize) -> &mut Codel {
        // `b` always comes from the lists, built from valid buckets.
        let i = b % QUEUES;
        &mut self.queues[i].codel
    }

    /// Nothing can carry anything (no usable path): empty the queue.
    pub fn flush(&mut self) {
        for q in &mut self.queues {
            self.stats.flushed += q.items.len() as u64;
            q.items.clear();
            q.bytes = 0;
            q.listed = false;
            q.codel = Codel::default();
        }
        self.new_flows.clear();
        self.old_flows.clear();
        self.bytes = 0;
    }
}

/// `t + interval / sqrt(count)` (RFC 8289 §3.3, §5.6).
fn control_law(t: Instant, interval: Duration, count: u32) -> Instant {
    let root = u64::from(count.max(1)).isqrt().max(1);
    let us = u64::try_from(interval.as_micros()).unwrap_or(u64::MAX) / root;
    t + Duration::from_micros(us)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    fn at(ms: u64) -> Instant {
        Instant::from_micros(ms * 1000)
    }

    #[test]
    fn a_sparse_flow_passes_a_backlogged_one() {
        let mut q = FqCodel::new(FqCodelConfig::default());
        for _ in 0..20 {
            q.enqueue(at(0), 1, vec![0; 1200]);
        }
        q.dequeue(at(0)).unwrap();
        q.enqueue(at(1), 2, vec![0; 160]);
        // Flow 2 is new: served once flow 1 has used its quantum, before
        // the rest of its backlog (RFC 8290 §4.2).
        let next: Vec<u32> = (0..3)
            .filter_map(|_| q.dequeue(at(1)))
            .map(|i| i.flow)
            .collect();
        assert_eq!(next, [1, 2, 1], "{next:?}");
    }

    #[test]
    fn the_limit_drops_from_the_fattest_queue() {
        let cfg = FqCodelConfig {
            limit: 10_000,
            ..FqCodelConfig::default()
        };
        let mut q = FqCodel::new(cfg);
        q.enqueue(at(0), 7, vec![0; 160]);
        for _ in 0..20 {
            q.enqueue(at(0), 1, vec![0; 1000]);
        }
        assert!(q.bytes() <= 10_000);
        assert!(q.stats().overlimit_drops > 0);
        let flows: Vec<u32> = std::iter::from_fn(|| q.dequeue(at(0)))
            .map(|i| i.flow)
            .collect();
        assert!(flows.contains(&7), "the sparse flow kept its frame");
    }

    #[test]
    fn a_burst_that_drains_is_not_dropped() {
        let mut q = FqCodel::new(FqCodelConfig::default());
        for _ in 0..50 {
            q.enqueue(at(0), 1, vec![0; 1200]);
        }
        // Served within 50 ms: above the target, but for less than an
        // interval.
        let mut n = 0;
        for ms in 0..50 {
            if q.dequeue(at(ms)).is_some() {
                n += 1;
            }
        }
        assert_eq!(n, 50);
        assert_eq!(q.stats().codel_drops, 0);
    }

    #[test]
    fn a_standing_queue_is_dropped_from() {
        let mut q = FqCodel::new(FqCodelConfig::default());
        // Arrivals faster than service, for a second: the sojourn stays
        // above the target.
        let mut t = 0;
        while t < 1000 {
            for _ in 0..3 {
                q.enqueue(at(t), 1, vec![0; 1200]);
            }
            for _ in 0..2 {
                q.dequeue(at(t));
            }
            t += 10;
        }
        assert!(q.stats().codel_drops > 0);
    }

    #[test]
    fn control_law_spaces_drops_by_the_square_root() {
        let i = Duration::from_millis(100);
        assert_eq!(control_law(at(0), i, 1), at(100));
        assert_eq!(control_law(at(0), i, 4), at(50));
    }
}
