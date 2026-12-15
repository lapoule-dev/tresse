//! UDP relay (ADR 0014): selected UDP leaves at the PoP as ordinary UDP,
//! carried between client and PoP as unreliable datagrams.
//!
//! - Client: [`UdpSplit`] wraps the packet device the driver reads and
//!   takes the UDP packets the [`ProxyRules`] select; [`run_client`] relays
//!   them and writes the replies back to the device as IP packets.
//! - PoP: [`UdpEgress`] sends each flow's datagrams from its own socket and
//!   relays what comes back.
//!
//! A flow is one application socket (its address on the device), whatever
//! the remotes it talks to: the PoP gives it one socket, so its public
//! address and port stay the same for every remote (endpoint-independent
//! mapping, RFC 4787), which is what peer-to-peer media needs to find a
//! path. Replies are accepted only from remotes the flow has sent to
//! (address- and port-dependent filtering). Tables are bounded and idle
//! flows expire.
//!
//! Unlike TCP, nothing is terminated or retransmitted: a datagram lost
//! between client and PoP is lost, as on any UDP path, and the
//! application's own recovery (QUIC, RTP) handles it end to end.
//!
//! **Striped flows** (ADR 0016): each datagram takes the path where it
//! arrives first, and the receiving end puts them back in order with a
//! [`Reorder`] buffer per flow before handing them on, so the application
//! sees no more reordering than a single path would show.
//!
//! **Interactive flows** (ADR 0018): calls, video, games, whatever their
//! protocol, are protected by forward error correction (in the driver).
//! A flow is interactive when the classifier says so (marking, known
//! ports) or by its behaviour: two-way, with about as many bytes each
//! way. Every flow is protected from its first datagram until its
//! behaviour is known. The PoP protects the replies of a flow the client
//! protects.
//!
//! **An IP hop** (ADR 0017): the relay forwards a datagram one TTL lower,
//! as a router would. A datagram the sender's kernel fragmented to the
//! tunnel's MTU is put back together before it is relayed; one larger
//! than a frame crosses in pieces; on its way down to the device, one
//! larger than the MTU is fragmented again.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tresse_adapt::reorder::{Reorder, ReorderStats, WaitBounds};
use tresse_adapt::udp::{
    DEFAULT_TTL, FragKey, MAX_UDP_PAYLOAD, Mode, Part, build_udp, fragment_ip, join_fragments,
    parse_fragment, parse_udp,
};
use tresse_adapt::{Classifier, Policy};
use tresse_io::{Datagram, DriverHandle, MAX_PIECE, PacketDevice};
use tresse_proto::Class;

use crate::policy::{EgressPolicy, ProxyRules};

/// Largest IP packet: a whole datagram, with its headers.
const BUF: usize = 65_536;
/// Datagrams being put back together from fragments at once.
const DEFRAG_SLOTS: usize = 64;
/// A datagram whose fragments do not all arrive within this is dropped.
const DEFRAG_WAIT: Duration = Duration::from_secs(2);
/// Captured datagrams queued for the relay task.
const CAPTURE_QUEUE: usize = 1024;
/// Datagrams a striped flow's reorder buffer holds: 512 is 60 ms of a
/// flow at 80 Mbit/s.
const WINDOW: usize = 512;

type Restore = Reorder<Datagram, WINDOW>;

/// Bounds of a relay.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UdpConfig {
    /// Flows at once; a new one past this is dropped.
    pub max_flows: usize,
    /// A flow with no datagram either way for this long is forgotten.
    pub idle: Duration,
    /// Remotes a flow may hear from (the last ones it sent to).
    pub max_remotes: usize,
    /// Client: stripe flows that are not real-time over every path. The
    /// PoP answers in the mode each flow arrives in.
    pub stripe: bool,
    /// Wait of the reorder buffers.
    pub reorder: WaitBounds,
    /// Client: MTU of the device; larger datagrams are written to it as
    /// fragments.
    pub mtu: usize,
    /// Client: protect interactive flows with forward error correction
    /// (ADR 0018). The PoP follows each flow.
    pub fec: bool,
}

impl Default for UdpConfig {
    fn default() -> Self {
        Self {
            max_flows: 1024,
            // Above the 30 s keepalive of most NAT-traversing applications.
            idle: Duration::from_secs(120),
            max_remotes: 16,
            stripe: true,
            reorder: WaitBounds::default(),
            mtu: 1380,
            fec: true,
        }
    }
}

