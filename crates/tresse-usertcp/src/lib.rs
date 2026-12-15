//! User-space TCP termination for the split proxy (ADR 0012).
//!
//! Where the kernel offers no transparent capture (iOS: packets come from
//! `packetFlow`), the device terminates TCP itself: the selected
//! connections are answered by a smoltcp stack, and each one is carried in
//! a tresse stream like a TPROXY connection (ADR 0011).
//!
//! - [`Stack`] holds the smoltcp interface and its sockets. It accepts
//!   packets for any address (`any_ip`): a SYN that the rules select opens
//!   a listening socket for its destination, then the packet is fed in.
//! - [`SplitDevice`] wraps the packet device the driver reads: selected TCP
//!   goes to the stack, everything else to the tunnel as before. A
//!   connection over the cap also stays in the tunnel.
//! - [`Stack::run`] polls the stack and writes its packets back to the
//!   device; [`serve`] opens a stream for each new connection and splices
//!   them ([`tresse_proxy::splice`]).
//!
//! Memory is bounded: at most `max_conns` sockets with `buffer` bytes each
//! way.

use std::collections::{HashMap, VecDeque};
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll};
use std::time::Duration;

use smoltcp::iface::{Config as IfaceConfig, Interface, SocketHandle, SocketSet};
use smoltcp::phy::{Device, DeviceCapabilities, Medium};
use smoltcp::socket::tcp::{self, RecvError, State};
use smoltcp::time::{Duration as SDuration, Instant as SInstant};
use smoltcp::wire::{
    HardwareAddress, IpAddress, IpCidr, IpProtocol, Ipv4Address, Ipv4Packet, Ipv6Address,
    Ipv6Packet, TcpPacket,
};
use tokio::sync::{Notify, mpsc};
use tresse_io::{DriverHandle, PacketDevice};
use tresse_proxy::{Endpoint, ProxyRules, splice, to_addr};

/// Configuration of the stack.
#[derive(Debug, Clone)]
pub struct Config {
    /// Connections at once; more stay in the tunnel.
    pub max_conns: usize,
    /// Bytes buffered per connection, each way.
    pub buffer: usize,
    /// MTU of the packet device.
    pub mtu: usize,
    /// Which connections are taken.
    pub rules: ProxyRules,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            max_conns: 64,
            buffer: 128 * 1024,
            mtu: 1380,
            rules: ProxyRules::default(),
        }
    }
}

/// Packets between the device and smoltcp.
struct Queues {
    rx: VecDeque<Vec<u8>>,
    tx: VecDeque<Vec<u8>>,
    mtu: usize,
}

struct Rx(Vec<u8>);
struct Tx<'a>(&'a mut VecDeque<Vec<u8>>);

impl smoltcp::phy::RxToken for Rx {
    fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
        f(&self.0)
    }
}

impl smoltcp::phy::TxToken for Tx<'_> {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        let mut p = vec![0u8; len];
        let r = f(&mut p);
        self.0.push_back(p);
        r
    }
}

impl Device for Queues {
    type RxToken<'a> = Rx;
    type TxToken<'a> = Tx<'a>;

    fn receive(&mut self, _: SInstant) -> Option<(Rx, Tx<'_>)> {
        let p = self.rx.pop_front()?;
        Some((Rx(p), Tx(&mut self.tx)))
    }

    fn transmit(&mut self, _: SInstant) -> Option<Tx<'_>> {
        Some(Tx(&mut self.tx))
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut c = DeviceCapabilities::default();
        c.medium = Medium::Ip;
        c.max_transmission_unit = self.mtu;
        c
    }
}

/// Source and destination of a connection.
type Key = (SocketAddr, SocketAddr);

struct Inner {
    iface: Interface,
    sockets: SocketSet<'static>,
    dev: Queues,
    conns: HashMap<Key, SocketHandle>,
    /// Released by their [`UserConn`]: removed once closed.
    closing: Vec<(Key, SocketHandle)>,
    start: std::time::Instant,
    cfg: Config,
    stats: StackStats,
}

