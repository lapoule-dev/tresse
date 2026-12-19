//! Bench of the probabilistic path decision rule (`decide.rs`,
//! `docs/research/path-decision-rule.md`) against today's rule and
//! fixed thresholds, on 1 to 10 links.
//!
//! `cargo run --release -p tresse-sim --example path_decision [trials]`
//!
//! An optimiser (multi-objective TPE) tunes the rule's constants and, with
//! as many trials, the fixed thresholds it competes with. What it finds is
//! then measured on seeds, and a scenario, it never saw.
//!
//! A packet-level model of one sender, not the engine: it judges the
//! decisions alone. Audio, video and SSH share the links with a download
//! that takes all it can get and is delivered in order, so a packet stuck
//! on a dead link ends up blocking it. Links have a rate and a queue: a copy
//! takes the room of data, and the download delays the voice. They hand
//! over, black out, hold, slow down or lose packets. The peer reports what
//! arrived on the same link, so reports suffer what data suffers.
//!
//! Three costs are minimised together: the delay of interactive packets
//! above what the best empty link of the moment would do, the share of the
//! links' capacity the download does not get, and the bytes sent on
//! suspicion (copies, moves, probes, reports). The point kept is the elbow
//! of the front.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use optimizer::multi_objective::MultiObjectiveStudy;
use optimizer::prelude::*;
use tresse_core::Instant;
use tresse_sim::Rng;

// Parts of it only its own tests use.
#[allow(dead_code)]
mod decide;
use decide::{Budget, DecideConfig, Decider, ONE, Verdict};

const MAX: usize = 10;
/// Bytes on the wire, IP and UDP headers included.
const BULK_WIRE: u32 = 1360;
const REPORT_WIRE: u32 = 92;
const PROBE_WIRE: u32 = 71;
/// What the download's receiver holds out of order: TCP's usual maximum.
const RX_WINDOW: u64 = 4 << 20;
/// An interactive packet not there by then counts as this late, ms.
const GIVE_UP: u64 = 5000;
/// Nothing counts before, ms: every policy learns its links.
const WARM: u64 = 2000;

#[derive(Clone, Copy, PartialEq)]
enum Fault {
    /// Everything sent is lost.
    Cut,
    /// Everything sent waits for the end.
    Hold,
    /// Extra one-way delay, ms.
    Slow(u64),
    /// Losses, per thousand.
    Lossy(u64),
    /// Rate left, per cent.
    Rate(u64),
}

struct Link {
    owd: u64,
    jitter: u64,
    kbps: u64,
    /// Queue in front of the rate, µs.
    buffer: u64,
    faults: Vec<(u64, u64, Fault)>,
    rng: Rng,
    last: [u64; 2],
    /// When the queue is empty, µs.
    free_at: u64,
    cursor: usize,
}

/// What the faults make of a link at one instant.
#[derive(Clone, Copy)]
struct Weather {
    /// Sending starts then, ms; `None` if all is lost.
    from: Option<u64>,
    extra: u64,
    lossy: u64,
    kbps: u64,
}

impl Link {
    fn weather(&self, t: u64) -> Weather {
        let mut w = Weather {
            from: Some(t),
            extra: 0,
            lossy: 2,
            kbps: self.kbps,
        };
        for &(a, b, f) in &self.faults[self.cursor..] {
            if a > t {
                break;
            }
            if t >= b {
                continue;
            }
            match f {
                Fault::Cut => w.from = None,
                Fault::Hold => w.from = w.from.map(|x| x.max(b)),
                Fault::Slow(ms) => w.extra += ms,
                Fault::Lossy(p) => w.lossy = w.lossy.max(p),
                Fault::Rate(pct) => w.kbps = (w.kbps * pct / 100).max(50),
            }
        }
        w
    }

    /// Forget faults long over.
    fn advance(&mut self, t: u64) {
        while self
            .faults
            .get(self.cursor)
            .is_some_and(|f| f.1 + 20_000 < t)
        {
            self.cursor += 1;
        }
    }

    /// Arrival, ms, of `len` bytes sent at `t`.
    fn carry(&mut self, t: u64, len: u32) -> Option<u64> {
        let w = self.weather(t);
        let from = w.from?;
        let start = self.free_at.max(from * 1000);
        if start - from * 1000 > self.buffer {
            return None;
        }
        let done = start + u64::from(len) * 8_000 / w.kbps;
        self.free_at = done;
        if self.rng.chance(w.lossy) {
            return None;
        }
        let at = done.div_ceil(1000) + self.owd + w.extra + self.wobble();
        Some(self.in_order(at, 0))
    }

    /// Arrival of a report: the way back is not loaded.
    fn back(&mut self, t: u64) -> Option<u64> {
        let w = self.weather(t);
        let from = w.from?;
        if self.rng.chance(w.lossy) {
            return None;
        }
        let at = from + self.owd + w.extra + self.wobble();
        Some(self.in_order(at, 1))
    }

    /// Jitter with a tail: the product of two uniform draws.
    fn wobble(&mut self) -> u64 {
        self.rng.below(self.jitter + 1) * self.rng.below(5) / 2
    }

    fn in_order(&mut self, at: u64, dir: usize) -> u64 {
        self.last[dir] = self.last[dir].max(at);
        self.last[dir]
    }
}

/// About `mean` ms, exponential.
fn gap(r: &mut Rng, mean: u64) -> u64 {
    let u = (r.below(1_000_000) + 1) as f64 / 1_000_000.0;
    (-u.ln() * mean as f64) as u64 + 1
}

type Faults = Vec<(u64, u64, Fault)>;

fn handovers(r: &mut Rng, end: u64, every: u64, fail: u64, out: &mut Faults) {
    let mut t = gap(r, every);
    while t < end {
        // Another cell, another share of it.
        let next = t + gap(r, every);
        out.push((t, next, Fault::Rate(20 + r.below(80))));
        if r.chance(fail) {
            // A failed handover: 1 to 10 s without anything (Polycorn).
            out.push((t, t + 1000 + r.below(9000), Fault::Cut));
        } else {
            out.push((t, t + 20 + r.below(80), Fault::Hold));
        }
        t = next;
    }
}