/// Counters of one relay end.
#[derive(Debug, Default)]
pub struct UdpStats {
    pub flows: AtomicU64,
    pub up: AtomicU64,
    pub down: AtomicU64,
    /// Full queue, full table, family mismatch, socket refusal.
    pub dropped: AtomicU64,
    /// Refused by the PoP's policy.
    pub forbidden: AtomicU64,
    /// From a remote the flow never sent to.
    pub unsolicited: AtomicU64,
    /// Striped datagrams received: held until the gap before them filled.
    pub reordered: AtomicU64,
    /// Sequence numbers given up for lost after the reorder wait.
    pub skipped: AtomicU64,
    /// Striped datagrams that arrived after their gap was given up.
    pub late: AtomicU64,
    /// Datagrams put back together from IP fragments (client, going up).
    pub reassembled: AtomicU64,
    /// Datagrams relayed in more than one piece.
    pub cut: AtomicU64,
    /// Datagrams written down as IP fragments (client).
    pub fragmented: AtomicU64,
}

impl UdpStats {
    fn note(&self, before: ReorderStats, after: ReorderStats) {
        let add = |c: &AtomicU64, a: u64, b: u64| {
            c.fetch_add(b.saturating_sub(a), Ordering::Relaxed);
        };
        add(&self.reordered, before.reordered, after.reordered);
        add(&self.skipped, before.skipped, after.skipped);
        add(&self.late, before.late, after.late);
    }
}

fn inc(c: &AtomicU64) {
    c.fetch_add(1, Ordering::Relaxed);
}

/// Microseconds since `origin`.
fn us_since(origin: Instant) -> u64 {
    u64::try_from(origin.elapsed().as_micros()).unwrap_or(u64::MAX)
}

/// Hand `d` to a flow's reorder buffer, created on its first striped
/// datagram; what is ready goes to `out`. Datagrams of other modes pass.
fn admit(
    r: &mut Option<Box<Restore>>,
    bounds: WaitBounds,
    now_us: u64,
    d: Datagram,
    out: &mut Vec<Datagram>,
    stats: &UdpStats,
) {
    if d.mode != Mode::Stripe {
        out.push(d);
        return;
    }
    // Each end numbers a flow's frames from 0.
    let r = r.get_or_insert_with(|| Box::new(Reorder::starting_at(bounds, 0)));
    let before = r.stats();
    out.extend(r.push(now_us, d.seq, d));
    while let Some(x) = r.pop(now_us) {
        out.push(x);
    }
    stats.note(before, r.stats());
}

/// What a reorder buffer gives up waiting for at `now_us`.
fn expire(r: &mut Option<Box<Restore>>, now_us: u64, out: &mut Vec<Datagram>, stats: &UdpStats) {
    let Some(r) = r.as_mut() else { return };
    let before = r.stats();
    while let Some(x) = r.pop(now_us) {
        out.push(x);
    }
    stats.note(before, r.stats());
}

fn deadline(r: &Option<Box<Restore>>) -> Option<u64> {
    r.as_ref().and_then(|r| r.deadline_us())
}

/// Sleep until `at_us` (since `origin`), or for ever.
async fn until(origin: Instant, at_us: Option<u64>) {
    match at_us {
        Some(t) => tokio::time::sleep_until(origin + Duration::from_micros(t)).await,
        None => std::future::pending().await,
    }
}

/// Send datagram `d` through `driver` whole, or in pieces of at most
/// [`MAX_PIECE`] bytes; each takes the next number of `seq`. Returns
/// whether every piece was queued.
fn send_cut(driver: &DriverHandle, mut d: Datagram, seq: &mut u16, stats: &UdpStats) -> bool {
    if d.payload.len() <= MAX_PIECE {
        d.seq = *seq;
        d.part = Part::Whole;
        *seq = seq.wrapping_add(1);
        return driver.send_datagram(d);
    }
    inc(&stats.cut);
    let n = d.payload.len().div_ceil(MAX_PIECE);
    let mut all = true;
    for (i, chunk) in d.payload.chunks(MAX_PIECE).enumerate() {
        let d = Datagram {
            seq: *seq,
            part: Part::nth(i, n),
            payload: chunk.to_vec(),
            ..d
        };
        *seq = seq.wrapping_add(1);
        all &= driver.send_datagram(d);
    }
    all
}

/// Puts a flow's datagrams back together from their pieces, which come in
/// order (after the reorder buffer, if any).
#[derive(Debug, Default)]
struct Joiner {
    /// The datagram so far and the sequence number of its next piece.
    open: Option<(Datagram, u16)>,
}

