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

use std::collections::{HashMap, HashSet, VecDeque};
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tresse_adapt::reorder::{Reorder, ReorderStats, WaitBounds};
use tresse_adapt::udp::{Mode, build_udp, parse_udp};
use tresse_adapt::{Classifier, Policy};
use tresse_io::{Datagram, DriverHandle, PacketDevice};
use tresse_proto::Class;

use crate::policy::{EgressPolicy, ProxyRules};

/// Largest datagram relayed, with room for its IP and UDP headers.
const BUF: usize = 2048;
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
    let r = r.get_or_insert_with(|| Box::new(Reorder::new(bounds)));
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

/// One UDP datagram the device's applications sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Captured {
    pub app: SocketAddr,
    pub remote: SocketAddr,
    pub rt: bool,
    pub payload: Vec<u8>,
}

/// The driver's packet device, with selected UDP taken for the relay.
#[derive(Debug)]
pub struct UdpSplit<T> {
    inner: Arc<T>,
    rules: ProxyRules,
    classifier: Classifier,
    captured: mpsc::Sender<Captured>,
    stats: Arc<UdpStats>,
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
        };
        (split, rx)
    }

    /// `true` if the packet is for the tunnel.
    fn offer(&self, pkt: &[u8]) -> bool {
        let Some(u) = parse_udp(pkt) else {
            return true;
        };
        // Path probes (traceroute) stay in the tunnel: relayed, they would
        // leave the PoP with a fresh TTL and show no hop.
        if u.is_probe() || !self.rules.matches(u.dst.ip(), u.dst.port()) {
            return true;
        }
        let c = Captured {
            app: u.src,
            remote: u.dst,
            rt: self.classifier.classify(pkt).class == Class::Rt,
            payload: u.payload.to_vec(),
        };
        if self.captured.try_send(c).is_err() {
            inc(&self.stats.dropped);
        }
        false
    }
}

impl<T: PacketDevice> PacketDevice for UdpSplit<T> {
    async fn recv(&self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            let n = self.inner.recv(buf).await?;
            if self.offer(buf.get(..n).unwrap_or_default()) {
                return Ok(n);
            }
        }
    }

    async fn send(&self, packet: &[u8]) -> io::Result<usize> {
        self.inner.send(packet).await
    }

    fn try_recv(&self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            let n = self.inner.try_recv(buf)?;
            if self.offer(buf.get(..n).unwrap_or_default()) {
                return Ok(n);
            }
        }
    }
}

/// How often expired flows are looked for.
fn sweep_every(idle: Duration) -> Duration {
    (idle / 4).max(Duration::from_millis(100))
}