fn faults(name: &str, i: usize, r: &mut Rng, shared: &mut Rng, end: u64) -> Faults {
    let mut f = Vec::new();
    match name {
        "tgv" => handovers(r, end, 8000, 60, &mut f),
        "tunnels" => {
            // The same tunnels for all; the edges differ by operator.
            let mut t = gap(shared, 30_000);
            while t < end {
                let len = 2000 + shared.below(15_000);
                if r.chance(850) {
                    f.push((t + r.below(800), t + len - r.below(800), Fault::Cut));
                }
                t += len + gap(shared, 30_000);
            }
            handovers(r, end, 15_000, 30, &mut f);
        }
        "same-operator" => {
            // Links go by pairs on one operator: their failures are common.
            let mut pair = Rng::new(shared.next_u64() ^ (i as u64 / 2 + 1));
            handovers(&mut pair, end, 9000, 150, &mut f);
        }
        "car" => {
            handovers(r, end, 25_000, 20, &mut f);
            let mut t = gap(r, 9000);
            while t < end {
                let len = 300 + r.below(2500);
                f.push((t, t + len, Fault::Slow(60 + r.below(300))));
                t += len + gap(r, 9000);
            }
        }
        "wifi" => {
            let mut t = gap(r, 1500);
            while t < end {
                let len = 20 + gap(r, 80).min(1500);
                f.push((t, t + len, Fault::Hold));
                t += len + gap(r, 1500);
            }
        }
        "lossy" => {
            let mut t = gap(r, 6000);
            while t < end {
                let len = 500 + r.below(4000);
                f.push((t, t + len, Fault::Lossy(100 + r.below(500))));
                t += len + gap(r, 6000);
            }
        }
        "leo" => {
            let mut t = r.below(15_000);
            while t < end {
                f.push((t, t + 60 + r.below(100), Fault::Hold));
                if r.chance(100) {
                    f.push((t + 200, t + 200 + gap(r, 1000), Fault::Cut));
                }
                t += 15_000;
            }
        }
        "mixed" => {
            let name = ["tgv", "wifi", "car", "leo", "lossy"][i % 5];
            return faults(name, i, r, shared, end);
        }
        _ => {}
    }
    f.sort_by_key(|x| x.0);
    f
}

/// What a packet belongs to.
#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Audio = 0,
    Video = 1,
    Ssh = 2,
    Bulk = 3,
}

struct Packet {
    sent: u64,
    kind: Kind,
    wire: u32,
    /// The best empty link's delay when it was sent.
    ideal: Option<u64>,
    /// Earliest arrival of its copies.
    arrives: Option<u64>,
    acked: bool,
    copied: bool,
    /// Known lost, and nothing sent since.
    lost: bool,
    /// First link, and the copy's.
    links: [usize; 2],
    /// When the rule looks at it again.
    next: u64,
    /// Copies made, and when the last one left.
    tries: u8,
    last: u64,
}

impl Packet {
    /// Link of the latest transmission.
    fn on(&self) -> usize {
        self.links[usize::from(self.copied)]
    }
}

/// One transmission.
#[derive(Clone, Copy)]
struct Leg {
    /// `None` for a probe.
    packet: Option<usize>,
    sent: u64,
    arrives: Option<u64>,
    wire: u32,
}

#[derive(Clone, Copy, Debug)]
enum Policy {
    /// 60 ms of silence or of delay; interactive always doubled.
    Today,
    /// Copy interactive `rt` ms after the usual round trip (at once if 0),
    /// move bulk `bulk` ms after it, use paths heard within `fresh` ms.
    Fixed { rt: u64, bulk: u64, fresh: u64 },
    /// The decision rule; a copy must gain `price` per KiB, of `ONE`, and
    /// `crowd` more on a full link; an interactive packet is worth its full
    /// price until `horizon` ms.
    Rule {
        cfg: DecideConfig,
        price: u32,
        crowd: u32,
        horizon: u64,
    },
}

/// A policy, and what every policy needs.
#[derive(Clone, Copy, Debug)]
struct Setup {
    policy: Policy,
    /// Between two reports of the peer, ms.
    report: u64,
    /// Between two probes of a link, used or not, ms.
    idle: u64,
    /// Congestion window over the bandwidth-delay product, per cent.
    gain: u64,
    /// Probe silent links by Whittle's index, above this price, instead of
    /// each time their silence gets half as likely.
    whittle: Option<f64>,
    /// How the rule picks the first link of an interactive packet.
    start: Start,
    trial: Trial,
}

/// Changes to the rule under trial, one by one.
#[derive(Clone, Copy, Debug, Default)]
struct Trial {
    /// Move bulk only if it stays stuck past the other link's delay, queue
    /// included, with this probability, per cent; 0: compare medians.
    stuck: u32,
    /// New bulk goes only to links heard within so many ms; 0: to any.
    bulk_fresh: u64,
    /// Past the horizon, copy to the best fresh link instead of `move_to`.
    after: bool,
    /// Video is priced as audio is.
    flat: bool,
    /// Copies go to the best fresh link, the rule choosing only when.
    target: bool,
    /// Copies allowed beyond the first, for every policy.
    more: u8,
}

#[derive(Clone, Copy, Debug)]
enum Start {
    /// Lowest risk of missing the horizon.
    Risk,
    /// As the fixed thresholds: heard within so many ms, then lowest
    /// `srtt + 4 var`.
    Fresh(u64),
}

const TODAY: Setup = Setup {
    policy: Policy::Today,
    report: 20,
    idle: 100,
    gain: 200,
    whittle: None,
    start: Start::Risk,
    trial: Trial {
        stuck: 0,
        bulk_fresh: 0,
        after: false,
        flat: false,
        target: false,
        more: 0,
    },
};

#[derive(Default, Clone, Copy)]
struct Score {
    /// Audio, video, SSH: packets some link could carry at once, sum of
    /// their delays above the best empty link's, those over 150 ms more.
    n: [u64; 3],
    excess: [u64; 3],
    late: [u64; 3],
    /// Bytes of the download in order, of the interactive flows, and what
    /// the links could carry.
    got: u64,
    other: u64,
    capacity: u64,
    /// Bytes sent on suspicion: copies, moves, probes, reports.
    copies: u64,
    moves: u64,
    probes: u64,
    reports: u64,
    secs: u64,
    download: bool,
}

impl Score {
    fn latency(&self, k: usize) -> f64 {
        self.excess[k] as f64 / self.n[k].max(1) as f64
    }

    /// Delay above the best empty link, ms, the three flows weighing
    /// alike; capacity the download misses, %; bytes on suspicion, kB/s.
    fn costs(&self) -> [f64; 3] {
        let room = self.capacity.saturating_sub(self.other).max(1) as f64;
        let bytes = self.copies + self.moves + self.probes + self.reports;
        [
            (self.latency(0) + self.latency(1) + self.latency(2)) / 3.0,
            (100.0 - self.got as f64 * 100.0 / room).max(0.0),
            bytes as f64 / 1000.0 / self.secs.max(1) as f64,
        ]
    }
}