impl Joiner {
    /// Pass `ready` through: whole datagrams go on, pieces are joined; a
    /// datagram with a missing piece is dropped.
    fn join(&mut self, ready: &mut Vec<Datagram>, stats: &UdpStats) {
        if ready.iter().all(|d| d.part == Part::Whole) && self.open.is_none() {
            return;
        }
        let mut out = Vec::with_capacity(ready.len());
        for d in ready.drain(..) {
            if d.part.starts() {
                if self.open.take().is_some() {
                    inc(&stats.dropped);
                }
                if d.part.ends() {
                    out.push(d);
                } else {
                    let next = d.seq.wrapping_add(1);
                    self.open = Some((d, next));
                }
                continue;
            }
            match self.open.take() {
                Some((mut whole, next))
                    if next == d.seq
                        && whole.payload.len() + d.payload.len() <= MAX_UDP_PAYLOAD =>
                {
                    whole.payload.extend_from_slice(&d.payload);
                    if d.part.ends() {
                        whole.part = Part::Whole;
                        out.push(whole);
                    } else {
                        self.open = Some((whole, d.seq.wrapping_add(1)));
                    }
                }
                // A piece missing, or a datagram too large: dropped.
                Some(_) => inc(&stats.dropped),
                // The rest of a datagram whose start was lost.
                None => {}
            }
        }
        *ready = out;
    }
}

/// One UDP datagram the device's applications sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Captured {
    pub app: SocketAddr,
    pub remote: SocketAddr,
    pub rt: bool,
    /// TTL (hop limit) it was sent with.
    pub ttl: u8,
    pub payload: Vec<u8>,
}

/// A datagram being put back together from its fragments.
#[derive(Debug)]
struct Partial {
    since: Instant,
    /// The fragments as they came, for the tunnel if it is not relayed.
    raw: Vec<Vec<u8>>,
    data: Vec<u8>,
    /// Byte ranges received.
    have: Vec<(usize, usize)>,
    header: Option<Vec<u8>>,
    end: Option<usize>,
}

impl Partial {
    fn complete(&self) -> bool {
        let (Some(end), Some(_)) = (self.end, &self.header) else {
            return false;
        };
        let mut ranges = self.have.clone();
        ranges.sort_unstable();
        let mut at = 0;
        for (a, b) in ranges {
            if a > at {
                return false;
            }
            at = at.max(b);
        }
        at >= end
    }
}

/// What to do with a packet read from the device.
enum Offer {
    /// To the tunnel, as it is.
    Tunnel,
    /// Taken: relayed, held, or dropped.
    Taken,
    /// The fragments of a datagram that is not relayed: to the tunnel.
    Release(Vec<Vec<u8>>),
}

/// The driver's packet device, with selected UDP taken for the relay.
#[derive(Debug)]
pub struct UdpSplit<T> {
    inner: Arc<T>,
    rules: ProxyRules,
    classifier: Classifier,
    captured: mpsc::Sender<Captured>,
    stats: Arc<UdpStats>,
    defrag: Mutex<HashMap<FragKey, Partial>>,
    /// Fragments released to the tunnel, handed out before new packets.
    released: Mutex<VecDeque<Vec<u8>>>,
}

impl<T: PacketDevice> UdpSplit<T> {
    /// Returns the device and the queue of what it takes, for
    /// [`run_client`].
    pub fn new(
        inner: Arc<T>,
        rules: ProxyRules,
        stats: Arc<UdpStats>,
    ) -> (Self, mpsc::Receiver<Captured>) {
        let (captured, rx) = mpsc::channel(CAPTURE_QUEUE);
        let split = Self {
            inner,
            rules,
            // Only the class is used: the key of flow labels does not matter.
            classifier: Classifier::new([0; 16], Policy::Rules),
            captured,
            stats,
            defrag: Mutex::new(HashMap::new()),
            released: Mutex::new(VecDeque::new()),
        };
        (split, rx)
    }

    fn offer(&self, pkt: &[u8]) -> Offer {
        if let Some(f) = parse_fragment(pkt) {
            return if f.key.proto == 17 {
                self.fragment(pkt)
            } else {
                Offer::Tunnel
            };
        }
        match self.capture(pkt) {
            true => Offer::Taken,
            false => Offer::Tunnel,
        }
    }

    /// Relay a whole UDP packet if the rules select it; `false` if it is
    /// for the tunnel.
    fn capture(&self, pkt: &[u8]) -> bool {
        let Some(u) = parse_udp(pkt) else {
            return false;
        };
        // Path probes (traceroute) stay in the tunnel: relayed, they would
        // be answered by the remote instead of the hop where they expire.
        if u.is_probe() || !self.rules.matches(u.dst.ip(), u.dst.port()) {
            return false;
        }
        let c = Captured {
            app: u.src,
            remote: u.dst,
            rt: self.classifier.classify(pkt).class == Class::Rt,
            ttl: u.ttl,
            payload: u.payload.to_vec(),
        };
        if self.captured.try_send(c).is_err() {
            inc(&self.stats.dropped);
        }
        true
    }