/// A flow at the client.
#[derive(Debug)]
struct ClientFlow {
    app: SocketAddr,
    last: Instant,
    /// Next sequence number going up.
    seq: u16,
    restore: Option<Box<Restore>>,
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
    let mut buf = vec![0u8; BUF];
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
                        flows.insert(f, ClientFlow { app: c.app, last: now, seq: 0, restore: None });
                        inc(&stats.flows);
                        f
                    }
                };
                let Some(f) = flows.get_mut(&flow) else { continue };
                f.last = now;
                let seq = f.seq;
                f.seq = f.seq.wrapping_add(1);
                let mode = match (c.rt, cfg.stripe) {
                    (true, _) => Mode::Rt,
                    (false, true) => Mode::Stripe,
                    (false, false) => Mode::Bulk,
                };
                let d = Datagram { flow, remote: c.remote, mode, seq, payload: c.payload };
                if driver.send_datagram(d) {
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
                admit(&mut f.restore, cfg.reorder, us_since(origin), d, &mut ready, &stats);
                let app = f.app;
                if f.restore.as_ref().is_some_and(|r| !r.is_empty()) {
                    holding.insert(flow);
                } else {
                    holding.remove(&flow);
                }
                write_down(&mut ready, app, &*device, &mut buf, &stats).await;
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
                    if f.restore.as_ref().is_none_or(|r| r.is_empty()) {
                        holding.remove(&flow);
                    }
                    let app = f.app;
                    write_down(&mut ready, app, &*device, &mut buf, &stats).await;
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

/// Write the datagrams `ready` for the application at `app` as IP packets.
async fn write_down<T: PacketDevice>(
    ready: &mut Vec<Datagram>,
    app: SocketAddr,
    device: &T,
    buf: &mut [u8],
    stats: &UdpStats,
) {
    for d in ready.drain(..) {
        let dscp = if d.mode == Mode::Rt { 46 } else { 0 };
        let Some(n) = build_udp(d.remote, app, dscp, &d.payload, buf) else {
            inc(&stats.dropped);
            continue;
        };
        match device.send(buf.get(..n).unwrap_or_default()).await {
            Ok(_) => inc(&stats.down),
            Err(e) => {
                tracing::debug!(error = %e, "relayed datagram not written");
                inc(&stats.dropped);
            }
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
}

#[derive(Debug)]
struct PopFlow {
    socket: Arc<UdpSocket>,
    shared: Arc<FlowShared>,
    reader: JoinHandle<()>,
    restore: Option<Box<Restore>>,
}

impl Drop for PopFlow {
    fn drop(&mut self) {
        self.reader.abort();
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
                    if !self.ensure(&d, &mut flows, &driver, ms()).await {
                        continue;
                    }
                    let Some(f) = flows.get_mut(&flow) else { continue };
                    f.shared.last.store(ms(), Ordering::Relaxed);
                    f.shared.mode.store(mode_byte(d.mode), Ordering::Relaxed);
                    admit(&mut f.restore, self.cfg.reorder, us_since(origin), d, &mut ready, &self.stats);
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
    async fn ensure(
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
        match self.open(d.flow, d.remote, driver.clone(), now).await {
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

    /// Send what is ready of a flow to its remotes.
    fn send_up(&self, f: &PopFlow, ready: &mut Vec<Datagram>) {
        for d in ready.drain(..) {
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
            // Never wait: a full socket buffer drops, as UDP does.
            match f.socket.try_send_to(&d.payload, d.remote) {
                Ok(_) => inc(&self.stats.up),
                Err(e) => {
                    tracing::trace!(error = %e, remote = %d.remote, "UDP egress send");
                    inc(&self.stats.dropped);
                }
            }
        }
    }

    async fn open(
        &self,
        flow: u32,
        first: SocketAddr,
        driver: DriverHandle,
        now: u64,
    ) -> io::Result<PopFlow> {
        let any = match first.ip() {
            IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            IpAddr::V6(_) => IpAddr::V6(Ipv6Addr::UNSPECIFIED),
        };
        let socket = Arc::new(UdpSocket::bind(SocketAddr::new(any, 0)).await?);
        // A fresh socket is not known writable until the reactor says so:
        // without this, the flow's first datagram would be dropped.
        socket.writable().await?;
        let shared = Arc::new(FlowShared {
            remotes: Mutex::new(VecDeque::new()),
            last: AtomicU64::new(now),
            mode: AtomicU8::new(0),
        });
        let reader = tokio::spawn(read_flow(
            flow,
            Arc::clone(&socket),
            Arc::clone(&shared),
            driver,
            Arc::clone(&self.stats),
            Instant::now(),
            now,
        ));
        Ok(PopFlow {
            socket,
            shared,
            reader,
            restore: None,
        })
    }
}

/// Relay what a flow's socket receives from the remotes it sent to.
async fn read_flow(
    flow: u32,
    socket: Arc<UdpSocket>,
    shared: Arc<FlowShared>,
    driver: DriverHandle,
    stats: Arc<UdpStats>,
    start: Instant,
    start_ms: u64,
) {
    let mut buf = vec![0u8; BUF];
    let mut seq = 0u16;
    loop {
        let (n, from) = match socket.recv_from(&mut buf).await {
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
        let d = Datagram {
            flow,
            remote: from,
            mode: mode_of(shared.mode.load(Ordering::Relaxed)),
            seq,
            payload: buf.get(..n).unwrap_or_default().to_vec(),
        };
        seq = seq.wrapping_add(1);
        if driver.send_datagram(d) {
            inc(&stats.down);
        } else {
            inc(&stats.dropped);
        }
        if driver.is_closed() {
            return;
        }
    }
}