/// What the sender measures of a link, whatever the policy.
#[derive(Clone)]
struct Known {
    heard: u64,
    srtt: f64,
    var: f64,
    floor: f64,
    rtt: f64,
    /// Today's judgement: out of service.
    out: bool,
    legs: VecDeque<Leg>,
    in_flight: u64,
    /// Legs whose bulk was already moved, from the front.
    moved: usize,
    /// Delivery rate: the best of the last windows, bytes/s.
    rate: f64,
    rate_at: u64,
    acked: u64,
    since: u64,
    /// Good and bad slots, and how many followed a good one by a good
    /// one, a bad one by a good one.
    slots: [f64; 4],
    /// Latest answer, and latest probe.
    answered: u64,
    probed: u64,
}

impl Known {
    fn window(&self, s: &Setup) -> u64 {
        let span = (self.floor.min(1000.0) + s.report as f64) / 1000.0;
        ((self.rate * span * s.gain as f64 / 100.0) as u64).max(32 * 1024)
    }

    fn queue_ms(&self) -> f64 {
        self.in_flight as f64 * 1000.0 / self.rate.max(50_000.0)
    }
}

/// Slots to let pass between two probes of a silent link: the first at
/// which Whittle's index of a Gilbert-Elliott channel last seen bad reaches
/// `price` (Liu and Zhao, 2010, theorem 4, positively correlated channel,
/// average reward). `p01` and `p11` are the chances that a slot is good
/// after a bad and a good one.
fn whittle_slots(p01: f64, p11: f64, price: f64, most: u64) -> u64 {
    let steady = p01 / (1.0 - p11 + p01);
    // Belief after k slots unseen.
    let belief = |k: u64| steady - (p11 - p01).powi(k as i32) * (steady - p01);
    (0..most)
        .find(|&k| {
            let (w, next, l) = (belief(k), belief(k + 1), (k + 1) as f64);
            let index = if k == 0 {
                w
            } else {
                ((w - next) * (l + 1.0) + next) / (1.0 - p11 + (w - next) * l + next)
            };
            index >= price
        })
        .unwrap_or(most)
        .max(1)
}

struct Report {
    at: u64,
    link: usize,
    /// Everything arrived on the link up to then.
    upto: u64,
}

struct Sim {
    setup: Setup,
    links: Vec<Link>,
    known: Vec<Known>,
    packets: Vec<Packet>,
    d: Decider<MAX>,
}

impl Sim {
    /// Send packet `p` on `to`.
    fn send(&mut self, t: u64, p: usize, to: usize) {
        let wire = self.packets[p].wire;
        let arrives = self.links[to].carry(t, wire);
        let x = &mut self.packets[p];
        x.arrives = match (x.arrives, arrives) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        x.lost = false;
        self.known[to].legs.push_back(Leg {
            packet: Some(p),
            sent: t,
            arrives,
            wire,
        });
        self.known[to].in_flight += u64::from(wire);
        self.d.on_sent(to, Instant::from_micros(t * 1000));
    }

    fn room(&self, i: usize) -> bool {
        let k = &self.known[i];
        k.in_flight + u64::from(BULK_WIRE) <= k.window(&self.setup)
    }

    /// Best path but `except` for today's rule and the thresholds: lowest
    /// `srtt + 4 var` among those in service, or among all if none is.
    fn best(&self, except: usize, serves: impl Fn(&Known) -> bool) -> Option<usize> {
        let pick = |strict: bool| {
            (0..self.known.len())
                .filter(|&i| i != except && (!strict || serves(&self.known[i])))
                .min_by(|&a, &b| {
                    let f = |i: usize| self.known[i].srtt + 4.0 * self.known[i].var;
                    f(a).total_cmp(&f(b))
                })
        };
        pick(true).or_else(|| pick(false))
    }
}