    /// A fragment of a UDP datagram: held until the datagram is whole, then
    /// relayed, or its fragments released to the tunnel.
    fn fragment(&self, pkt: &[u8]) -> Offer {
        let Some(f) = parse_fragment(pkt) else {
            return Offer::Tunnel;
        };
        let Ok(mut table) = self.defrag.lock() else {
            return Offer::Tunnel;
        };
        let now = Instant::now();
        table.retain(|_, p| now.duration_since(p.since) < DEFRAG_WAIT);
        if !table.contains_key(&f.key) && table.len() >= DEFRAG_SLOTS {
            // Full: this datagram goes as fragments, unrelayed.
            return Offer::Tunnel;
        }
        let p = table.entry(f.key).or_insert_with(|| Partial {
            since: now,
            raw: Vec::new(),
            data: Vec::new(),
            have: Vec::new(),
            header: None,
            end: None,
        });
        let end = f.offset.saturating_add(f.data.len());
        if end > MAX_UDP_PAYLOAD + 8 || p.raw.len() >= 64 {
            table.remove(&f.key);
            inc(&self.stats.dropped);
            return Offer::Taken;
        }
        p.raw.push(pkt.to_vec());
        if p.data.len() < end {
            p.data.resize(end, 0);
        }
        if let Some(dst) = p.data.get_mut(f.offset..end) {
            dst.copy_from_slice(f.data);
        }
        p.have.push((f.offset, end));
        if f.offset == 0 {
            p.header = Some(f.header.to_vec());
        }
        if !f.more {
            p.end = Some(end);
        }
        if !p.complete() {
            return Offer::Taken;
        }
        let Some(p) = table.remove(&f.key) else {
            return Offer::Taken;
        };
        drop(table);
        let (Some(header), Some(end)) = (p.header, p.end) else {
            return Offer::Taken;
        };
        let mut whole = vec![0u8; header.len() + end];
        let joined = join_fragments(
            &header,
            f.key.proto,
            p.data.get(..end).unwrap_or_default(),
            &mut whole,
        )
        .and_then(|n| whole.get(..n));
        match joined {
            Some(w) if self.capture(w) => {
                inc(&self.stats.reassembled);
                Offer::Taken
            }
            _ => Offer::Release(p.raw),
        }
    }

    /// The next packet for the tunnel, from what was read into `buf`.
    fn pass(&self, buf: &mut [u8], n: usize) -> Option<usize> {
        match self.offer(buf.get(..n).unwrap_or_default()) {
            Offer::Tunnel => Some(n),
            Offer::Taken => None,
            Offer::Release(frags) => {
                if let Ok(mut q) = self.released.lock() {
                    q.extend(frags);
                }
                self.next_released(buf)
            }
        }
    }

    fn next_released(&self, buf: &mut [u8]) -> Option<usize> {
        let p = self.released.lock().ok()?.pop_front()?;
        let dst = buf.get_mut(..p.len())?;
        dst.copy_from_slice(&p);
        Some(p.len())
    }
}

impl<T: PacketDevice> PacketDevice for UdpSplit<T> {
    async fn recv(&self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            if let Some(n) = self.next_released(buf) {
                return Ok(n);
            }
            let n = self.inner.recv(buf).await?;
            if let Some(n) = self.pass(buf, n) {
                return Ok(n);
            }
        }
    }

    async fn send(&self, packet: &[u8]) -> io::Result<usize> {
        self.inner.send(packet).await
    }

    async fn send_many(&self, packets: &mut Vec<Vec<u8>>) -> io::Result<usize> {
        self.inner.send_many(packets).await
    }

    fn try_recv(&self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            if let Some(n) = self.next_released(buf) {
                return Ok(n);
            }
            let n = self.inner.try_recv(buf)?;
            if let Some(n) = self.pass(buf, n) {
                return Ok(n);
            }
        }
    }
}

/// How often expired flows are looked for.
fn sweep_every(idle: Duration) -> Duration {
    (idle / 4).max(Duration::from_millis(100))
}

/// What a flow's traffic looks like: to find the interactive flows that
/// no marking or port names (ADR 0018).
#[derive(Debug, Default, Clone, Copy)]
struct Behaviour {
    up: u32,
    up_bytes: u64,
    down: u32,
    down_bytes: u64,
}

impl Behaviour {
    /// Datagrams each way before a flow is judged.
    const SEEN: u32 = 16;
    /// Most bytes one way per byte the other way, for a two-way flow.
    const BALANCE: u64 = 8;

