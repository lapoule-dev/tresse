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

use std::collections::{HashMap, VecDeque};
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tresse_adapt::udp::{build_udp, parse_udp};
use tresse_adapt::{Classifier, Policy};
use tresse_io::{Datagram, DriverHandle, PacketDevice};
use tresse_proto::Class;

use crate::policy::{EgressPolicy, ProxyRules};

/// Largest datagram relayed, with room for its IP and UDP headers.
const BUF: usize = 2048;
/// Captured datagrams queued for the relay task.
const CAPTURE_QUEUE: usize = 1024;

/// Bounds of a relay.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UdpConfig {
    /// Flows at once; a new one past this is dropped.
    pub max_flows: usize,
    /// A flow with no datagram either way for this long is forgotten.
    pub idle: Duration,
    /// Remotes a flow may hear from (the last ones it sent to).
    pub max_remotes: usize,
}

impl Default for UdpConfig {
    fn default() -> Self {
        Self {
            max_flows: 1024,
            // Above the 30 s keepalive of most NAT-traversing applications.
            idle: Duration::from_secs(120),
            max_remotes: 16,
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
}

fn inc(c: &AtomicU64) {
    c.fetch_add(1, Ordering::Relaxed);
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
        if !self.rules.matches(u.dst.ip(), u.dst.port()) {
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
    let mut by_app: HashMap<SocketAddr, u32> = HashMap::new();
    let mut flows: HashMap<u32, (SocketAddr, Instant)> = HashMap::new();
    let mut next_flow = 1u32;
    let mut buf = vec![0u8; BUF];
    let mut sweep = tokio::time::interval(sweep_every(cfg.idle));
    loop {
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
                        inc(&stats.flows);
                        f
                    }
                };
                flows.insert(flow, (c.app, now));
                let d = Datagram { flow, remote: c.remote, rt: c.rt, payload: c.payload };
                if driver.send_datagram(d) {
                    inc(&stats.up);
                } else {
                    inc(&stats.dropped);
                }
            }
            d = down.recv() => {
                let Some(d) = d else { break };
                let Some((app, last)) = flows.get_mut(&d.flow) else {
                    inc(&stats.dropped);
                    continue;
                };
                *last = Instant::now();
                let dscp = if d.rt { 46 } else { 0 };
                let Some(n) = build_udp(d.remote, *app, dscp, &d.payload, &mut buf) else {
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
            _ = sweep.tick() => {
                let now = Instant::now();
                flows.retain(|_, (_, last)| now.duration_since(*last) < cfg.idle);
                by_app.retain(|_, f| flows.contains_key(f));
            }
        }
    }
}

/// What a PoP flow's reader shares with the relay loop.
#[derive(Debug)]
struct FlowShared {
    remotes: Mutex<VecDeque<SocketAddr>>,
    /// Milliseconds since the relay started, at the last datagram.
    last: AtomicU64,
    rt: AtomicBool,
}

#[derive(Debug)]
struct PopFlow {
    socket: Arc<UdpSocket>,
    shared: Arc<FlowShared>,
    reader: JoinHandle<()>,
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
        let mut sweep = tokio::time::interval(sweep_every(self.cfg.idle));
        loop {
            tokio::select! {
                d = up.recv() => {
                    let Some(d) = d else { break };
                    self.on_up(d, &mut flows, &driver, ms()).await;
                }
                _ = sweep.tick() => {
                    let now = ms();
                    let idle = u64::try_from(self.cfg.idle.as_millis()).unwrap_or(u64::MAX);
                    flows.retain(|_, f| now.saturating_sub(f.shared.last.load(Ordering::Relaxed)) < idle);
                }
            }
        }
    }

    async fn on_up(
        &self,
        d: Datagram,
        flows: &mut HashMap<u32, PopFlow>,
        driver: &DriverHandle,
        now: u64,
    ) {
        if !self.policy.permits(d.remote.ip(), d.remote.port()) {
            tracing::debug!(remote = %d.remote, "UDP egress refused by policy");
            inc(&self.stats.forbidden);
            return;
        }
        if !flows.contains_key(&d.flow) {
            if flows.len() >= self.cfg.max_flows {
                inc(&self.stats.dropped);
                return;
            }
            match self.open(d.flow, d.remote, driver.clone(), now).await {
                Ok(f) => {
                    flows.insert(d.flow, f);
                    inc(&self.stats.flows);
                }
                Err(e) => {
                    tracing::debug!(error = %e, "UDP egress socket");
                    inc(&self.stats.dropped);
                    return;
                }
            }
        }
        let Some(f) = flows.get(&d.flow) else {
            return;
        };
        f.shared.last.store(now, Ordering::Relaxed);
        f.shared.rt.store(d.rt, Ordering::Relaxed);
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
            rt: AtomicBool::new(false),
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
            rt: shared.rt.load(Ordering::Relaxed),
            payload: buf.get(..n).unwrap_or_default().to_vec(),
        };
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