fn run(setup: Setup, name: &str, n: usize, seed: u64, secs: u64) -> Score {
    let end = secs * 1000;
    let Setup {
        policy,
        report,
        idle,
        ..
    } = setup;
    let shared_seed = Rng::new(seed * 7919 + 1).next_u64();
    let links: Vec<Link> = (0..n)
        .map(|i| {
            let mut r = Rng::new(seed * 1000 + i as u64 * 17 + 3);
            let mut sh = Rng::new(shared_seed);
            let faults = faults(name, i, &mut r, &mut sh, end);
            Link {
                owd: 12 + r.below(40),
                jitter: 2 + r.below(8),
                kbps: 2000 + r.below(8000),
                buffer: (60 + r.below(200)) * 1000,
                faults,
                rng: r,
                last: [0; 2],
                free_at: 0,
                cursor: 0,
            }
        })
        .collect();
    let (cfg, price, crowd, horizon) = match policy {
        Policy::Rule {
            cfg,
            price,
            crowd,
            horizon,
        } => (cfg, price, crowd, horizon),
        _ => (DecideConfig::default(), 0, 0, GIVE_UP),
    };
    let rule = matches!(policy, Policy::Rule { .. });
    let mut d = Decider::new(cfg);
    for i in 0..n {
        let budget = Budget {
            per_kib: price,
            crowded_per_kib: crowd,
            ..Budget::FREE
        };
        d.open(i, Instant::from_micros(0), budget);
    }
    let blank = Known {
        heard: 0,
        srtt: 100.0,
        var: 50.0,
        floor: 1e9,
        rtt: 100.0,
        out: false,
        legs: VecDeque::new(),
        in_flight: 0,
        moved: 0,
        rate: 0.0,
        rate_at: 0,
        acked: 0,
        since: 0,
        slots: [0.0; 4],
        answered: 0,
        probed: 0,
    };
    let mut w = Sim {
        setup,
        links,
        known: vec![blank; n],
        packets: Vec::new(),
        d,
    };
    // Every other seed has a download.
    let download = seed % 2 == 1;
    let mut s = Score {
        download,
        ..Score::default()
    };
    let mut talk = Rng::new(seed ^ 0x55aa);
    let mut next_key = 100;
    let mut reports: Vec<Report> = Vec::new();
    // Interactive packets not yet acknowledged nor copied.
    let mut open: Vec<usize> = Vec::new();
    // The download: packets in order, those to send again, first not acked.
    let mut stream: Vec<usize> = Vec::new();
    let mut again: VecDeque<usize> = VecDeque::new();
    let mut una = 0;
    let mut waits = vec![0.0f64; n];
    let ms = Duration::from_millis;

    for t in 0..end {
        let now = Instant::from_micros(t * 1000);
        let counted = t > WARM;
        // Reports leave each link out of step with each other.
        for i in 0..n {
            w.links[i].advance(t);
            if counted {
                let sky = w.links[i].weather(t);
                if sky.from == Some(t) {
                    s.capacity += sky.kbps * (1000 - sky.lossy) / 8000;
                }
            }
            if t % report == (i as u64 * 7) % report {
                if counted {
                    s.reports += u64::from(REPORT_WIRE);
                }
                if let Some(at) = w.links[i].back(t) {
                    reports.push(Report {
                        at,
                        link: i,
                        upto: t,
                    });
                }
            }
        }
        // Reports arrive.
        let mut k = 0;
        while k < reports.len() {
            if reports[k].at > t {
                k += 1;
                continue;
            }
            let r = reports.swap_remove(k);
            let i = r.link;
            w.known[i].heard = t;
            // Links keep order: what arrived is a prefix, and what is
            // missing in it is lost.
            let told = w.known[i]
                .legs
                .iter()
                .take_while(|l| l.arrives.is_none_or(|a| a <= r.upto))
                .enumerate()
                .filter(|(_, l)| l.arrives.is_some())
                .last()
                .map_or(0, |(k, _)| k + 1);
            let mut bytes = 0;
            let mut latest = None;
            for _ in 0..told {
                let Some(l) = w.known[i].legs.pop_front() else {
                    break;
                };
                w.known[i].in_flight -= u64::from(l.wire);
                w.known[i].moved = w.known[i].moved.saturating_sub(1);
                if l.arrives.is_some() {
                    let more = !w.known[i].legs.is_empty();
                    w.d.on_ack(i, now, Instant::from_micros(l.sent * 1000), more);
                    bytes += u64::from(l.wire);
                    latest = Some(l.sent);
                    if let Some(p) = l.packet {
                        w.packets[p].acked = true;
                    }
                } else {
                    w.d.on_lost(i);
                    if let Some(p) = l.packet {
                        let x = &mut w.packets[p];
                        let other = x.on() != i;
                        if !x.acked && !(other && x.kind != Kind::Bulk) {
                            x.lost = true;
                            x.next = t;
                            if x.kind == Kind::Bulk && !x.copied {
                                again.push_back(p);
                            } else if x.kind == Kind::Bulk {
                                // Moved already: again only if that failed too.
                                x.copied = false;
                                if x.links[1] == i {
                                    again.push_back(p);
                                }
                            }
                        }
                    }
                }
            }
            for &p in &open {
                if w.packets[p].on() == i {
                    w.packets[p].next = t;
                }
            }
            let x = &mut w.known[i];
            x.acked += bytes;
            let span = t - x.since;
            if span >= (2 * report).max(40) {
                let rate = x.acked as f64 * 1000.0 / span as f64;
                if rate >= x.rate || t - x.rate_at > 1000 {
                    (x.rate, x.rate_at) = (rate, t);
                }
                (x.acked, x.since) = (0, t);
            }
            if let Some(sent) = latest {
                let bad = ((t - x.answered) / report).saturating_sub(1) as f64;
                let [good, bads, gg, bg] = &mut x.slots;
                if bad > 0.0 {
                    (*good, *bads, *bg) = (*good + 1.0, *bads + bad, *bg + 1.0);
                } else {
                    (*good, *gg) = (*good + 1.0, *gg + 1.0);
                }
                if *good + *bads > f64::from(cfg.memory) {
                    x.slots = x.slots.map(|v| v / 2.0);
                }
                x.answered = t;
                let rtt = (t - sent) as f64;
                x.var += ((rtt - x.srtt).abs() - x.var) / 4.0;
                x.srtt += (rtt - x.srtt) / 8.0;
                x.floor = x.floor.min(rtt);
                x.rtt = rtt;
            }
        }
        while stream.get(una).is_some_and(|&p| w.packets[p].acked) {
            una += 1;
        }
        // Today's judgement.
        for x in &mut w.known {
            let quiet = t - x.heard > 60;
            let shift = (x.rtt - x.floor).max(0.0);
            x.out = if x.out {
                quiet || shift > 30.0
            } else {
                quiet || shift > 60f64.max(4.0 * x.var)
            };
        }
        for i in 0..n {
            let due = match setup.whittle {
                Some(price) if rule => {
                    let x = &w.known[i];
                    let [good, bad, gg, bg] = x.slots;
                    let silent = !x.legs.is_empty()
                        && t > x.answered + report + (x.srtt + 4.0 * x.var) as u64;
                    silent && {
                        let p01 = (bg + 1.0) / (bad + 2.0);
                        let p11 = ((gg + 1.0) / (good + 2.0)).max(p01);
                        let k = whittle_slots(p01, p11, price, 2000 / report);
                        t >= x.probed.max(x.answered) + k * report
                    }
                }
                _ => rule && w.d.next_probe(i).is_some_and(|p| p <= now),
            };
            if rule {
                let x = &w.known[i];
                let load = x.in_flight as f64 / x.window(&setup) as f64;
                w.d.set_load(i, (load.min(1.0) * f64::from(ONE)) as u32);
            }
            if t % idle == (i as u64 * 10) % idle || due {
                let arrives = w.links[i].carry(t, PROBE_WIRE);
                w.known[i].legs.push_back(Leg {
                    packet: None,
                    sent: t,
                    arrives,
                    wire: PROBE_WIRE,
                });
                w.known[i].in_flight += u64::from(PROBE_WIRE);
                w.known[i].probed = t;
                if counted {
                    s.probes += u64::from(PROBE_WIRE);
                }
                if due {
                    w.d.on_probe(i, now);
                } else {
                    w.d.on_sent(i, now);
                }
            }
        }
        // New interactive packets: 64 kbit/s of audio, 2.3 Mbit/s of video
        // in images of 8 packets, a key now and then.
        let mut new: Vec<(Kind, u32)> = Vec::new();
        if t % 20 == 0 {
            new.push((Kind::Audio, 220));
        }
        if t % 33 == 5 {
            new.extend([(Kind::Video, 1260); 8]);
        }
        if t == next_key {
            new.push((Kind::Ssh, 160));
            next_key = t + gap(&mut talk, 200);
        }
        let serves = |k: &Known| match policy {
            Policy::Today => !k.out,
            Policy::Fixed { fresh, .. } => t - k.heard <= fresh,
            Policy::Rule { .. } => {
                setup.trial.bulk_fresh == 0 || t - k.heard <= setup.trial.bulk_fresh
            }
        };
        let ideal = (!new.is_empty())
            .then(|| {
                w.links
                    .iter()
                    .filter_map(|l| {
                        let sky = l.weather(t);
                        Some(sky.from? - t + l.owd + sky.extra)
                    })
                    .min()
            })
            .flatten();
        for (kind, wire) in new {
            let to = if rule {
                match setup.start {
                    Start::Risk => w.d.first(now, ms(horizon), |_| true),
                    Start::Fresh(limit) => w.best(usize::MAX, |k| t - k.heard <= limit),
                }
            } else {
                w.best(usize::MAX, serves)
            };
            let Some(to) = to else { continue };
            w.packets.push(Packet {
                sent: t,
                kind,
                wire,
                ideal,
                arrives: None,
                acked: false,
                copied: false,
                lost: false,
                links: [to, usize::MAX],
                next: t,
                tries: 0,
                last: t,
            });
            let p = w.packets.len() - 1;
            w.send(t, p, to);
            open.push(p);
            if counted {
                s.other += u64::from(wire);
            }
        }
        // Interactive packets at risk: copy, once.
        open.retain(|&p| {
            let x = &w.packets[p];
            if x.acked || x.tries > setup.trial.more || t - x.sent > GIVE_UP {
                if x.copied && rule {
                    let in_time = x.arrives.is_some_and(|a| a <= x.sent + horizon);
                    w.d.on_copy(x.links[0], x.links[1], in_time);
                }
                return false;
            }
            let (from, age, lost, wire) = (x.on(), t - x.sent, x.lost, x.wire);
            // Since the latest transmission.
            let own = t - x.last;
            let to = match policy {
                Policy::Today => (age == 0 || lost).then(|| w.best(from, serves)).flatten(),
                Policy::Fixed { rt, .. } => {
                    let after = if rt == 0 {
                        0.0
                    } else {
                        w.known[from].srtt + rt as f64
                    };
                    (own as f64 >= after || lost)
                        .then(|| w.best(from, serves))
                        .flatten()
                }
                Policy::Rule { .. } if t < x.next => None,
                Policy::Rule { .. } if age < horizon => {
                    match w.d.copy_to(
                        now,
                        from,
                        ms(own),
                        ms(horizon - age),
                        if setup.trial.flat { 220 } else { wire },
                        lost,
                    ) {
                        Verdict::Copy(to) if setup.trial.target => {
                            w.best(from, |k| t - k.heard <= 2 * report).or(Some(to))
                        }
                        Verdict::Copy(to) => Some(to),
                        Verdict::Wait(d) => {
                            w.packets[p].next = t + (d.as_millis() as u64).max(1);
                            None
                        }
                        Verdict::Never => {
                            w.packets[p].next = t + (horizon - age).div_ceil(8);
                            None
                        }
                    }
                }
                Policy::Rule { .. } => {
                    w.packets[p].next = t + 1 + own / 8;
                    if setup.trial.after {
                        w.best(from, |k| t - k.heard <= 2 * report)
                    } else if lost {
                        (0..n)
                            .filter(|&i| i != from)
                            .min_by_key(|&i| (w.d.wait(i, now, Duration::ZERO), i))
                    } else {
                        w.d.move_to(now, from, ms(own), |_| true)
                    }
                }
            };
            let Some(to) = to else { return true };
            if counted && !lost {
                s.copies += u64::from(wire);
            }
            let x = &mut w.packets[p];
            x.links = [from, to];
            x.copied = true;
            x.tries += 1;
            (x.last, x.next) = (t, t);
            w.send(t, p, to);
            true
        });
        // The download. First what sits on links no longer trusted.
        if rule {
            for (i, x) in waits.iter_mut().enumerate() {
                *x = w.d.wait(i, now, Duration::ZERO).as_secs_f64() * 1000.0;
            }
        }
        for i in 0..n {
            if rule && t % 4 != i as u64 % 4 {
                continue;
            }
            while let Some(&l) = w.known[i].legs.get(w.known[i].moved) {
                let Some(p) = l.packet.filter(|&p| {
                    let x = &w.packets[p];
                    x.kind == Kind::Bulk && !x.acked && !x.copied && !x.lost
                }) else {
                    w.known[i].moved += 1;
                    continue;
                };
                let age = t - l.sent;
                let leave = match policy {
                    Policy::Today => w.known[i].out,
                    Policy::Fixed { bulk, .. } => age as f64 >= w.known[i].srtt + bulk as f64,
                    Policy::Rule { .. } => age > 0,
                };
                if !leave {
                    break;
                }
                let to = if rule && setup.trial.stuck > 0 {
                    (0..n)
                        .filter(|&j| j != i && w.room(j) && serves(&w.known[j]))
                        .map(|j| (waits[j] + w.known[j].queue_ms(), j))
                        .min_by(|a, b| a.0.total_cmp(&b.0))
                        .filter(|&(there, _)| {
                            let risk = w.d.risk(i, now, ms(age), ms(there as u64));
                            u64::from(risk) * 100 >= u64::from(setup.trial.stuck) * u64::from(ONE)
                        })
                        .map(|(_, j)| j)
                } else if rule {
                    w.d.move_to(now, i, ms(age), |j| w.room(j))
                } else {
                    w.best(i, |k| serves(k) && k.in_flight < k.window(&setup))
                        .filter(|&j| serves(&w.known[j]) && w.room(j))
                };
                let Some(to) = to else { break };
                w.known[i].moved += 1;
                w.packets[p].copied = true;
                w.packets[p].links = [i, to];
                w.send(t, p, to);
                if counted {
                    s.moves += u64::from(BULK_WIRE);
                }
            }
        }
        // Then all that fits, where it arrives first.
        let total: f64 = w.known.iter().map(|k| k.rate).sum::<f64>().max(50_000.0);
        loop {
            if !download {
                break;
            }
            while again.front().is_some_and(|&p| w.packets[p].acked) {
                again.pop_front();
            }
            let left = RX_WINDOW.saturating_sub((stream.len() - una) as u64 * u64::from(BULK_WIRE));
            if again.is_empty() && left == 0 {
                break;
            }
            // A packet later than the receiver's window lasts blocks the
            // download: such a link is worth nothing to it.
            let limit = RX_WINDOW as f64 * 1000.0 / total;
            let cost = |i: usize| {
                let k = &w.known[i];
                let wait = if rule { waits[i] } else { k.srtt };
                wait + k.queue_ms()
            };
            let to = (0..n)
                .filter(|&i| w.room(i) && serves(&w.known[i]) && (!rule || cost(i) < limit))
                .min_by(|&a, &b| cost(a).total_cmp(&cost(b)));
            let Some(to) = to else { break };
            let p = match again.pop_front() {
                Some(p) => p,
                None => {
                    w.packets.push(Packet {
                        sent: t,
                        kind: Kind::Bulk,
                        wire: BULK_WIRE,
                        ideal: None,
                        arrives: None,
                        acked: false,
                        copied: false,
                        lost: false,
                        links: [to, usize::MAX],
                        next: t,
                        tries: 0,
                        last: t,
                    });
                    stream.push(w.packets.len() - 1);
                    w.packets.len() - 1
                }
            };
            w.packets[p].links = [to, usize::MAX];
            w.packets[p].copied = false;
            w.send(t, p, to);
        }
    }

    for x in w.packets.iter().filter(|x| x.sent > WARM) {
        // The end of the run is no fault of the last packets.
        if x.kind == Kind::Bulk || x.sent + GIVE_UP > end {
            continue;
        }
        let Some(ideal) = x.ideal else { continue };
        let k = x.kind as usize;
        let delay = x.arrives.map_or(GIVE_UP, |a| a - x.sent).min(GIVE_UP);
        let over = delay.saturating_sub(ideal);
        s.n[k] += 1;
        s.excess[k] += over;
        s.late[k] += u64::from(over > 150);
    }
    let mut upto = 0;
    for &p in &stream {
        upto = upto.max(w.packets[p].arrives.unwrap_or(u64::MAX));
        if upto > WARM && upto <= end {
            s.got += u64::from(BULK_WIRE);
        }
    }
    s.secs = secs - WARM / 1000;
    s
}