/// Counters of the stack.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StackStats {
    /// Connections taken.
    pub taken: u64,
    /// Selected connections left in the tunnel: over the cap.
    pub over_cap: u64,
    /// Connections open now.
    pub open: usize,
}

impl Inner {
    fn now(&self) -> SInstant {
        SInstant::from_micros(i64::try_from(self.start.elapsed().as_micros()).unwrap_or(i64::MAX))
    }

    fn poll(&mut self) {
        let now = self.now();
        self.iface.poll(now, &mut self.dev, &mut self.sockets);
        let Self {
            closing,
            sockets,
            conns,
            ..
        } = self;
        closing.retain(|(key, h)| {
            let state = sockets.get::<tcp::Socket>(*h).state();
            let done = matches!(state, State::Closed | State::TimeWait);
            if done {
                sockets.remove(*h);
                conns.remove(key);
            }
            !done
        });
    }
}

/// The user-space TCP stack. Cheap to clone.
#[derive(Clone)]
pub struct Stack {
    inner: Arc<Mutex<Inner>>,
    wake: Arc<Notify>,
}

impl std::fmt::Debug for Stack {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Stack").finish_non_exhaustive()
    }
}

/// What [`Stack::input`] did with a packet.
#[derive(Debug)]
pub enum Input {
    /// Not taken: send it through the tunnel.
    Pass,
    /// Taken by the stack; a new connection if it opened one.
    Taken(Option<NewConn>),
}

/// A connection the stack accepted, to be carried in a stream.
#[derive(Debug)]
pub struct NewConn {
    /// Where the application connects.
    pub dst: SocketAddr,
    pub conn: UserConn,
}

/// The TCP part of an IP packet: (source, destination, SYN without ACK).
/// Source, destination, and whether the packet opens a connection to take.
/// A SYN with a TTL below [`tresse_proxy::PROBE_TTL`] is a path probe
/// (`traceroute -T`): it is left to the tunnel, where routers answer it.
fn parse_tcp(pkt: &[u8]) -> Option<(SocketAddr, SocketAddr, bool)> {
    let (src, dst, ttl, payload) = match pkt.first()? >> 4 {
        4 => {
            let ip = Ipv4Packet::new_checked(pkt).ok()?;
            if ip.next_header() != IpProtocol::Tcp || ip.more_frags() || ip.frag_offset() != 0 {
                return None;
            }
            let (s, d): (Ipv4Address, Ipv4Address) = (ip.src_addr(), ip.dst_addr());
            (IpAddr::V4(s), IpAddr::V4(d), ip.hop_limit(), ip.payload())
        }
        6 => {
            let ip = Ipv6Packet::new_checked(pkt).ok()?;
            if ip.next_header() != IpProtocol::Tcp {
                return None;
            }
            let (s, d): (Ipv6Address, Ipv6Address) = (ip.src_addr(), ip.dst_addr());
            (IpAddr::V6(s), IpAddr::V6(d), ip.hop_limit(), ip.payload())
        }
        _ => return None,
    };
    let tcp = TcpPacket::new_checked(payload).ok()?;
    if !tcp.verify_checksum(&IpAddress::from(src), &IpAddress::from(dst)) {
        return None;
    }
    let opening = tcp.syn() && !tcp.ack() && ttl >= tresse_proxy::PROBE_TTL;
    Some((
        SocketAddr::new(src, tcp.src_port()),
        SocketAddr::new(dst, tcp.dst_port()),
        opening,
    ))
}

