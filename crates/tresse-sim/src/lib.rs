//! A discrete-event simulator for tresse (ADR 0020): a client and a PoP
//! [`Engine`] joined by seeded links, in simulated time.
//!
//! Nothing here reads a clock or spawns a thread. Events (a datagram
//! arriving, an engine's timer, a reorder buffer's deadline) are handled
//! in time order; links draw their losses and jitter from their own seeds.
//! The same scenario with the same seeds gives the same packets, so a test
//! can assert exact thresholds and a failure replays.
//!
//! What the simulator models:
//!
//! - [`LinkSpec`]: one path, each direction with a delay, jitter that keeps
//!   order, an optional rate with a buffer (tail drop), random and burst
//!   losses (Gilbert-Elliott), and cuts at given times.
//! - Each end's receiving side as the UDP proxy runs it: striped flows go
//!   through a reorder buffer (ADR 0016), and sequence numbers are counted
//!   per flow and direction.
//! - Optionally, a server behind the PoP that echoes every datagram.
//!
//! What it does not: the proxy's capture and flow detection (a scenario
//! picks each datagram's mode and protection, as the proxy would), the
//! driver's batching and offloads, the CPU. Those are tested apart.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap};
use std::time::Duration;

use tresse_adapt::Policy;
use tresse_adapt::reorder::{Reorder, ReorderStats, WaitBounds};
use tresse_adapt::udp::Mode;
use tresse_core::trace::Record;
use tresse_core::{Instant, PathConfig, PathMeta, Role, SessionConfig, SessionError, SessionKeys};
use tresse_crypto::{NullModule, StreamCipher, StreamKeys};
use tresse_proto::mac::MacKey;
use tresse_relay::pcap;
use tresse_relay::{Datagram, Engine, EngineConfig};

pub mod scenario;

/// The two ends.
pub const CLIENT: usize = 0;
pub const POP: usize = 1;

/// Datagrams a receiver holds per striped flow, as the proxy does.
const REORDER_WINDOW: usize = 512;

/// A seeded generator (xorshift64*): links and scenarios draw from it.
#[derive(Debug, Clone)]
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        // Spread close seeds apart, and never 0.
        Self(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1)
    }

    pub fn next_u64(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    /// Uniform in `0..n` (0 if `n` is 0).
    pub fn below(&mut self, n: u64) -> u64 {
        if n == 0 { 0 } else { self.next_u64() % n }
    }

    /// True with probability `permille` / 1000.
    pub fn chance(&mut self, permille: u64) -> bool {
        self.below(1000) < permille
    }
}

/// Losses of one direction of a link (Gilbert-Elliott): in the good state,
/// `random` per thousand packets are lost, and a burst starts with
/// probability `burst` per thousand; in a burst every packet is lost, and
/// the burst ends with probability `end` per thousand at each packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Loss {
    pub random: u64,
    pub burst: u64,
    pub end: u64,
}

impl Loss {
    pub const NONE: Loss = Loss {
        random: 0,
        burst: 0,
        end: 1000,
    };

    /// `random` and `burst` per thousand, bursts of 3 packets on average.
    pub const fn mobile(random: u64, burst: u64) -> Loss {
        Loss {
            random,
            burst,
            end: 300,
        }
    }
}

/// One path between the client and the PoP, the same each way.
#[derive(Debug, Clone)]
pub struct LinkSpec {
    pub delay: Duration,
    /// Extra delay, uniform in `0..=jitter`; packets stay in order.
    pub jitter: Duration,
    /// Rate each way, kbit/s; `None` for no limit.
    pub rate_kbps: Option<u64>,
    /// Queue in front of the rate, as the time to drain it: past it, tail
    /// drop.
    pub buffer: Duration,
    pub loss: Loss,
    /// Times, from the start of the scenario, when the link loses
    /// everything: `[from, to)`. The half second before the start, when
    /// paths validate, counts as time 0.
    pub cuts: Vec<(Duration, Duration)>,
    /// Times when the link keeps everything until the end, then sends it
    /// (a handover, a Wi-Fi scan): `[from, to)`, in order.
    pub holds: Vec<(Duration, Duration)>,
    /// Times when the link loses this many packets per thousand, on top of
    /// `loss`.
    pub lossy: Vec<(Duration, Duration, u64)>,
    /// From the given time: (rate kbit/s, one-way delay).
    pub steps: Vec<(Duration, Option<u64>, Duration)>,
    /// Largest datagram the link carries, from the given time: a larger
    /// one is dropped without a word, as behind a router that does not
    /// answer (the datagram is the UDP payload: no IP or UDP header).
    pub mtus: Vec<(Duration, usize)>,
}