/// One run to make: scenario, links, seed.
type Job = (&'static str, usize, u64);

/// Run `jobs` on every core; scores in the order of the jobs.
fn all(setup: Setup, jobs: &[Job], secs: u64) -> Vec<Score> {
    let next = AtomicUsize::new(0);
    let cores = std::thread::available_parallelism().map_or(4, |c| c.get());
    let mut out = vec![Score::default(); jobs.len()];
    let parts: Vec<Vec<(usize, Score)>> = std::thread::scope(|sc| {
        let hs: Vec<_> = (0..cores)
            .map(|_| {
                sc.spawn(|| {
                    let mut mine = Vec::new();
                    loop {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        let Some(&(name, n, seed)) = jobs.get(i) else {
                            break;
                        };
                        mine.push((i, run(setup, name, n, seed, secs)));
                    }
                    mine
                })
            })
            .collect();
        hs.into_iter()
            .map(|h| h.join().expect("a run failed"))
            .collect()
    });
    for (i, s) in parts.into_iter().flatten() {
        out[i] = s;
    }
    out
}

fn jobs(names: &[&'static str], links: &[usize], seeds: std::ops::RangeInclusive<u64>) -> Vec<Job> {
    let mut v = Vec::new();
    for &name in names {
        for &n in links {
            v.extend(seeds.clone().map(|s| (name, n, s)));
        }
    }
    v
}

/// Mean of the costs: every run weighs the same, and the download counts
/// where there is one.
fn mean(scores: &[Score]) -> [f64; 3] {
    let over = |scores: &mut dyn Iterator<Item = &Score>, k: usize| {
        let (sum, n) = scores.fold((0.0, 0), |(a, n), s| (a + s.costs()[k], n + 1));
        sum / f64::from(n.max(1))
    };
    [
        over(&mut scores.iter(), 0),
        over(&mut scores.iter().filter(|s| s.download), 1),
        over(&mut scores.iter(), 2),
    ]
}

const TRAIN: [&str; 7] = [
    "tgv",
    "tunnels",
    "same-operator",
    "car",
    "wifi",
    "lossy",
    "leo",
];
const LINKS: [usize; 3] = [2, 4, 10];

type Tried = Vec<(Setup, [f64; 3])>;

/// Everything the optimiser tried, with its costs on the training runs.
fn tune(rule: bool, trials: usize, jobs: &[Job], secs: u64) -> optimizer::Result<Tried> {
    let study = MultiObjectiveStudy::with_sampler(
        vec![Direction::Minimize; 3],
        MotpeSampler::with_seed(34),
    );
    let report = IntParam::new(5, 200).log_scale().name("report");
    let idle = IntParam::new(20, 2000).log_scale().name("idle");
    let gain = IntParam::new(80, 300).log_scale().name("gain");
    let price = FloatParam::new(1.0, 30_000.0).log_scale().name("price");
    let crowd = FloatParam::new(1.0, 60_000.0).log_scale().name("crowd");
    let horizon = IntParam::new(30, 1000).log_scale().name("horizon");
    let memory = IntParam::new(32, 65_536).log_scale().name("memory");
    let probe = IntParam::new(1, 10).name("probe_level");
    let stuck = IntParam::new(50, 99).name("stuck");
    // Reports missed before a link gets no new interactive packet, quarters.
    let missed = IntParam::new(4, 24).name("missed");
    let more = IntParam::new(0, 2).name("more");
    let rt = IntParam::new(0, 300).name("rt");
    let bulk = IntParam::new(20, 500).log_scale().name("bulk");
    let fresh = IntParam::new(10, 500).log_scale().name("fresh");
    let mut tried = Vec::new();
    study.optimize(trials, |t: &mut optimizer::Trial| {
        let policy = if rule {
            Policy::Rule {
                price: price.suggest(t)? as u32,
                crowd: crowd.suggest(t)? as u32,
                horizon: horizon.suggest(t)? as u64,
                cfg: DecideConfig {
                    memory: memory.suggest(t)? as u32,
                    probe_level: probe.suggest(t)? as u8,
                    prior: 1,
                    pair_prior: 40,
                    initial: Duration::from_millis(32),
                },
            }
        } else {
            Policy::Fixed {
                rt: rt.suggest(t)? as u64,
                bulk: bulk.suggest(t)? as u64,
                fresh: fresh.suggest(t)? as u64,
            }
        };
        let report = report.suggest(t)? as u64;
        let setup = Setup {
            policy,
            report,
            idle: idle.suggest(t)? as u64,
            gain: gain.suggest(t)? as u64,
            whittle: None,
            start: if rule {
                Start::Fresh(report * missed.suggest(t)? as u64 / 4)
            } else {
                Start::Risk
            },
            trial: Trial {
                stuck: if rule { stuck.suggest(t)? as u32 } else { 0 },
                more: more.suggest(t)? as u8,
                ..Trial::default()
            },
        };
        let costs = mean(&all(setup, jobs, secs));
        tried.push((setup, costs));
        // Costs span decades: their logarithms weigh alike.
        Ok::<_, optimizer::Error>(costs.map(f64::ln_1p).to_vec())
    })?;
    Ok(tried)
}

fn dominates(a: &[f64; 3], b: &[f64; 3]) -> bool {
    a != b && a.iter().zip(b).all(|(x, y)| x <= y)
}

/// The trials no other beats on every cost.
fn front(tried: &Tried) -> Tried {
    tried
        .iter()
        .filter(|x| !tried.iter().any(|y| dominates(&y.1, &x.1)))
        .copied()
        .collect()
}

/// The elbow of a front: its point farthest below the plane through the
/// ends, each cost (its logarithm) scaled to 0..1 over the front.
fn elbow(front: &Tried) -> Option<(Setup, [f64; 3])> {
    let mut range = [(f64::MAX, f64::MIN); 3];
    for (_, c) in front {
        for (r, x) in range.iter_mut().zip(c) {
            *r = (r.0.min(x.ln_1p()), r.1.max(x.ln_1p()));
        }
    }
    let height = |c: &[f64; 3]| -> f64 {
        c.iter()
            .zip(range)
            .map(|(x, (low, high))| (x.ln_1p() - low) / (high - low).max(1e-9))
            .sum()
    };
    front
        .iter()
        .min_by(|a, b| height(&a.1).total_cmp(&height(&b.1)))
        .copied()
}

const HEAD: &str = "latency over the best link, ms: audio / video / ssh | later by > 150 ms, per 10 000 | download, % of capacity | Mbit/s | sent on suspicion, kB/s | copies / moves / probes / reports |\n|---|---|---|---|---|---|---|";

fn row(label: &str, scores: &[Score]) {
    let c = mean(scores);
    let runs = scores.len().max(1) as f64;
    let secs = scores.iter().map(|s| s.secs).sum::<u64>().max(1) as f64;
    let per_s = |f: fn(&Score) -> u64| scores.iter().map(f).sum::<u64>() as f64 / secs;
    let lat = |k: usize| scores.iter().map(|s| s.latency(k)).sum::<f64>() / runs;
    let late = |k: usize| {
        let n = scores.iter().map(|s| s.n[k]).sum::<u64>().max(1) as f64;
        scores.iter().map(|s| s.late[k]).sum::<u64>() as f64 * 1e4 / n
    };
    println!(
        "| {label} | {:.1} / {:.1} / {:.1} | {:.0} / {:.0} / {:.0} | {:.1} | {:.2} | {:.1} | {:.1} / {:.1} / {:.1} / {:.1} |",
        lat(0),
        lat(1),
        lat(2),
        late(0),
        late(1),
        late(2),
        100.0 - c[1],
        per_s(|s| s.got) * 8.0 / 1e6 * runs
            / scores.iter().filter(|s| s.download).count().max(1) as f64,
        c[2],
        per_s(|s| s.copies) / 1e3,
        per_s(|s| s.moves) / 1e3,
        per_s(|s| s.probes) / 1e3,
        per_s(|s| s.reports) / 1e3,
    );
}

/// Every parameter of the rule, as (name, values to try).
fn variants(s: Setup) -> Vec<(String, Setup)> {
    let Policy::Rule {
        cfg,
        price,
        crowd,
        horizon,
    } = s.policy
    else {
        return Vec::new();
    };
    let mut v = Vec::new();
    for (label, up, by) in [
        ("÷ 4", false, 4),
        ("÷ 2", false, 2),
        ("× 2", true, 2),
        ("× 4", true, 4),
    ] {
        let f = |x: u64| if up { x * by } else { (x / by).max(1) };
        let rule = |cfg, price, crowd, horizon| Setup {
            policy: Policy::Rule {
                cfg,
                price,
                crowd,
                horizon,
            },
            ..s
        };
        let c = |g: &dyn Fn(&mut DecideConfig)| {
            let mut x = cfg;
            g(&mut x);
            rule(x, price, crowd, horizon)
        };
        let level = match (up, by) {
            (false, 4) => cfg.probe_level.saturating_sub(2),
            (false, _) => cfg.probe_level.saturating_sub(1),
            (true, 2) => cfg.probe_level + 1,
            _ => cfg.probe_level + 2,
        };
        v.extend([
            (
                format!("report {label}"),
                Setup {
                    report: f(s.report),
                    ..s
                },
            ),
            (
                format!("gain {label} (× or ÷ 1.5, 2)"),
                Setup {
                    gain: if up {
                        s.gain * (4 + by) / 4
                    } else {
                        s.gain * 4 / (4 + by)
                    },
                    ..s
                },
            ),
            (
                format!("idle {label}"),
                Setup {
                    idle: f(s.idle),
                    ..s
                },
            ),
            (
                format!("price {label}"),
                rule(cfg, f(price.into()) as u32, crowd, horizon),
            ),
            (
                format!("crowd {label}"),
                rule(cfg, price, f(crowd.into()) as u32, horizon),
            ),
            (
                format!("horizon {label}"),
                rule(cfg, price, crowd, f(horizon)),
            ),
            (
                format!("memory {label}"),
                c(&|x| x.memory = f(x.memory.into()) as u32),
            ),
            (
                format!("probe_level {label} in probability"),
                c(&|x| x.probe_level = level),
            ),
            (
                format!("prior {label}"),
                c(&|x| x.prior = f(x.prior.into()) as u16),
            ),
            (
                format!("pair_prior {label}"),
                c(&|x| x.pair_prior = f(x.pair_prior.into()) as u16),
            ),
            (
                format!("initial {label}"),
                c(&|x| x.initial = Duration::from_millis(f(x.initial.as_millis() as u64))),
            ),
        ]);
    }
    v.push((
        "crowd none".to_string(),
        Setup {
            policy: Policy::Rule {
                cfg,
                price,
                crowd: 0,
                horizon,
            },
            ..s
        },
    ));
    for m in [0.05, 0.1, 0.2, 0.3, 0.5, 0.7, 0.9] {
        v.push((
            format!("whittle probes, price {m}"),
            Setup {
                whittle: Some(m),
                ..s
            },
        ));
    }
    v.sort_by(|a, b| a.0.split(' ').next().cmp(&b.0.split(' ').next()));
    v
}

fn main() -> optimizer::Result<()> {
    if std::env::args().nth(1).as_deref() == Some("try") {
        let base = Setup {
            policy: Policy::Rule {
                cfg: DecideConfig {
                    memory: 8798,
                    probe_level: 1,
                    initial: Duration::from_millis(32),
                    prior: 1,
                    pair_prior: 40,
                },
                price: 1248,
                crowd: 5627,
                horizon: 207,
            },
            report: 22,
            idle: 451,
            gain: 101,
            whittle: None,
            start: Start::Risk,
            trial: Trial {
                stuck: 0,
                bulk_fresh: 0,
                after: false,
                flat: false,
                target: false,
                more: 0,
            },
        };
        let fixed = Setup {
            policy: Policy::Fixed {
                rt: 173,
                bulk: 113,
                fresh: 43,
            },
            report: 31,
            idle: 764,
            gain: 99,
            ..base
        };
        let fix = |rt, bulk, fresh, report, idle, gain| Setup {
            policy: Policy::Fixed { rt, bulk, fresh },
            report,
            idle,
            gain,
            ..fixed
        };
        let rule = Setup {
            policy: Policy::Rule {
                cfg: DecideConfig {
                    memory: 35_427,
                    probe_level: 10,
                    initial: Duration::from_millis(32),
                    prior: 1,
                    pair_prior: 40,
                },
                price: 517,
                crowd: 1,
                horizon: 781,
            },
            report: 14,
            idle: 209,
            gain: 109,
            whittle: None,
            start: Start::Fresh(42),
            trial: Trial {
                stuck: 91,
                ..Trial::default()
            },
        };
        let rows = [
            ("rule, elbow", rule),
            (
                "fixed, new elbow",
                Setup {
                    trial: Trial {
                        more: 2,
                        ..Trial::default()
                    },
                    ..fix(210, 500, 36, 15, 358, 146)
                },
            ),
            ("fixed, old elbow", fix(172, 377, 79, 50, 796, 118)),
            ("fixed, old no dearer", fixed),
            ("fixed, old <= 100", fix(259, 169, 33, 8, 442, 93)),
            (
                "fixed, rule's report, idle, gain, fresh",
                fix(210, 377, 42, 14, 209, 109),
            ),
            ("same, bulk 113", fix(210, 113, 42, 14, 209, 109)),
            ("same, rt 600", fix(600, 377, 42, 14, 209, 109)),
        ];
        for (title, names, seeds) in [
            ("training runs", &TRAIN[..], 1..=4),
            ("seeds 301-320", &TRAIN[..], 301..=320),
            ("mixed", &["mixed"][..], 301..=320),
        ] {
            println!("\n{title}\n\n| policy | {HEAD}");
            let secs = if title == "training runs" { 60 } else { 120 };
            let set = jobs(names, &LINKS, seeds);
            for (label, x) in rows {
                row(label, &all(x, &set, secs));
            }
        }
        return Ok(());
    }
    let trials = std::env::args()
        .nth(1)
        .and_then(|a| a.parse().ok())
        .unwrap_or(300);
    let train = jobs(&TRAIN, &LINKS, 1..=4);
    let seen = jobs(&TRAIN, &LINKS, 301..=320);
    let unseen = jobs(&["mixed"], &LINKS, 301..=320);
    let start = std::time::Instant::now();
    let fixed = tune(false, trials, &train, 60)?;
    eprintln!("fixed thresholds tuned in {:?}", start.elapsed());
    let rule = tune(true, trials, &train, 60)?;
    eprintln!("rule tuned in {:?}", start.elapsed());
    let (fixed, rule) = (front(&fixed), front(&rule));
    let beaten = |a: &Tried, b: &Tried| {
        a.iter()
            .filter(|x| b.iter().any(|y| dominates(&y.1, &x.1)))
            .count()
    };
    println!(
        "{trials} trials each on {} runs of 60 s; tables on 20 other seeds of 120 s.\n\nFronts on the training runs: {} fixed, {} of them beaten by the rule on every cost; {} rule, {} of them beaten by fixed thresholds.",
        train.len(),
        fixed.len(),
        beaten(&fixed, &rule),
        rule.len(),
        beaten(&rule, &fixed),
    );
    let (Some(f), Some(r)) = (elbow(&fixed), elbow(&rule)) else {
        return Ok(());
    };
    // The rule's best real time that costs no more than the elbow of the
    // fixed thresholds, and the other way round.
    let no_dearer = |x: &Tried, than: [f64; 3]| {
        x.iter()
            .filter(|y| y.1[1] <= than[1] && y.1[2] <= than[2])
            .min_by(|a, b| a.1[0].total_cmp(&b.1[0]))
            .map(|y| y.0)
    };
    let mut shown = vec![
        ("today".to_string(), Some(TODAY)),
        ("fixed, elbow".to_string(), Some(f.0)),
        ("rule, elbow".to_string(), Some(r.0)),
        (
            "rule, no dearer than fixed's elbow".to_string(),
            no_dearer(&rule, f.1),
        ),
        (
            "fixed, no dearer than the rule's elbow".to_string(),
            no_dearer(&fixed, r.1),
        ),
    ];
    for kb in [20.0, 50.0, 100.0, 200.0] {
        for (kind, x) in [("fixed", &fixed), ("rule", &rule)] {
            shown.push((
                format!("{kind}, ≤ {kb} kB/s"),
                no_dearer(x, [0.0, f.1[1].max(r.1[1]) * 1.25, kb]),
            ));
        }
    }
    for (title, set) in [
        ("Training scenarios, new seeds", &seen),
        ("`mixed`, never seen", &unseen),
    ] {
        println!("\n## {title}\n\n| policy | {HEAD}");
        for (label, setup) in &shown {
            match setup {
                Some(x) => row(label, &all(*x, set, 120)),
                None => println!("| {label} | none | | | | | |"),
            }
        }
    }
    println!("\n## Setups\n");
    for (label, setup) in &shown {
        println!("- {label}: {setup:?}");
    }
    println!("\n## By scenario and links, at the elbows\n\n| run | {HEAD}");
    for name in TRAIN.iter().chain(&["mixed", "stable"]) {
        for n in [1, 2, 4, 10] {
            let set = jobs(&[name], &[n], 301..=320);
            for (kind, x) in [("today", TODAY), ("fixed", f.0), ("rule", r.0)] {
                row(&format!("{name} {n} {kind}"), &all(x, &set, 120));
            }
        }
    }
    println!("\n## What each constant does, from the rule's elbow\n\n| change | {HEAD}");
    let few = jobs(&TRAIN, &LINKS, 301..=310);
    row("none", &all(r.0, &few, 120));
    for (label, x) in variants(r.0) {
        row(&label, &all(x, &few, 120));
    }
    eprintln!("done in {:?}", start.elapsed());
    Ok(())
}