    fn note(&mut self, up: bool, bytes: usize) {
        let bytes = u64::try_from(bytes).unwrap_or(u64::MAX);
        if up {
            self.up += 1;
            self.up_bytes = self.up_bytes.saturating_add(bytes);
        } else {
            self.down += 1;
            self.down_bytes = self.down_bytes.saturating_add(bytes);
        }
        // Halve the past: the judgement follows the flow.
        if self.up.max(self.down) >= 4096 {
            *self = Self {
                up: self.up / 2,
                up_bytes: self.up_bytes / 2,
                down: self.down / 2,
                down_bytes: self.down_bytes / 2,
            };
        }
    }

    /// Two-way with balanced bytes: a call, a video call, a game. A
    /// download or an upload is one-sided (acknowledgements against full
    /// packets) and recovers its own losses. Until enough was seen, a flow
    /// counts as interactive: a call is protected from its first packet.
    fn interactive(&self) -> bool {
        if self.up.saturating_add(self.down) < 2 * Self::SEEN {
            return true;
        }
        let (u, d) = (self.up_bytes.max(1), self.down_bytes.max(1));
        u <= d * Self::BALANCE && d <= u * Self::BALANCE
    }
}

/// A flow at the client.
#[derive(Debug)]
struct ClientFlow {
    app: SocketAddr,
    last: Instant,
    /// Next sequence number going up.
    seq: u16,
    restore: Option<Box<Restore>>,
    joiner: Joiner,
    seen: Behaviour,
}

/// Client end: relay what [`UdpSplit`] takes through `driver`, and write
/// the PoP's datagrams (`down`, from [`tresse_io::Driver::with_datagrams`])
/// to `device` as IP packets. Runs until both queues close.
pub async fn run_client<T: PacketDevice>(
    cfg: UdpConfig,
    mut captured: mpsc::Receiver<Captured>,
    mut down: mpsc::Receiver<Datagram>,
    driver: DriverHandle,
    device: Arc<T>,
    stats: Arc<UdpStats>,
) {
    let origin = Instant::now();
    let mut by_app: HashMap<SocketAddr, u32> = HashMap::new();
    let mut flows: HashMap<u32, ClientFlow> = HashMap::new();
    // Flows with datagrams held for order.
    let mut holding: HashSet<u32> = HashSet::new();
    let mut next_flow = 1u32;
    let mut down_out = DownOut {
        whole: vec![0u8; BUF],
        frag: vec![0u8; BUF],
        mtu: cfg.mtu,
        id: 0,
    };
    let mut ready: Vec<Datagram> = Vec::new();
    let mut sweep = tokio::time::interval(sweep_every(cfg.idle));
    loop {
        let wake = holding
            .iter()
            .filter_map(|f| flows.get(f).and_then(|f| deadline(&f.restore)))
            .min();
        tokio::select! {
            c = captured.recv() => {
                let Some(c) = c else { break };
                let now = Instant::now();
                let flow = match by_app.get(&c.app) {
                    Some(&f) => f,
                    None if flows.len() >= cfg.max_flows => {
                        inc(&stats.dropped);
                        continue;
                    }
                    None => {
                        while flows.contains_key(&next_flow) || next_flow == 0 {
                            next_flow = next_flow.wrapping_add(1);
                        }
                        let f = next_flow;
                        next_flow = next_flow.wrapping_add(1);
                        by_app.insert(c.app, f);
                        flows.insert(f, ClientFlow {
                            app: c.app,
                            last: now,
                            seq: 0,
                            restore: None,
                            joiner: Joiner::default(),
                            seen: Behaviour::default(),
                        });
                        inc(&stats.flows);
                        f
                    }
                };
                let Some(f) = flows.get_mut(&flow) else { continue };
                f.last = now;
                f.seen.note(true, c.payload.len());
                let mode = match (c.rt, cfg.stripe) {
                    (true, _) => Mode::Rt,
                    (false, true) => Mode::Stripe,
                    (false, false) => Mode::Bulk,
                };
                let fec = cfg.fec && (c.rt || f.seen.interactive());
                let d = Datagram { flow, remote: c.remote, mode, seq: 0, ttl: c.ttl, part: Part::Whole, fec, payload: c.payload };
                if send_cut(&driver, d, &mut f.seq, &stats) {
                    inc(&stats.up);
                } else {
                    inc(&stats.dropped);
                }
            }
            d = down.recv() => {
                let Some(d) = d else { break };
                let flow = d.flow;
                let Some(f) = flows.get_mut(&flow) else {
                    inc(&stats.dropped);
                    continue;
                };
                f.last = Instant::now();
                f.seen.note(false, d.payload.len());
                admit(&mut f.restore, cfg.reorder, us_since(origin), d, &mut ready, &stats);
                f.joiner.join(&mut ready, &stats);
                let app = f.app;
                if f.restore.as_ref().is_some_and(|r| !r.is_empty()) {
                    holding.insert(flow);
                } else {
                    holding.remove(&flow);
                }
                write_down(&mut ready, app, &*device, &mut down_out, &stats).await;
            }
            () = until(origin, wake) => {
                let now_us = us_since(origin);
                let ids: Vec<u32> = holding.iter().copied().collect();
                for flow in ids {
                    let Some(f) = flows.get_mut(&flow) else {
                        holding.remove(&flow);
                        continue;
                    };
                    expire(&mut f.restore, now_us, &mut ready, &stats);
                    f.joiner.join(&mut ready, &stats);
                    if f.restore.as_ref().is_none_or(|r| r.is_empty()) {
                        holding.remove(&flow);
                    }
                    let app = f.app;
                    write_down(&mut ready, app, &*device, &mut down_out, &stats).await;
                }
            }
            _ = sweep.tick() => {
                let now = Instant::now();
                flows.retain(|_, f| now.duration_since(f.last) < cfg.idle);
                by_app.retain(|_, f| flows.contains_key(f));
                holding.retain(|f| flows.contains_key(f));
            }
        }
    }
}