impl LinkSpec {
    pub fn step(mut self, at: Duration, rate_kbps: Option<u64>, delay_ms: u64) -> Self {
        self.steps
            .push((at, rate_kbps, Duration::from_millis(delay_ms)));
        self
    }

    /// A link with `delay` one way and nothing else.
    pub fn new(delay_ms: u64) -> Self {
        Self {
            delay: Duration::from_millis(delay_ms),
            jitter: Duration::ZERO,
            rate_kbps: None,
            buffer: Duration::from_millis(60),
            loss: Loss::NONE,
            cuts: Vec::new(),
            holds: Vec::new(),
            lossy: Vec::new(),
            steps: Vec::new(),
            mtus: Vec::new(),
        }
    }

    pub fn rate(mut self, kbps: u64, buffer_ms: u64) -> Self {
        self.rate_kbps = Some(kbps);
        self.buffer = Duration::from_millis(buffer_ms);
        self
    }

    /// The link carries datagrams of at most `bytes` from `at` on.
    pub fn mtu(mut self, at: Duration, bytes: usize) -> Self {
        self.mtus.push((at, bytes));
        self
    }

    pub fn jitter(mut self, ms: u64) -> Self {
        self.jitter = Duration::from_millis(ms);
        self
    }

    pub fn loss(mut self, loss: Loss) -> Self {
        self.loss = loss;
        self
    }

    pub fn cut(mut self, from: Duration, to: Duration) -> Self {
        self.cuts.push((from, to));
        self
    }

    /// How long a packet sent at `t` is held, if it is.
    fn held(&self, t: Duration) -> Duration {
        self.holds
            .iter()
            .filter(|h| t >= h.0 && t < h.1)
            .map(|h| h.1 - t)
            .max()
            .unwrap_or_default()
    }

    /// Losses per thousand added at `t`.
    fn lossy_at(&self, t: Duration) -> u64 {
        let on = self.lossy.iter().filter(|l| t >= l.0 && t < l.1);
        on.map(|l| l.2).max().unwrap_or(0)
    }

    /// Rate and one-way delay at `t`.
    fn rate_delay(&self, t: Duration) -> (Option<u64>, Duration) {
        self.steps
            .iter()
            .rfind(|s| t >= s.0)
            .map_or((self.rate_kbps, self.delay), |s| (s.1, s.2))
    }

    /// One-way delay of a packet sent at `t` if the link were empty;
    /// `None` while it is cut.
    pub fn empty_delay(&self, t: Duration) -> Option<Duration> {
        let cut = self.cuts.iter().any(|c| t >= c.0 && t < c.1);
        (!cut).then(|| self.held(t) + self.rate_delay(t).1)
    }

    /// What the link can deliver at `t`, kbit/s (0 for no limit).
    pub fn capacity_kbps(&self, t: Duration) -> u64 {
        let cut = self.cuts.iter().any(|c| t >= c.0 && t < c.1);
        if cut || self.held(t) > Duration::ZERO {
            return 0;
        }
        let kept = 1000u64.saturating_sub(self.loss.random.max(self.lossy_at(t)));
        self.rate_delay(t).0.unwrap_or(0) * kept / 1000
    }
}

/// What one direction of a link did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LinkStats {
    pub sent: u64,
    /// Bytes of them, UDP payload.
    pub bytes: u64,
    pub lost: u64,
    pub tail_dropped: u64,
    pub cut: u64,
    /// Larger than the link's MTU.
    pub too_big: u64,
    pub delivered: u64,
}

#[derive(Debug)]
struct Direction {
    rng: Rng,
    bad: bool,
    /// When the rate has sent everything queued.
    free_at: Instant,
    /// Latest arrival so far: jitter keeps order.
    last_arrival: Instant,
    stats: LinkStats,
}