impl Stack {
    pub fn new(cfg: Config) -> Self {
        let mut dev = Queues {
            rx: VecDeque::new(),
            tx: VecDeque::new(),
            mtu: cfg.mtu,
        };
        let start = std::time::Instant::now();
        let mut icfg = IfaceConfig::new(HardwareAddress::Ip);
        // Not a security property: initial sequence numbers.
        icfg.random_seed = u64::from(start.elapsed().subsec_nanos()) ^ 0x7e55_e000;
        let mut iface = Interface::new(icfg, &mut dev, SInstant::from_micros(0));
        // An address of our own, and every destination routed through it:
        // with any_ip, the stack answers for any address.
        let v4 = Ipv4Address::new(198, 18, 255, 254);
        let v6 = Ipv6Address::new(0xfd00, 0x7e55, 0, 0, 0, 0, 0, 1);
        iface.update_ip_addrs(|a| {
            let _ = a.push(IpCidr::new(IpAddress::Ipv4(v4), 32));
            let _ = a.push(IpCidr::new(IpAddress::Ipv6(v6), 128));
        });
        let _ = iface.routes_mut().add_default_ipv4_route(v4);
        let _ = iface.routes_mut().add_default_ipv6_route(v6);
        iface.set_any_ip(true);
        Self {
            inner: Arc::new(Mutex::new(Inner {
                iface,
                sockets: SocketSet::new(Vec::new()),
                dev,
                conns: HashMap::new(),
                closing: Vec::new(),
                start,
                cfg,
                stats: StackStats::default(),
            })),
            wake: Arc::new(Notify::new()),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn stats(&self) -> StackStats {
        let g = self.lock();
        StackStats {
            open: g.conns.len(),
            ..g.stats
        }
    }

    /// Offer a packet from the device.
    pub fn input(&self, pkt: &[u8]) -> Input {
        let Some((src, dst, opening)) = parse_tcp(pkt) else {
            return Input::Pass;
        };
        let key = (src, dst);
        let mut g = self.lock();
        let mut new = None;
        if !g.conns.contains_key(&key) {
            if !opening || !g.cfg.rules.matches(dst.ip(), dst.port()) {
                return Input::Pass;
            }
            if g.conns.len() >= g.cfg.max_conns {
                g.stats.over_cap += 1;
                return Input::Pass;
            }
            let buffer = g.cfg.buffer;
            let mut s = tcp::Socket::new(
                tcp::SocketBuffer::new(vec![0u8; buffer]),
                tcp::SocketBuffer::new(vec![0u8; buffer]),
            );
            s.set_nagle_enabled(false);
            // Bounds the life of a connection whose application vanished.
            s.set_timeout(Some(SDuration::from_secs(60)));
            if s.listen((IpAddress::from(dst.ip()), dst.port())).is_err() {
                return Input::Pass;
            }
            let handle = g.sockets.add(s);
            g.conns.insert(key, handle);
            g.stats.taken += 1;
            new = Some(NewConn {
                dst,
                conn: UserConn {
                    stack: self.clone(),
                    key,
                    handle,
                },
            });
        }
        g.dev.rx.push_back(pkt.to_vec());
        g.poll();
        drop(g);
        self.wake.notify_one();
        Input::Taken(new)
    }

    /// Poll the stack and write its packets to `out`, until `out` fails.
    pub async fn run<T: PacketDevice>(self, out: Arc<T>) -> io::Result<()> {
        loop {
            let (packets, delay) = {
                let mut g = self.lock();
                g.poll();
                let packets: Vec<Vec<u8>> = g.dev.tx.drain(..).collect();
                let now = g.now();
                let Inner { iface, sockets, .. } = &mut *g;
                let delay = iface
                    .poll_delay(now, sockets)
                    .map_or(Duration::from_secs(1), |d| {
                        Duration::from_micros(d.total_micros())
                    });
                (packets, delay)
            };
            for p in &packets {
                out.send(p).await?;
            }
            if packets.is_empty() {
                tokio::select! {
                    () = self.wake.notified() => {}
                    () = tokio::time::sleep(delay) => {}
                }
            }
        }
    }
}

/// One connection of the stack: an [`Endpoint`] for the splice.
#[derive(Debug)]
pub struct UserConn {
    stack: Stack,
    key: Key,
    handle: SocketHandle,
}

impl UserConn {
    fn with<R>(&self, f: impl FnOnce(&mut tcp::Socket<'static>) -> R) -> R {
        let r = {
            let mut g = self.stack.lock();
            f(g.sockets.get_mut::<tcp::Socket>(self.handle))
        };
        // The stack must send what changed: data, window, FIN, RST.
        self.stack.wake.notify_one();
        r
    }
}

impl Endpoint for UserConn {
    fn poll_read(&self, cx: &mut Context<'_>, buf: &mut [u8]) -> Poll<io::Result<usize>> {
        self.with(|s| match s.state() {
            State::Listen | State::SynReceived => {
                s.register_recv_waker(cx.waker());
                Poll::Pending
            }
            _ => match s.recv_slice(buf) {
                Ok(0) => {
                    s.register_recv_waker(cx.waker());
                    Poll::Pending
                }
                Ok(n) => Poll::Ready(Ok(n)),
                Err(RecvError::Finished) => Poll::Ready(Ok(0)),
                Err(RecvError::InvalidState) => {
                    Poll::Ready(Err(io::ErrorKind::ConnectionReset.into()))
                }
            },
        })
    }

    fn poll_write(&self, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        self.with(|s| match s.state() {
            State::Listen | State::SynReceived => {
                s.register_send_waker(cx.waker());
                Poll::Pending
            }
            _ if !s.may_send() => Poll::Ready(Err(io::ErrorKind::ConnectionReset.into())),
            _ => match s.send_slice(buf) {
                Ok(0) => {
                    s.register_send_waker(cx.waker());
                    Poll::Pending
                }
                Ok(n) => Poll::Ready(Ok(n)),
                Err(_) => Poll::Ready(Err(io::ErrorKind::ConnectionReset.into())),
            },
        })
    }

    fn shutdown_write(&self) {
        self.with(tcp::Socket::close);
    }

    fn abort(&self) {
        self.with(tcp::Socket::abort);
    }
}

impl Drop for UserConn {
    fn drop(&mut self) {
        let mut g = self.stack.lock();
        let s = g.sockets.get_mut::<tcp::Socket>(self.handle);
        // A clean end is in one of these states; anything else was cut
        // short and ends with an RST.
        if !matches!(
            s.state(),
            State::Closed | State::TimeWait | State::LastAck | State::Closing
        ) {
            s.abort();
        }
        g.closing.push((self.key, self.handle));
        drop(g);
        self.stack.wake.notify_one();
    }
}

/// The driver's packet device, with selected TCP taken by the stack.
#[derive(Debug)]
pub struct SplitDevice<T> {
    inner: Arc<T>,
    stack: Stack,
    accept: mpsc::Sender<NewConn>,
}

impl<T: PacketDevice> SplitDevice<T> {
    /// New connections go to `accept` (see [`serve`]); if it is full they
    /// are reset.
    pub fn new(inner: Arc<T>, stack: Stack, accept: mpsc::Sender<NewConn>) -> Self {
        Self {
            inner,
            stack,
            accept,
        }
    }

    /// `true` if the packet is for the tunnel.
    fn offer(&self, pkt: &[u8]) -> bool {
        match self.stack.input(pkt) {
            Input::Pass => true,
            Input::Taken(Some(c)) => {
                // Full: the connection is dropped, which resets it.
                let _ = self.accept.try_send(c);
                false
            }
            Input::Taken(None) => false,
        }
    }
}

impl<T: PacketDevice> PacketDevice for SplitDevice<T> {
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

/// Carry each new connection in a stream of `driver`.
pub async fn serve(mut accepted: mpsc::Receiver<NewConn>, driver: DriverHandle) {
    while let Some(c) = accepted.recv().await {
        let driver = driver.clone();
        tokio::spawn(async move {
            match driver.open_stream(to_addr(c.dst)).await {
                Ok((tx, rx)) => {
                    splice(c.conn, tx, rx).await;
                }
                Err(e) => tracing::debug!(dst = %c.dst, error = %e, "stream open failed"),
            }
        });
    }
}