/// Buffers of the client's writes to the device.
#[derive(Debug)]
struct DownOut {
    whole: Vec<u8>,
    frag: Vec<u8>,
    mtu: usize,
    /// Identification of the next fragmented datagram.
    id: u32,
}

/// Write the datagrams `ready` for the application at `app` as IP packets,
/// one TTL lower than they reached the PoP (the PoP is a hop), fragmented
/// when larger than the device's MTU.
async fn write_down<T: PacketDevice>(
    ready: &mut Vec<Datagram>,
    app: SocketAddr,
    device: &T,
    out: &mut DownOut,
    stats: &UdpStats,
) {
    for d in ready.drain(..) {
        let dscp = if d.mode == Mode::Rt { 46 } else { 0 };
        let ttl = d.ttl.saturating_sub(1).max(1);
        let Some(n) = build_udp(d.remote, app, dscp, ttl, &d.payload, &mut out.whole) else {
            inc(&stats.dropped);
            continue;
        };
        let whole = out.whole.get(..n).unwrap_or_default();
        if n > out.mtu {
            out.id = out.id.wrapping_add(1);
            inc(&stats.fragmented);
        }
        let mut i = 0;
        let mut ok = true;
        while let Some((len, more)) = fragment_ip(whole, out.mtu, out.id, i, &mut out.frag) {
            if let Err(e) = device.send(out.frag.get(..len).unwrap_or_default()).await {
                tracing::debug!(error = %e, "relayed datagram not written");
                ok = false;
                break;
            }
            i += 1;
            if !more {
                break;
            }
        }
        if ok && i > 0 {
            inc(&stats.down);
        } else {
            inc(&stats.dropped);
        }
    }
}

fn mode_byte(m: Mode) -> u8 {
    match m {
        Mode::Bulk => 0,
        Mode::Stripe => 1,
        Mode::Rt => 2,
    }
}

fn mode_of(b: u8) -> Mode {
    match b {
        1 => Mode::Stripe,
        2 => Mode::Rt,
        _ => Mode::Bulk,
    }
}

/// What a PoP flow's reader shares with the relay loop.
#[derive(Debug)]
struct FlowShared {
    remotes: Mutex<VecDeque<SocketAddr>>,
    /// Milliseconds since the relay started, at the last datagram.
    last: AtomicU64,
    /// Mode of the latest datagram going up: replies go the same way.
    mode: AtomicU8,
    /// Whether the latest datagram going up was protected: replies are.
    fec: AtomicBool,
}

/// A datagram for a flow's socket: remote, TTL, payload.
type Outgoing = (SocketAddr, u8, Vec<u8>);
/// Datagrams queued for one flow's socket.
const FLOW_QUEUE: usize = 1024;

#[derive(Debug)]
struct PopFlow {
    up: mpsc::Sender<Outgoing>,
    shared: Arc<FlowShared>,
    task: JoinHandle<()>,
    restore: Option<Box<Restore>>,
    joiner: Joiner,
}

impl Drop for PopFlow {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// PoP end: each flow of a session sends from its own socket.
#[derive(Debug, Clone)]
pub struct UdpEgress {
    pub policy: Arc<EgressPolicy>,
    pub cfg: UdpConfig,
    pub stats: Arc<UdpStats>,
}

impl UdpEgress {
    pub fn new(policy: Arc<EgressPolicy>) -> Self {
        Self {
            policy,
            cfg: UdpConfig::default(),
            stats: Arc::default(),
        }
    }