#[derive(Debug)]
struct Link {
    spec: LinkSpec,
    dirs: [Direction; 2],
}

impl Link {
    /// When a datagram of `len` bytes sent now from `from` arrives, if it
    /// does.
    fn carry(
        &mut self,
        from: usize,
        now: Instant,
        since_start: Duration,
        len: usize,
    ) -> Option<Instant> {
        let spec = &self.spec;
        let d = self.dirs.get_mut(from)?;
        d.stats.sent += 1;
        d.stats.bytes += len as u64;
        if spec
            .cuts
            .iter()
            .any(|&(a, b)| since_start >= a && since_start < b)
        {
            d.stats.cut += 1;
            return None;
        }
        if spec
            .mtus
            .iter()
            .rfind(|m| since_start >= m.0)
            .is_some_and(|m| len > m.1)
        {
            d.stats.too_big += 1;
            return None;
        }
        let lost = if d.bad {
            d.bad = !d.rng.chance(spec.loss.end);
            true
        } else if d.rng.chance(spec.loss.burst) {
            d.bad = true;
            true
        } else {
            d.rng
                .chance(spec.loss.random.max(spec.lossy_at(since_start)))
        };
        if lost {
            d.stats.lost += 1;
            return None;
        }
        let (rate_now, delay_now) = spec.rate_delay(since_start);
        // Held packets queue, and leave when the hold ends.
        let now = now + spec.held(since_start);
        let depart = match rate_now {
            Some(kbps) => {
                let start = d.free_at.max(now);
                let done = start + Duration::from_micros(len as u64 * 8_000 / kbps.max(1));
                if done.as_micros() - now.as_micros() > spec.buffer.as_micros() as u64 {
                    d.stats.tail_dropped += 1;
                    return None;
                }
                d.free_at = done;
                done
            }
            None => now,
        };
        let jitter = d.rng.below(spec.jitter.as_micros() as u64 + 1);
        let at = (depart + delay_now + Duration::from_micros(jitter)).max(d.last_arrival);
        d.last_arrival = at;
        d.stats.delivered += 1;
        Some(at)
    }
}

/// One end's receiving side, as the UDP proxy runs it.
#[derive(Debug, Default)]
struct Receiver {
    flows: BTreeMap<u32, Box<Reorder<Datagram, REORDER_WINDOW>>>,
    /// Flows whose buffer holds something: only they have a deadline.
    holding: BTreeSet<u32>,
    /// Next sequence number per flow, sending.
    next_seq: BTreeMap<u32, u16>,
    /// Handed to the application, in order of handing.
    got: Vec<(Instant, Datagram)>,
    reorder: ReorderStats,
}

impl Receiver {
    fn admit(&mut self, now: Instant, d: Datagram, bounds: WaitBounds) -> usize {
        let before = self.got.len();
        if d.mode != Mode::Stripe {
            self.got.push((now, d));
            return 1;
        }
        let r = self
            .flows
            .entry(d.flow)
            .or_insert_with(|| Box::new(Reorder::starting_at(bounds, 0)));
        let now_us = now.as_micros();
        let flow = d.flow;
        if let Some(x) = r.push(now_us, d.seq, d) {
            self.got.push((now, x));
        }
        while let Some(x) = r.pop(now_us) {
            self.got.push((now, x));
        }
        if r.is_empty() {
            self.holding.remove(&flow);
        } else {
            self.holding.insert(flow);
        }
        self.got.len() - before
    }

    fn expire(&mut self, now: Instant) -> usize {
        let before = self.got.len();
        let now_us = now.as_micros();
        let holding: Vec<u32> = self.holding.iter().copied().collect();
        for flow in holding {
            let Some(r) = self.flows.get_mut(&flow) else {
                continue;
            };
            while let Some(x) = r.pop(now_us) {
                self.got.push((now, x));
            }
            if r.is_empty() {
                self.holding.remove(&flow);
            }
        }
        self.got.len() - before
    }

    fn deadline(&self) -> Option<Instant> {
        self.holding
            .iter()
            .filter_map(|f| self.flows.get(f)?.deadline_us())
            .min()
            .map(Instant::from_micros)
    }

    fn stats(&self) -> ReorderStats {
        let mut s = self.reorder;
        for r in self.flows.values() {
            let x = r.stats();
            s.in_order += x.in_order;
            s.reordered += x.reordered;
            s.skipped += x.skipped;
            s.late += x.late;
            s.forced += x.forced;
        }
        s
    }
}

/// A datagram on a link: arrival, order of sending, destination, bytes.
type Arrival = Reverse<(Instant, u64, usize, Vec<u8>)>;

/// How the world starts.
#[derive(Debug, Clone)]
pub struct WorldConfig {
    pub links: Vec<LinkSpec>,
    /// Seeds every link (and nothing else: the engines are seeded alike in
    /// every run).
    pub seed: u64,
    /// The server behind the PoP echoes each datagram it gets, at once.
    pub echo: bool,
    pub reorder: WaitBounds,
    pub session: SessionConfig,
    pub path: PathConfig,
    /// The PoP's clock runs this many ppm faster than the client's.
    pub skew_ppm: i64,
}

impl WorldConfig {
    pub fn new(links: Vec<LinkSpec>, seed: u64) -> Self {
        Self {
            links,
            seed,
            echo: true,
            reorder: WaitBounds::default(),
            session: SessionConfig::default(),
            path: PathConfig::default(),
            skew_ppm: 0,
        }
    }
}

/// A client and a PoP on their links.
#[derive(Debug)]
pub struct World {
    now: Instant,
    /// When the scenario started: link cuts count from here.
    start: Instant,
    hosts: [Engine<NullModule>; 2],
    links: Vec<Link>,
    queue: BinaryHeap<Arrival>,
    order: u64,
    receivers: [Receiver; 2],
    /// What each host's session recorded (see [`World::trace`]).
    traces: [Vec<Record>; 2],
    /// Where every datagram and trace record goes, if asked (see
    /// [`World::capture`]).
    capture: Option<pcap::Writer<Vec<u8>>>,
    echo: bool,
    bounds: WaitBounds,
    skew_ppm: i64,
}

fn engine(role: Role, cfg: &WorldConfig) -> Engine<NullModule> {
    let (a, b) = (MacKey([1; 16]), MacKey([2; 16]));
    let keys = if role == Role::Initiator {
        SessionKeys { tx: a, rx: b }
    } else {
        SessionKeys { tx: b, rx: a }
    };
    let mut e = Engine::new(
        EngineConfig {
            role,
            session_id: 12,
            keys,
            seed: [role as u8 + 5; 16],
            label_key: [5; 16],
            policy: Policy::Rules,
            path: cfg.path.clone(),
            session: cfg.session.clone(),
        },
        NullModule,
    );
    let (x, y) = ([7u8; 32], [8u8; 32]);
    let sk = if role == Role::Initiator {
        StreamKeys { seal: x, open: y }
    } else {
        StreamKeys { seal: y, open: x }
    };
    e.set_stream_cipher(StreamCipher::new(&sk));
    e.enable_datagrams();
    e
}

impl World {
    /// Build the world, open every link as a path and let them validate:
    /// the scenario starts half a second in, with every path active.
    pub fn new(cfg: WorldConfig) -> Result<Self, SessionError> {
        let zero = Instant::from_micros(0);
        let links = cfg
            .links
            .iter()
            .enumerate()
            .map(|(i, spec)| {
                let dir = |k: u64| Direction {
                    rng: Rng::new(cfg.seed ^ ((i as u64 * 2 + k + 1) << 32)),
                    bad: false,
                    free_at: zero,
                    last_arrival: zero,
                    stats: LinkStats::default(),
                };
                Link {
                    spec: spec.clone(),
                    dirs: [dir(0), dir(1)],
                }
            })
            .collect();
        let mut w = Self {
            now: zero,
            start: Instant::from_micros(500_000),
            hosts: [engine(Role::Initiator, &cfg), engine(Role::Responder, &cfg)],
            links,
            queue: BinaryHeap::new(),
            order: 0,
            receivers: [Receiver::default(), Receiver::default()],
            traces: [Vec::new(), Vec::new()],
            capture: None,
            echo: cfg.echo,
            bounds: cfg.reorder,
            skew_ppm: cfg.skew_ppm,
        };
        for id in 0..cfg.links.len() {
            let id = u8::try_from(id).map_err(|_| SessionError::Full)?;
            let meta = PathMeta {
                carrier: 208_001 + u32::from(id),
                backup: false,
            };
            w.hosts[CLIENT].add_path(zero, id, meta)?;
            w.carry(CLIENT);
        }
        let start = w.start;
        w.run_until(start);
        Ok(w)
    }