    /// Relay a session's datagrams until it ends.
    pub async fn run(self, mut up: mpsc::Receiver<Datagram>, driver: DriverHandle) {
        let origin = Instant::now();
        let ms = move || u64::try_from(origin.elapsed().as_millis()).unwrap_or(u64::MAX);
        let mut flows: HashMap<u32, PopFlow> = HashMap::new();
        let mut holding: HashSet<u32> = HashSet::new();
        let mut ready: Vec<Datagram> = Vec::new();
        let mut sweep = tokio::time::interval(sweep_every(self.cfg.idle));
        loop {
            let wake = holding
                .iter()
                .filter_map(|f| flows.get(f).and_then(|f| deadline(&f.restore)))
                .min();
            tokio::select! {
                d = up.recv() => {
                    let Some(d) = d else { break };
                    let flow = d.flow;
                    if !self.ensure(&d, &mut flows, &driver, ms()) {
                        continue;
                    }
                    let Some(f) = flows.get_mut(&flow) else { continue };
                    f.shared.last.store(ms(), Ordering::Relaxed);
                    f.shared.mode.store(mode_byte(d.mode), Ordering::Relaxed);
                    f.shared.fec.store(d.fec, Ordering::Relaxed);
                    admit(&mut f.restore, self.cfg.reorder, us_since(origin), d, &mut ready, &self.stats);
                    f.joiner.join(&mut ready, &self.stats);
                    if f.restore.as_ref().is_some_and(|r| !r.is_empty()) {
                        holding.insert(flow);
                    } else {
                        holding.remove(&flow);
                    }
                    self.send_up(f, &mut ready);
                }
                () = until(origin, wake) => {
                    let now_us = us_since(origin);
                    let ids: Vec<u32> = holding.iter().copied().collect();
                    for flow in ids {
                        let Some(f) = flows.get_mut(&flow) else {
                            holding.remove(&flow);
                            continue;
                        };
                        expire(&mut f.restore, now_us, &mut ready, &self.stats);
                        f.joiner.join(&mut ready, &self.stats);
                        if f.restore.as_ref().is_none_or(|r| r.is_empty()) {
                            holding.remove(&flow);
                        }
                        self.send_up(f, &mut ready);
                    }
                }
                _ = sweep.tick() => {
                    let now = ms();
                    let idle = u64::try_from(self.cfg.idle.as_millis()).unwrap_or(u64::MAX);
                    flows.retain(|_, f| now.saturating_sub(f.shared.last.load(Ordering::Relaxed)) < idle);
                    holding.retain(|f| flows.contains_key(f));
                }
            }
        }
    }

    /// The flow of `d`, opened if new and the policy permits its remote.
    fn ensure(
        &self,
        d: &Datagram,
        flows: &mut HashMap<u32, PopFlow>,
        driver: &DriverHandle,
        now: u64,
    ) -> bool {
        if flows.contains_key(&d.flow) {
            return true;
        }
        if !self.policy.permits(d.remote.ip(), d.remote.port()) {
            tracing::debug!(remote = %d.remote, "UDP egress refused by policy");
            inc(&self.stats.forbidden);
            return false;
        }
        if flows.len() >= self.cfg.max_flows {
            inc(&self.stats.dropped);
            return false;
        }
        match self.open(d.flow, d.remote, driver.clone(), now) {
            Ok(f) => {
                flows.insert(d.flow, f);
                inc(&self.stats.flows);
                true
            }
            Err(e) => {
                tracing::debug!(error = %e, "UDP egress socket");
                inc(&self.stats.dropped);
                false
            }
        }
    }

    /// Hand what is ready of a flow to its socket's task, one TTL lower
    /// than the application sent it: the PoP is a hop. Never waits.
    fn send_up(&self, f: &mut PopFlow, ready: &mut Vec<Datagram>) {
        for d in ready.drain(..) {
            let ttl = d.ttl.saturating_sub(1);
            if ttl == 0 {
                // Cannot happen with the probe bypass; a router would drop it.
                inc(&self.stats.dropped);
                continue;
            }
            if !self.policy.permits(d.remote.ip(), d.remote.port()) {
                tracing::debug!(remote = %d.remote, "UDP egress refused by policy");
                inc(&self.stats.forbidden);
                continue;
            }
            if let Ok(mut r) = f.shared.remotes.lock() {
                if let Some(i) = r.iter().position(|a| *a == d.remote) {
                    r.remove(i);
                } else if r.len() >= self.cfg.max_remotes {
                    r.pop_front();
                }
                r.push_back(d.remote);
            }
            // A full queue drops, as a full socket buffer would.
            if f.up.try_send((d.remote, ttl, d.payload)).is_err() {
                inc(&self.stats.dropped);
            }
        }
    }