    pub fn now(&self) -> Instant {
        self.now
    }

    /// World time as host `h`'s clock shows it.
    pub fn hnow(&self, h: usize) -> Instant {
        self.to_host(h, self.now)
    }

    fn to_host(&self, h: usize, t: Instant) -> Instant {
        if h != POP || self.skew_ppm == 0 {
            return t;
        }
        let us = t.as_micros() as i128;
        Instant::from_micros((us + us * self.skew_ppm as i128 / 1_000_000) as u64)
    }

    fn to_world(&self, h: usize, t: Instant) -> Instant {
        if h != POP || self.skew_ppm == 0 {
            return t;
        }
        let us = t.as_micros() as i128;
        let w = us * 1_000_000 / (1_000_000 + self.skew_ppm as i128) + 2;
        Instant::from_micros(w as u64)
    }

    /// Time since the scenario started.
    pub fn elapsed(&self) -> Duration {
        Duration::from_micros(self.now.as_micros().saturating_sub(self.start.as_micros()))
    }

    /// The instant `t` after the scenario started.
    pub fn at(&self, t: Duration) -> Instant {
        self.start + t
    }

    pub fn engine(&self, host: usize) -> &Engine<NullModule> {
        &self.hosts[host]
    }

    /// Let `f` use `host`'s engine at the present instant (a stream layer
    /// above it, say), then put what it sent on the links.
    pub fn with_engine<T>(
        &mut self,
        host: usize,
        f: impl FnOnce(&mut Engine<NullModule>, Instant) -> T,
    ) -> T {
        let now = self.hnow(host);
        let r = f(&mut self.hosts[host], now);
        self.carry(host);
        r
    }

    /// Have `host`'s session record the trace kinds of `mask`
    /// (`tresse_core::trace::kind`).
    pub fn trace(&mut self, host: usize, mask: u32) {
        self.hosts[host].set_trace_mask(mask);
    }

    /// Write every datagram the hosts send from now on, and every trace
    /// record they make, to a pcapng capture (`tresse_relay::pcap`): what
    /// a capture on the client's and the PoP's interfaces would hold,
    /// before the links drop or delay anything.
    pub fn capture(&mut self) {
        self.capture = pcap::Writer::new(Vec::new()).ok();
    }

    /// The capture so far, as the bytes of a pcapng file.
    pub fn captured(&mut self) -> Vec<u8> {
        let done = self.capture.take().and_then(|c| c.finish().ok());
        let bytes = done.clone().unwrap_or_default();
        // Keep capturing into the same file.
        self.capture = done.map(pcap::Writer::resume);
        bytes
    }

    /// What `host`'s session recorded so far, oldest first, and how many
    /// records were lost for not being taken in time.
    pub fn traced(&self, host: usize) -> (&[Record], u64) {
        (&self.traces[host], self.hosts[host].trace_overwritten())
    }

    pub fn link_stats(&self, path: usize, from: usize) -> LinkStats {
        self.links
            .get(path)
            .and_then(|l| l.dirs.get(from))
            .map(|d| d.stats)
            .unwrap_or_default()
    }

    /// What the application at `host` was handed, in order of handing.
    pub fn received(&self, host: usize) -> &[(Instant, Datagram)] {
        &self.receivers[host].got
    }

    /// The reorder buffers' work at `host`.
    pub fn reorder_stats(&self, host: usize) -> ReorderStats {
        self.receivers[host].stats()
    }

    /// Relay `d` from `host` now; its sequence number is the flow's next,
    /// as the proxy numbers them.
    pub fn send(&mut self, host: usize, mut d: Datagram) {
        let seq = self.receivers[host].next_seq.entry(d.flow).or_insert(0);
        d.seq = *seq;
        *seq = seq.wrapping_add(1);
        let now = self.hnow(host);
        self.hosts[host].send_datagram(now, &d);
        self.carry(host);
    }