    /// Open a flow: its task opens the socket and does all the waiting, so
    /// the relay loop makes no system call (opening a socket can take
    /// milliseconds, when the kernel grows the process's descriptor table).
    fn open(
        &self,
        flow: u32,
        first: SocketAddr,
        driver: DriverHandle,
        now: u64,
    ) -> io::Result<PopFlow> {
        let (up, queue) = mpsc::channel(FLOW_QUEUE);
        let shared = Arc::new(FlowShared {
            remotes: Mutex::new(VecDeque::new()),
            last: AtomicU64::new(now),
            mode: AtomicU8::new(0),
            fec: AtomicBool::new(false),
        });
        let task = tokio::spawn(run_flow(
            flow,
            first,
            queue,
            Arc::clone(&shared),
            driver,
            Arc::clone(&self.stats),
            Instant::now(),
            now,
        ));
        Ok(PopFlow {
            up,
            shared,
            task,
            restore: None,
            joiner: Joiner::default(),
        })
    }
}

/// Let `socket` send the largest UDP datagram. BSD kernels (macOS, iOS)
/// refuse a datagram larger than the send buffer, 9216 bytes by default;
/// Linux defaults far above it and is left alone.
pub fn room_for_largest(socket: &UdpSocket) {
    let sock = socket2::SockRef::from(socket);
    if sock.send_buffer_size().is_ok_and(|n| n < BUF)
        && let Err(e) = sock.set_send_buffer_size(BUF)
    {
        tracing::debug!(error = %e, "UDP egress send buffer");
    }
}

/// A flow's socket: sends what the relay queues, at the TTL it asks for,
/// and relays what comes back from the remotes the flow sent to.
#[allow(clippy::too_many_arguments)]
async fn run_flow(
    flow: u32,
    first: SocketAddr,
    mut queue: mpsc::Receiver<Outgoing>,
    shared: Arc<FlowShared>,
    driver: DriverHandle,
    stats: Arc<UdpStats>,
    start: Instant,
    start_ms: u64,
) {
    // Room for the largest datagram, never written to before it is read
    // into: a flow costs its pages only once it receives large datagrams.
    let any = match first.ip() {
        IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        IpAddr::V6(_) => IpAddr::V6(Ipv6Addr::UNSPECIFIED),
    };
    let socket = match UdpSocket::bind(SocketAddr::new(any, 0)).await {
        Ok(s) => s,
        Err(e) => {
            tracing::debug!(error = %e, flow, "UDP egress socket");
            inc(&stats.dropped);
            return;
        }
    };
    room_for_largest(&socket);
    let mut buf: Vec<u8> = Vec::with_capacity(BUF);
    let mut seq = 0u16;
    let mut ttl = DEFAULT_TTL;
    loop {
        let got = tokio::select! {
            out = queue.recv() => {
                let Some((remote, want, payload)) = out else { return };
                if want != ttl {
                    let sock = socket2::SockRef::from(&socket);
                    let set = match remote {
                        SocketAddr::V4(_) => sock.set_ttl_v4(u32::from(want)),
                        SocketAddr::V6(_) => sock.set_unicast_hops_v6(u32::from(want)),
                    };
                    match set {
                        Ok(()) => ttl = want,
                        Err(e) => tracing::debug!(error = %e, "UDP egress TTL"),
                    }
                }
                match socket.send_to(&payload, remote).await {
                    Ok(_) => inc(&stats.up),
                    Err(e) => {
                        tracing::trace!(error = %e, %remote, "UDP egress send");
                        inc(&stats.dropped);
                    }
                }
                continue;
            }
            got = { buf.clear(); socket.recv_buf_from(&mut buf) } => got,
        };
        let (n, from) = match got {
            Ok(r) => r,
            // An ICMP error from an earlier send: the socket still works.
            Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => continue,
            Err(e) => {
                tracing::debug!(error = %e, flow, "UDP egress socket failed");
                return;
            }
        };
        let known = shared
            .remotes
            .lock()
            .is_ok_and(|r| r.iter().any(|a| *a == from));
        if !known {
            inc(&stats.unsolicited);
            continue;
        }
        let elapsed = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
        shared
            .last
            .store(start_ms.saturating_add(elapsed), Ordering::Relaxed);
        let mode = mode_of(shared.mode.load(Ordering::Relaxed));
        let payload = buf.get(..n).unwrap_or_default().to_vec();
        buf.clear();
        // The TTL it arrived with is not read: taken as the usual 64.
        let d = Datagram {
            flow,
            remote: from,
            mode,
            seq: 0,
            ttl: DEFAULT_TTL,
            part: Part::Whole,
            fec: shared.fec.load(Ordering::Relaxed),
            payload,
        };
        if send_cut(&driver, d, &mut seq, &stats) {
            inc(&stats.down);
        } else {
            inc(&stats.dropped);
        }
        if driver.is_closed() {
            return;
        }
    }
}