    /// Put what `host` produced on its links, and hand on what it
    /// delivered.
    fn carry(&mut self, host: usize) {
        let end = if host == CLIENT {
            pcap::End::Client
        } else {
            pcap::End::Pop
        };
        let t_us = self.now.as_micros();
        while let Some(r) = self.hosts[host].poll_trace() {
            if let Some(c) = self.capture.as_mut() {
                // Writing to memory does not fail.
                let _ = c.record(t_us, end, &r);
            }
            self.traces[host].push(r);
        }
        let since = self.elapsed();
        let mut out = Vec::new();
        for (path, bytes) in self.hosts[host].transmits().iter() {
            if let Some(c) = self.capture.as_mut() {
                let _ = c.datagram(t_us, path, end, bytes);
            }
            out.push((path, bytes.to_vec()));
        }
        self.hosts[host].clear_transmits();
        for (path, bytes) in out {
            let now = self.now;
            let Some(link) = self.links.get_mut(usize::from(path)) else {
                continue;
            };
            if let Some(at) = link.carry(host, now, since, bytes.len()) {
                self.order += 1;
                self.queue.push(Reverse((at, self.order, 1 - host, bytes)));
            }
        }
        let delivered: Vec<Datagram> = self.hosts[host].take_datagrams().collect();
        let _ = self.hosts[host].take_frames().count();
        for d in delivered {
            let now = self.now;
            let bounds = self.bounds;
            let n = self.receivers[host].admit(now, d, bounds);
            self.handed(host, n);
        }
    }

    /// The application at `host` was handed its last `n` datagrams.
    fn handed(&mut self, host: usize, n: usize) {
        if host != POP || !self.echo || n == 0 {
            return;
        }
        let got = &self.receivers[POP].got;
        let echoes: Vec<Datagram> = got
            .get(got.len() - n..)
            .unwrap_or_default()
            .iter()
            .map(|(_, d)| d.clone())
            .collect();
        for d in echoes {
            self.send(POP, d);
        }
    }

    /// Run every event up to `until`, in time order.
    pub fn run_until(&mut self, until: Instant) {
        // A host whose deadline stays in the past would have this loop
        // turn forever at one instant: fail instead, and say which.
        let (mut turns, mut at) = (0u32, self.now);
        loop {
            if self.now == at {
                turns += 1;
            } else {
                (turns, at) = (0, self.now);
            }
            if turns >= 1_000_000 {
                let timers = [CLIENT, POP].map(|h| {
                    let hn = self.hnow(h);
                    (hn, self.hosts[h].poll_timeout(hn))
                });
                // A test harness: failing loudly is the point.
                #[allow(clippy::panic)]
                {
                    panic!("time stopped at {:?}: timers {timers:?}", self.now);
                }
            }
            let arrival = self.queue.peek().map(|Reverse((t, ..))| *t);
            let timer = [CLIENT, POP]
                .into_iter()
                .filter_map(|h| {
                    let hn = self.hnow(h);
                    self.hosts[h]
                        .poll_timeout(hn)
                        .map(|t| (self.to_world(h, t).max(self.now), h))
                })
                .min();
            let expiry = [CLIENT, POP]
                .into_iter()
                .filter_map(|h| self.receivers[h].deadline().map(|t| (t, h)))
                .min();
            let next = [arrival, timer.map(|t| t.0), expiry.map(|t| t.0)]
                .into_iter()
                .flatten()
                .min();
            let Some(t) = next.filter(|&t| t <= until) else {
                self.now = self.now.max(until);
                return;
            };
            self.now = self.now.max(t);
            if arrival == Some(t) {
                if let Some(Reverse((_, _, host, bytes))) = self.queue.pop() {
                    let now = self.hnow(host);
                    let _ = self.hosts[host].on_datagram(now, &bytes);
                    self.carry(host);
                }
            } else if let Some((_, h)) = timer.filter(|x| x.0 == t) {
                let now = self.hnow(h);
                self.hosts[h].on_timer(now);
                self.carry(h);
            } else if let Some((_, h)) = expiry {
                let now = self.now;
                let n = self.receivers[h].expire(now);
                self.handed(h, n);
            }
        }
    }
}

/// Applications that drive a [`World`].
pub mod app {
    use std::collections::BTreeSet;
    use std::net::SocketAddr;
    use std::time::Duration;

    use tresse_adapt::udp::{Mode, Part};
    use tresse_relay::Datagram;

    use super::{CLIENT, POP, World};

    /// What a constant-rate flow got through: datagrams sent, reaching the
    /// server (up) and back at the client (round trip, with the echo).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct Run {
        pub sent: u32,
        pub up: usize,
        pub down: usize,
    }

    impl Run {
        /// Percentages up and round trip, in tenths of a percent.
        pub fn permille(&self) -> (u64, u64) {
            let p = |n: usize| n as u64 * 1000 / u64::from(self.sent.max(1));
            (p(self.up), p(self.down))
        }
    }

    /// One flow of the client: `len`-byte datagrams, `pps` a second for
    /// `secs`, each numbered in its first 4 bytes.
    #[derive(Debug, Clone, Copy)]
    pub struct Cbr {
        pub flow: u32,
        pub len: usize,
        pub pps: u64,
        pub secs: u64,
        pub mode: Mode,
        pub fec: bool,
    }

    /// The datagram numbers of `flow` handed to the application at `host`.
    pub fn numbers(w: &World, host: usize, flow: u32) -> Vec<u32> {
        w.received(host)
            .iter()
            .filter(|(_, d)| d.flow == flow)
            .filter_map(|(_, d)| Some(u32::from_be_bytes(d.payload.get(..4)?.try_into().ok()?)))
            .collect()
    }

    /// Datagrams handed over after a higher number of their flow.
    pub fn inversions(numbers: &[u32]) -> usize {
        let mut max = None;
        let mut n = 0;
        for &x in numbers {
            if max.is_some_and(|m| x < m) {
                n += 1;
            }
            max = max.max(Some(x));
        }
        n
    }

    /// Run flows `flows` at once from the start of the scenario, then let
    /// the last datagrams arrive. Returns one [`Run`] per flow.
    pub fn run(w: &mut World, flows: &[Cbr]) -> Vec<Run> {
        run_sampled(w, flows, Duration::MAX, |_, _| {})
    }

    /// As [`run`], calling `sample` with the world and the scenario time
    /// every `every` while the flows send.
    pub fn run_sampled(
        w: &mut World,
        flows: &[Cbr],
        every: Duration,
        mut sample: impl FnMut(&World, Duration),
    ) -> Vec<Run> {
        let mut next_sample = every;
        let remote: SocketAddr = SocketAddr::from(([192, 0, 2, 1], 3478));
        // Every sending instant of every flow, in time order.
        let mut sends: Vec<(Duration, usize, u32)> = Vec::new();
        for (i, f) in flows.iter().enumerate() {
            let every = 1_000_000 / f.pps.max(1);
            let count = f.pps * f.secs;
            for n in 0..count {
                sends.push((Duration::from_micros(n * every), i, n as u32));
            }
        }
        sends.sort();
        let mut sent = vec![0u32; flows.len()];
        for (t, i, n) in sends {
            let Some(f) = flows.get(i) else { continue };
            while next_sample <= t {
                let at = w.at(next_sample);
                w.run_until(at);
                sample(w, next_sample);
                next_sample = next_sample.saturating_add(every);
            }
            let at = w.at(t);
            w.run_until(at);
            let mut payload = vec![0u8; f.len.max(4)];
            if let Some(p) = payload.get_mut(..4) {
                p.copy_from_slice(&n.to_be_bytes());
            }
            w.send(
                CLIENT,
                Datagram {
                    flow: f.flow,
                    remote,
                    mode: f.mode,
                    seq: 0,
                    ttl: 64,
                    part: Part::Whole,
                    fec: f.fec,
                    payload,
                },
            );
            if let Some(s) = sent.get_mut(i) {
                *s += 1;
            }
        }
        let end = flows.iter().map(|f| f.secs).max().unwrap_or(0);
        let until = w.at(Duration::from_millis(end * 1000 + 500));
        w.run_until(until);
        flows
            .iter()
            .zip(sent)
            .map(|(f, sent)| {
                let count = |host| {
                    numbers(w, host, f.flow)
                        .into_iter()
                        .collect::<BTreeSet<_>>()
                        .len()
                };
                Run {
                    sent,
                    up: count(POP),
                    down: count(CLIENT),
                }
            })
            .collect()
    }
}
