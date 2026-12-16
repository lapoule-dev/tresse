//! The event loop: drives one I/O-free [`Engine`] (ADR 0020) with real
//! sockets, a packet device and the clock.
//!
//! ```text
//!  device ─recv─▶ engine.on_device_packet ─▶ transmits ─▶ sockets
//!  sockets ─recv─▶ engine.on_datagram ─▶ frames ─▶ device.send
//!  clock ───────▶ engine.on_timer, engine.crypto_tick
//! ```
//!
//! With [`Driver::with_datagrams`], the driver also relays UDP datagrams
//! (ADR 0014): [`DriverHandle::send_datagram`] seals one under the stream
//! AEAD and sends it once, unreliably; the peer's arrive on the returned
//! queue.
//!
//! The engine is synchronous; what a call produces waits in its bounded
//! queues until the driver carries it out. A full socket buffer drops the datagram (UDP semantics);
//! every drop is counted.
//!
//! Remote addresses: a path either has a fixed remote (client: the PoP) or
//! learns it from the last authenticated datagram that the session accepted
//! on it (PoP: the device behind NAT). A replayed or forged datagram is
//! rejected by the session before any address changes.

use std::collections::VecDeque;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::net::UdpSocket;
use tokio::sync::{Notify, mpsc, oneshot};
use tokio::time::Instant as TokioInstant;
use tresse_adapt::Policy;
use tresse_core::trace::Record;
use tresse_core::{
    Instant, PathConfig, PathMeta, PathState, Role, SessionConfig, SessionError, SessionKeys,
};
use tresse_crypto::CryptoModule;
use tresse_proto::Class;

use crate::limit::SendLimit;
use tresse_relay::engine::TRANSMIT_ITEMS;
use tresse_relay::{Datagram, Engine, EngineConfig, FecStats};

use crate::device::PacketDevice;
use crate::socket::RecvBatch;
use crate::streams::{
    Accepted, AppMsg, MAX_FRAMES, StreamHost, StreamRx, StreamSetup, StreamStats, StreamTx,
};

/// `errno` of a datagram larger than the interface's MTU (`EMSGSIZE`).
#[cfg(any(target_os = "linux", target_os = "android"))]
const EMSGSIZE: i32 = 90;
#[cfg(not(any(target_os = "linux", target_os = "android")))]
const EMSGSIZE: i32 = 40;

/// Largest inner packet or datagram handled.
const BUF: usize = 2048;
/// Datagrams injected for shared sockets, queued for the loop.
const INBOUND_QUEUE: usize = 1024;
/// Room kept in the engine's transmit queue for one more call: past this,
/// the driver sends before calling it again.
const TRANSMIT_HEADROOM: usize = 300;
/// Most datagrams in one offloaded send (the kernel takes up to 64).
const GSO_SEGMENTS: usize = 32;
/// Socket reads handled per wake-up, each of up to [`crate::RECV_BATCH`]
/// datagrams.
const RECV_ROUNDS: usize = 1;
/// Relayed datagrams queued each way: past this they are dropped, as a
/// full socket buffer would.
const DATAGRAM_QUEUE: usize = 1024;
/// Most packets handled per wake-up from one source before the loop polls
/// the others again: amortises the wake-up and timer work without letting
/// one direction starve the other.
const BATCH: usize = 32;

/// Static configuration of one driver (one session).
#[derive(Debug, Clone)]
pub struct DriverConfig {
    pub role: Role,
    pub session_id: u32,
    pub keys: SessionKeys,
    /// Secret randomness for path challenges.
    pub seed: [u8; 16],
    /// Key of flow labels, secret per session.
    pub label_key: [u8; 16],
    pub policy: Policy,
    pub path: PathConfig,
    pub session: SessionConfig,
    /// Period of the crypto module's timers.
    pub crypto_tick: Duration,
}

/// Where the datagrams of one path go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PathBinding {
    /// Index of the socket in the driver's socket list.
    pub socket: usize,
    /// Remote address; `None` until learnt.
    pub remote: Option<SocketAddr>,
    /// Follow the source address of accepted datagrams (PoP side).
    pub learn: bool,
}

/// Snapshot of one path, for `tresse-ctl` and tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PathInfo {
    pub path_id: u8,
    pub state: PathState,
    pub srtt: Duration,
    pub loss_q16: u32,
    /// Packets acknowledged and declared lost since the path opened.
    pub acked: u64,
    pub lost: u64,
    /// One-way delay above the path's minimum, µs, and bytes in flight:
    /// what keeps a path suspect or full.
    pub relative_delay_us: i64,
    pub in_flight: u64,
    /// Estimated bandwidth, kbit/s, and the window striped traffic may
    /// fill (ADR 0021), bytes.
    pub bandwidth_kbps: u32,
    pub stripe_window: u64,
    /// RTT variance; the standing queue towards the peer, µs; the pace.
    pub rttvar: Duration,
    pub queue_delay_us: i64,
    pub pacing_kbps: u32,
    /// Largest datagram the path is given, and times it was sent back to
    /// the base size because large ones stopped passing (ADR 0032).
    pub mtu: u16,
    pub mtu_black_holes: u32,
    pub remote: Option<SocketAddr>,
}

/// Counters of one driver.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Stats {
    /// The peer's clock minus ours, µs modulo 2^32, and how much faster
    /// it runs, parts per billion (ADR 0029). None until measured.
    pub clock_offset_us: Option<u32>,
    pub clock_skew_ppb: Option<i32>,
    /// Payloads sent in two parts because their path carries no more, and
    /// payloads received so and put back together (ADR 0032).
    pub fragmented: u64,
    pub reassembled: u64,
    pub device_rx: u64,
    pub device_tx: u64,
    pub udp_rx: u64,
    pub udp_tx: u64,
    /// Offloaded sends: each carried several of `udp_tx`.
    pub udp_gso: u64,
    /// Datagrams the session rejected (bad MAC, replay, malformed).
    pub rejected: u64,
    /// Inner packets dropped: no usable path, too large, crypto refusal.
    pub send_dropped: u64,
    /// Bulk packets dropped because every usable path's window was full
    /// (ADR 0007): the sender's congestion control sees them as losses.
    pub congested: u64,
    /// Datagrams dropped on a full socket or outbox, or with no remote.
    pub udp_dropped: u64,
    /// Datagrams the interface refused as larger than its MTU
    /// (`EMSGSIZE`): path MTU probes above the ceiling, an expected answer
    /// of the search (ADR 0032), not a loss.
    pub udp_too_big: u64,
    /// Datagrams dropped by the send rate cap ([`Driver::with_send_limit`],
    /// ADR 0033): the engine sees them as losses.
    pub udp_limited: u64,
    /// Payloads the crypto module refused.
    pub open_rejected: u64,
    /// Relayed datagrams sent and delivered (ADR 0014).
    pub datagrams_tx: u64,
    pub datagrams_rx: u64,
    /// Relayed datagrams dropped: full queue, no relay, too large, no path,
    /// congested window, or refused on opening.
    pub datagrams_dropped: u64,
    /// Inner packets or stream payloads dropped on the engine's full
    /// delivery queues.
    pub deliver_dropped: u64,
    /// Times the session's timers ran. An idle session wakes a few times a
    /// second; far more means a deadline left in the past (a spinning loop).
    pub timer_runs: u64,
    /// Forward error correction of relayed flows (ADR 0018).
    pub fec: FecStats,
    pub paths: Vec<PathInfo>,
    /// Stream layer, if the driver carries streams.
    pub streams: Option<StreamStats>,
}

/// Requests to a running driver.
#[derive(Debug)]
pub enum Command {
    /// Add a socket; answers its index. With `read`, the driver reads it;
    /// without, the socket is shared and someone else feeds its datagrams
    /// through [`DriverHandle::inject`] (the PoP's dispatcher).
    AddSocket {
        socket: Arc<UdpSocket>,
        read: bool,
        reply: oneshot::Sender<usize>,
    },
    /// Open a path on a socket.
    AddPath {
        path_id: u8,
        binding: PathBinding,
        meta: PathMeta,
        reply: oneshot::Sender<Result<(), SessionError>>,
    },
    /// Forget a path's socket: its datagrams are dropped from now on. The
    /// session notices the silence and reroutes, as for a cut link.
    Unbind(u8),
    /// Close a path at once (its interface went away), unbind it, and
    /// release its socket if no other path uses it. Its id should not be
    /// reused in this session: the peer keeps the old replay window.
    RemovePath(u8),
    Stats(oneshot::Sender<Stats>),
    /// Record the trace kinds of this mask (`tresse_core::trace::kind`);
    /// 0 stops and drops what was kept.
    Trace(u32),
    /// Take the trace records kept so far, and how many were lost for
    /// not being taken in time.
    TakeTrace(oneshot::Sender<(Vec<Record>, u64)>),
    /// Open a stream towards `dst` (needs [`Driver::with_streams`]).
    OpenStream {
        dst: tresse_stream::Addr,
        reply: oneshot::Sender<io::Result<(StreamTx, StreamRx)>>,
    },
    Shutdown,
}

/// Handle to a running driver.
#[derive(Debug, Clone)]
pub struct DriverHandle {
    tx: mpsc::Sender<Command>,
    inbound: mpsc::Sender<Inbound>,
    datagrams: mpsc::Sender<Datagram>,
}

impl DriverHandle {
    async fn ask<T>(&self, f: impl FnOnce(oneshot::Sender<T>) -> Command) -> io::Result<T> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(f(tx))
            .await
            .map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))?;
        rx.await.map_err(|_| io::ErrorKind::BrokenPipe.into())
    }

    /// Add a socket the driver reads.
    pub async fn add_socket(&self, socket: Arc<UdpSocket>) -> io::Result<usize> {
        self.ask(|reply| Command::AddSocket {
            socket,
            read: true,
            reply,
        })
        .await
    }

    /// Add a shared socket that the driver only sends on.
    pub async fn add_shared_socket(&self, socket: Arc<UdpSocket>) -> io::Result<usize> {
        self.ask(|reply| Command::AddSocket {
            socket,
            read: false,
            reply,
        })
        .await
    }

    /// Hand the driver a datagram read elsewhere from its socket `socket`.
    /// Returns `false` if the driver's queue is full or it has stopped: the
    /// datagram is dropped, as a full socket buffer would.
    pub fn inject(&self, socket: usize, from: SocketAddr, data: Vec<u8>) -> bool {
        self.inbound
            .try_send(Inbound { socket, from, data })
            .is_ok()
    }

    /// Relay one datagram, once and unreliably (needs
    /// [`Driver::with_datagrams`]). Returns `false` if the queue is full or
    /// the driver has stopped: the datagram is dropped.
    pub fn send_datagram(&self, d: Datagram) -> bool {
        self.datagrams.try_send(d).is_ok()
    }

    /// Whether the driver has stopped.
    pub fn is_closed(&self) -> bool {
        self.tx.is_closed()
    }

    pub async fn add_path(
        &self,
        path_id: u8,
        binding: PathBinding,
        meta: PathMeta,
    ) -> io::Result<Result<(), SessionError>> {
        self.ask(|reply| Command::AddPath {
            path_id,
            binding,
            meta,
            reply,
        })
        .await
    }

    pub async fn unbind(&self, path_id: u8) -> io::Result<()> {
        self.tx
            .send(Command::Unbind(path_id))
            .await
            .map_err(|_| io::ErrorKind::BrokenPipe.into())
    }

    pub async fn remove_path(&self, path_id: u8) -> io::Result<()> {
        self.tx
            .send(Command::RemovePath(path_id))
            .await
            .map_err(|_| io::ErrorKind::BrokenPipe.into())
    }

    pub async fn stats(&self) -> io::Result<Stats> {
        self.ask(Command::Stats).await
    }

    /// Record the trace kinds of `mask` (`tresse_core::trace::kind`): the
    /// driver keeps the latest [`TRACE_KEEP`] records until
    /// [`DriverHandle::take_trace`]. 0 stops.
    pub async fn trace(&self, mask: u32) -> io::Result<()> {
        self.tx
            .send(Command::Trace(mask))
            .await
            .map_err(|_| io::ErrorKind::BrokenPipe.into())
    }

    /// The trace records kept since the last call, oldest first, and how
    /// many were lost since the trace was turned on.
    pub async fn take_trace(&self) -> io::Result<(Vec<Record>, u64)> {
        self.ask(Command::TakeTrace).await
    }

    /// Open a stream towards `dst`. Its first bytes leave with the open:
    /// no round trip (ADR 0009).
    pub async fn open_stream(&self, dst: tresse_stream::Addr) -> io::Result<(StreamTx, StreamRx)> {
        self.ask(|reply| Command::OpenStream { dst, reply }).await?
    }

    pub async fn shutdown(&self) {
        let _ = self.tx.send(Command::Shutdown).await;
    }
}

/// A datagram injected by the owner of a shared socket.
#[derive(Debug)]
pub struct Inbound {
    socket: usize,
    from: SocketAddr,
    data: Vec<u8>,
}

/// Trace records the driver keeps between two calls of
/// [`DriverHandle::take_trace`] (64 KiB): about 30 s of three loaded paths.
pub const TRACE_KEEP: usize = 4096;

/// One session's event loop.
pub struct Driver<D: PacketDevice, C: CryptoModule> {
    engine: Engine<C>,
    /// Trace records not yet taken, and those dropped to make room.
    trace: VecDeque<Record>,
    trace_dropped: u64,
    device: Arc<D>,
    /// Sockets by index; a released index is reused.
    sockets: Vec<Option<SocketSlot>>,
    bindings: [Option<PathBinding>; 256],
    origin: TokioInstant,
    crypto_tick: Duration,
    inbound_tx: mpsc::Sender<Inbound>,
    inbound_rx: mpsc::Receiver<Inbound>,
    commands: mpsc::Receiver<Command>,
    /// Datagrams of one offloaded send, end to end; which transmits went.
    gather: Vec<u8>,
    done: Vec<bool>,
    /// The driver's own counters; the engine keeps the others.
    stats: Stats,
    /// Cap on the datagrams sent per second, if set.
    send_limit: Option<SendLimit>,
    /// Streams, if enabled; their applications' messages, and their wake-up.
    streams: Option<Box<StreamHost>>,
    app_tx: mpsc::UnboundedSender<AppMsg>,
    app_rx: mpsc::UnboundedReceiver<AppMsg>,
    wake: Arc<Notify>,
    /// Datagrams to relay, and where the peer's go (ADR 0014).
    datagrams_rx: mpsc::Receiver<Datagram>,
    datagrams_out: Option<mpsc::Sender<Datagram>>,
}

struct SocketSlot {
    socket: Arc<UdpSocket>,
    /// Whether the loop reads it; a shared socket is fed by injection.
    read: bool,
    /// Segmentation offload: several datagrams to one remote in one call.
    gso: Option<quinn_udp::UdpSocketState>,
}

impl std::fmt::Debug for SocketSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SocketSlot")
            .field("socket", &self.socket)
            .field("read", &self.read)
            .field(
                "gso",
                &self
                    .gso
                    .as_ref()
                    .map(quinn_udp::UdpSocketState::max_gso_segments),
            )
            .finish()
    }
}

/// The offload state for a socket of `family`, or `None` where the kernel
/// cannot segment UDP.
///
/// Made on a throwaway socket: making it on the path socket would switch
/// that socket to `IP_PMTUDISC_PROBE`, and datagrams larger than a link's
/// MTU would then be dropped on the way instead of fragmented here (ADR 0019).
/// The state only records what the kernel supports.
fn gso_state(local: SocketAddr) -> Option<quinn_udp::UdpSocketState> {
    if std::env::var("TRESSE_UDP_GSO").is_ok_and(|v| v == "0") {
        return None;
    }
    let any: SocketAddr = match local {
        SocketAddr::V4(_) => (std::net::Ipv4Addr::UNSPECIFIED, 0).into(),
        SocketAddr::V6(_) => (std::net::Ipv6Addr::UNSPECIFIED, 0).into(),
    };
    let probe = std::net::UdpSocket::bind(any).ok()?;
    let state = quinn_udp::UdpSocketState::new((&probe).into()).ok()?;
    (state.max_gso_segments() > 1).then_some(state)
}

/// Wait until one of the sockets the loop reads has datagrams, read a
/// batch of them into `rx`: returns the socket's index. Starts after the
/// socket served last, so a busy socket cannot hide the others.
fn poll_sockets(
    sockets: &[Option<SocketSlot>],
    next: &mut usize,
    cx: &mut Context<'_>,
    rx: &mut RecvBatch,
) -> Poll<usize> {
    let count = sockets.len();
    for k in 0..count {
        let i = (*next + k) % count;
        let Some(Some(slot)) = sockets.get(i) else {
            continue;
        };
        if !slot.read {
            continue;
        }
        // A socket error (an ICMP report, say) is not a datagram: poll the
        // same socket again, a bounded number of times.
        for _ in 0..4 {
            match rx.poll_recv(&slot.socket, cx) {
                Poll::Ready(Ok(_)) => {
                    *next = (i + 1) % count;
                    return Poll::Ready(i);
                }
                Poll::Ready(Err(_)) => continue,
                Poll::Pending => break,
            }
        }
    }
    Poll::Pending
}

/// A batch already queued on one of the read sockets, if any.
fn try_recv_any(sockets: &[Option<SocketSlot>], rx: &mut RecvBatch) -> Option<usize> {
    sockets.iter().enumerate().find_map(|(i, s)| {
        let slot = s.as_ref().filter(|s| s.read)?;
        rx.try_recv(&slot.socket).ok().filter(|&n| n > 0)?;
        Some(i)
    })
}

impl<D: PacketDevice, C: CryptoModule> std::fmt::Debug for Driver<D, C> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Driver")
            .field("session", &self.engine.session().id())
            .field("sockets", &self.sockets.iter().flatten().count())
            .finish_non_exhaustive()
    }
}

impl<D: PacketDevice, C: CryptoModule + Send + 'static> Driver<D, C> {
    /// Build a driver; run it with [`Driver::run`].
    pub fn new(cfg: DriverConfig, device: Arc<D>, crypto: C) -> (Self, DriverHandle) {
        let engine = Engine::new(
            EngineConfig {
                role: cfg.role,
                session_id: cfg.session_id,
                keys: cfg.keys,
                seed: cfg.seed,
                label_key: cfg.label_key,
                policy: cfg.policy,
                path: cfg.path,
                session: cfg.session,
            },
            crypto,
        );
        let (inbound_tx, inbound_rx) = mpsc::channel(INBOUND_QUEUE);
        let (cmd_tx, commands) = mpsc::channel(16);
        let (app_tx, app_rx) = mpsc::unbounded_channel();
        let (datagrams_tx, datagrams_rx) = mpsc::channel(DATAGRAM_QUEUE);
        let driver = Self {
            engine,
            device,
            sockets: Vec::new(),
            bindings: [None; 256],
            origin: TokioInstant::now(),
            crypto_tick: cfg.crypto_tick,
            inbound_tx,
            inbound_rx,
            commands,
            gather: Vec::with_capacity(GSO_SEGMENTS * 2048),
            done: Vec::with_capacity(TRANSMIT_ITEMS),
            stats: Stats::default(),
            send_limit: None,
            streams: None,
            trace: VecDeque::new(),
            trace_dropped: 0,
            app_tx,
            app_rx,
            wake: Arc::new(Notify::new()),
            datagrams_rx,
            datagrams_out: None,
        };
        let inbound = driver.inbound_tx.clone();
        (
            driver,
            DriverHandle {
                tx: cmd_tx,
                inbound,
                datagrams: datagrams_tx,
            },
        )
    }

    /// Cap the datagrams this session sends at `pps` per second (ADR 0033);
    /// `0` leaves it unlimited. Over the cap a datagram is dropped, not
    /// delayed: the engine sees a loss and the sender slows down. Control
    /// datagrams are exempt.
    #[must_use]
    pub fn with_send_limit(mut self, pps: u32) -> Self {
        self.send_limit = SendLimit::new(pps, self.origin.elapsed());
        self
    }

    /// Carry streams (ADR 0009, 0010). Returns the queue of streams the peer
    /// opens; with nobody taking them, they are refused.
    pub fn with_streams(
        mut self,
        setup: StreamSetup,
    ) -> io::Result<(Self, mpsc::Receiver<Accepted>)> {
        let (host, accepted) = StreamHost::new(
            setup.side,
            setup.config,
            self.app_tx.clone(),
            Arc::clone(&self.wake),
        )?;
        self.engine.set_stream_cipher(setup.cipher);
        self.streams = Some(Box::new(host));
        Ok((self, accepted))
    }

    /// Relay UDP datagrams (ADR 0014), sealed by the stream AEAD: needs
    /// [`Driver::with_streams`] first. Returns the queue of datagrams the
    /// peer relays; a full queue drops them.
    pub fn with_datagrams(mut self) -> io::Result<(Self, mpsc::Receiver<Datagram>)> {
        if self.streams.is_none() {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "datagrams need the stream cipher",
            ));
        }
        let (tx, rx) = mpsc::channel(DATAGRAM_QUEUE);
        self.engine.enable_datagrams();
        self.datagrams_out = Some(tx);
        Ok((self, rx))
    }

    /// Hand the engine's outputs on: relayed datagrams to their queue,
    /// stream payloads to the stream host.
    fn forward_outputs(&mut self) {
        for d in self.engine.take_datagrams() {
            match self.datagrams_out.as_ref().map(|out| out.try_send(d)) {
                Some(Ok(())) => self.stats.datagrams_rx += 1,
                _ => self.stats.datagrams_dropped += 1,
            }
        }
        let (payloads, cipher) = self.engine.take_stream_payloads();
        if let (Some(host), Some(cipher)) = (self.streams.as_mut(), cipher) {
            for (ptype, payload) in payloads {
                host.on_payload(cipher, ptype, &payload);
            }
        }
    }

    /// Move stream data: outcomes, events, then as many payloads as the
    /// paths take now.
    fn pump_streams(&mut self) {
        let Some(mut host) = self.streams.take() else {
            return;
        };
        let now = self.now();
        {
            let (session, _, _) = self.engine.parts();
            while let Some(o) = session.poll_outcome() {
                host.on_outcome(o.tag, o.acked);
            }
        }
        host.on_events();
        let mut frames = [0u8; MAX_FRAMES];
        let mut sealed = [0u8; BUF];
        while let (session, transmits, Some(cipher)) = self.engine.parts() {
            let overhead = cipher.overhead();
            let ptype = cipher.payload_type();
            // No larger than every open path carries whole (ADR 0032): a
            // reliable payload is not cut in two. Room is asked for that
            // size: asking for more would leave out a path that carries
            // less.
            let room = session
                .payload_limit()
                .saturating_sub(overhead)
                .min(MAX_FRAMES);
            if !host.wants_to_send() || !session.can_send_tagged(now, room + overhead) {
                break;
            }
            let Some(t) = frames.get_mut(..room).and_then(|f| host.poll_transmit(f)) else {
                break;
            };
            let Some(f) = frames.get(..t.len) else {
                host.on_outcome(t.tag, false);
                break;
            };
            let n = match cipher.seal(f, &mut sealed) {
                Ok(n) => n,
                Err(_) => {
                    host.on_outcome(t.tag, false);
                    break;
                }
            };
            let payload = sealed.get(..n).unwrap_or_default();
            let r = if t.urgent {
                session.send_tagged_urgent(now, 0, ptype, payload, t.tag, transmits)
            } else {
                session.send_tagged(now, 0, ptype, payload, t.tag, transmits)
            };
            self.flush_if_full();
            if let Err(e) = r {
                tracing::debug!(error = ?e, tag = t.tag, "tagged send refused");
                host.stats.send_refused += 1;
                host.on_outcome(t.tag, false);
                break;
            }
        }
        // Refusals above are outcomes too.
        host.on_events();
        self.streams = Some(host);
    }

    fn now(&self) -> Instant {
        let us = self.origin.elapsed().as_micros();
        Instant::from_micros(u64::try_from(us).unwrap_or(u64::MAX))
    }

    fn to_tokio(&self, t: Instant) -> TokioInstant {
        self.origin + Duration::from_micros(t.as_micros())
    }

    fn add_socket(&mut self, socket: Arc<UdpSocket>, read: bool) -> usize {
        let index = self
            .sockets
            .iter()
            .position(Option::is_none)
            .unwrap_or(self.sockets.len());
        let gso = socket.local_addr().ok().and_then(gso_state);
        let slot = Some(SocketSlot { socket, read, gso });
        match self.sockets.get_mut(index) {
            Some(s) => *s = slot,
            None => self.sockets.push(slot),
        }
        index
    }

    /// Close and unbind a path; release its socket if no path uses it.
    fn remove_path(&mut self, path_id: u8) {
        let now = self.now();
        // Tells the peer at once (PATH_ABANDON, ADR 0015).
        self.engine.close_path(now, path_id);
        let Some(binding) = self
            .bindings
            .get_mut(usize::from(path_id))
            .and_then(Option::take)
        else {
            return;
        };
        let used = self
            .bindings
            .iter()
            .flatten()
            .any(|b| b.socket == binding.socket);
        if !used && let Some(s) = self.sockets.get_mut(binding.socket) {
            *s = None;
        }
    }

    /// Send what the core produced if the outbox is close to full; the
    /// rest goes at the end of the loop's turn, in batches.
    fn flush_if_full(&mut self) {
        if self.engine.transmits().len() + TRANSMIT_HEADROOM > TRANSMIT_ITEMS {
            self.flush_outbox();
        }
    }

    /// Send everything the core produced since the last flush. Datagrams to
    /// the same remote through the same socket go in one call where the
    /// kernel segments them (UDP GSO): equal sizes, the last one may be
    /// shorter. Order is kept per remote, which is all a path sees.
    fn flush_outbox(&mut self) {
        while let Some(r) = self.engine.poll_trace() {
            if self.trace.len() == TRACE_KEEP {
                self.trace.pop_front();
                self.trace_dropped += 1;
            }
            self.trace.push_back(r);
        }
        let out = self.engine.transmits();
        let n = out.len();
        self.done.clear();
        self.done.resize(n, false);
        if let Some(limit) = self.send_limit.as_mut() {
            let now = self.origin.elapsed();
            for (i, (_, bytes)) in out.iter().enumerate() {
                if !limit.allow(now, bytes) {
                    if let Some(d) = self.done.get_mut(i) {
                        *d = true;
                    }
                    self.stats.udp_limited += 1;
                    // Say so at powers of two, like a failing send.
                    if self.stats.udp_limited.is_power_of_two() {
                        tracing::warn!(
                            limited = self.stats.udp_limited,
                            "send rate cap reached: datagrams dropped"
                        );
                    }
                }
            }
        }
        for i in 0..n {
            if self.done.get(i).copied().unwrap_or(true) {
                continue;
            }
            let Some((path_id, first)) = out.get(i) else {
                break;
            };
            let len = first.len();
            let Some((sock, remote)) = route(&self.bindings, &self.sockets, path_id) else {
                if let Some(d) = self.done.get_mut(i) {
                    *d = true;
                }
                self.stats.udp_dropped += 1;
                continue;
            };
            let Some(Some(slot)) = self.sockets.get(sock) else {
                continue;
            };
            let max = slot
                .gso
                .as_ref()
                .map_or(1, quinn_udp::UdpSocketState::max_gso_segments)
                .min(GSO_SEGMENTS);
            // Gather this remote's run, from item i on.
            self.gather.clear();
            let mut count = 0usize;
            for j in i..n {
                if count >= max || self.done.get(j).copied().unwrap_or(true) {
                    continue;
                }
                let Some((pj, bytes)) = out.get(j) else {
                    break;
                };
                let lj = bytes.len();
                if pj != path_id
                    && self
                        .bindings
                        .get(usize::from(pj))
                        .copied()
                        .flatten()
                        .is_none_or(|b| b.socket != sock || b.remote != Some(remote))
                {
                    continue;
                }
                if count > 0 && lj > len {
                    break;
                }
                self.gather.extend_from_slice(bytes);
                if let Some(d) = self.done.get_mut(j) {
                    *d = true;
                }
                count += 1;
                if lj < len {
                    break;
                }
            }
            let sent = match (&slot.gso, count) {
                (Some(state), 2..) => state
                    .try_send(
                        (&*slot.socket).into(),
                        &quinn_udp::Transmit {
                            destination: remote,
                            ecn: None,
                            contents: &self.gather,
                            segment_size: Some(len),
                            src_ip: None,
                        },
                    )
                    .is_ok(),
                _ => false,
            };
            if sent {
                self.stats.udp_tx += count as u64;
                self.stats.udp_gso += 1;
                continue;
            }
            // One by one: a single datagram, no offload, or the kernel
            // refused the batch (it then stops offering offload).
            for chunk in self.gather.chunks(len) {
                match slot.socket.try_send_to(chunk, remote) {
                    Ok(_) => self.stats.udp_tx += 1,
                    Err(e) if e.raw_os_error() == Some(EMSGSIZE) => {
                        self.stats.udp_too_big += 1;
                        tracing::debug!(%remote, len = chunk.len(), "datagram above the interface MTU");
                    }
                    Err(e) => {
                        self.stats.udp_dropped += 1;
                        // Say why, at powers of two so a dead path is not a flood.
                        if self.stats.udp_dropped.is_power_of_two() {
                            tracing::warn!(error = %e, %remote, dropped = self.stats.udp_dropped, "UDP send failed");
                        }
                    }
                }
            }
        }
        // Drops on the engine's full queue are counted by the engine.
        self.engine.clear_transmits();
    }

    /// One datagram from a socket: the inner packets it carried wait in
    /// the engine for the device.
    fn on_inbound(&mut self, socket: usize, from: SocketAddr, data: &[u8]) {
        self.stats.udp_rx += 1;
        let now = self.now();
        if let Ok(path_id) = self.engine.on_datagram(now, data) {
            if let Some(Some(b)) = self.bindings.get_mut(usize::from(path_id)) {
                if b.learn {
                    b.socket = socket;
                    b.remote = Some(from);
                }
            } else if let Some(slot) = self.bindings.get_mut(usize::from(path_id)) {
                // A path the peer opened (PoP side): it lives on the
                // socket it arrived on, at the address it came from.
                *slot = Some(PathBinding {
                    socket,
                    remote: Some(from),
                    learn: true,
                });
            }
        }
        self.flush_if_full();
        self.forward_outputs();
        // Feedback carries outcomes; payloads carry credit and data.
        self.pump_streams();
    }

    fn on_timer(&mut self) {
        let now = self.now();
        self.engine.on_timer(now);
        self.flush_if_full();
        // Paths changed, a pace released, losses declared: streams move.
        self.pump_streams();
    }

    fn snapshot(&self) -> Stats {
        let mut s = self.stats.clone();
        let e = self.engine.stats();
        s.device_rx += e.device_rx;
        s.rejected += e.rejected;
        s.send_dropped += e.send_dropped;
        s.congested += e.congested;
        s.udp_dropped += e.transmit_dropped;
        s.open_rejected += e.open_rejected;
        s.datagrams_tx += e.datagrams_tx;
        s.datagrams_dropped += e.datagrams_dropped;
        s.deliver_dropped += e.deliver_dropped;
        s.timer_runs += e.timer_runs;
        let clock = self.engine.session().peer_clock();
        s.clock_offset_us = clock.offset_us();
        s.clock_skew_ppb = clock.skew_ppb();
        (s.fragmented, s.reassembled) = self.engine.session().fragmented();
        s.paths = self
            .engine
            .session()
            .paths()
            .map(|p| PathInfo {
                path_id: p.id(),
                state: p.state(),
                srtt: p.rtt().srtt(),
                loss_q16: p.loss_q16(),
                acked: p.counters().0,
                lost: p.counters().1,
                relative_delay_us: p.relative_delay_us(),
                in_flight: p.bytes_in_flight(),
                bandwidth_kbps: p.bandwidth_kbps(),
                stripe_window: p.stripe_window(),
                rttvar: p.rtt().rttvar(),
                queue_delay_us: p.queue_delay_us(),
                pacing_kbps: p.pacing_rate_kbps(),
                mtu: u16::try_from(p.mtu()).unwrap_or(u16::MAX),
                mtu_black_holes: p.pmtu().black_holes(),
                remote: self
                    .bindings
                    .get(usize::from(p.id()))
                    .copied()
                    .flatten()
                    .and_then(|b| b.remote),
            })
            .collect();
        s.streams = self.streams.as_ref().map(|h| h.snapshot());
        s.fec = self.engine.fec_stats();
        s
    }

    fn on_command(&mut self, cmd: Command) -> bool {
        match cmd {
            Command::AddSocket {
                socket,
                read,
                reply,
            } => {
                let i = self.add_socket(socket, read);
                let _ = reply.send(i);
            }
            Command::AddPath {
                path_id,
                binding,
                meta,
                reply,
            } => {
                let now = self.now();
                // Probes leave at once, at the next flush: bound by then.
                let r = self.engine.add_path(now, path_id, meta);
                if r.is_ok() {
                    if let Some(slot) = self.bindings.get_mut(usize::from(path_id)) {
                        *slot = Some(binding);
                    }
                    self.pump_streams();
                }
                let _ = reply.send(r);
            }
            Command::Unbind(path_id) => {
                if let Some(slot) = self.bindings.get_mut(usize::from(path_id)) {
                    *slot = None;
                }
            }
            Command::RemovePath(path_id) => {
                self.remove_path(path_id);
                self.pump_streams();
            }
            Command::Stats(reply) => {
                let _ = reply.send(self.snapshot());
            }
            Command::Trace(mask) => {
                self.engine.set_trace_mask(mask);
                if mask == 0 {
                    self.trace = VecDeque::new();
                }
            }
            Command::TakeTrace(reply) => {
                let lost = self.trace_dropped + self.engine.trace_overwritten();
                let _ = reply.send((self.trace.drain(..).collect(), lost));
            }
            Command::OpenStream { dst, reply } => {
                let r = match self.streams.as_mut() {
                    Some(host) => host.open(dst),
                    None => Err(io::Error::new(io::ErrorKind::Unsupported, "streams off")),
                };
                let _ = reply.send(r);
            }
            Command::Shutdown => return false,
        }
        true
    }

    /// Run until [`Command::Shutdown`], all handles dropped, or the device fails.
    pub async fn run(mut self) -> io::Result<()> {
        let device = Arc::clone(&self.device);
        let mut dev_buf = vec![0u8; BUF];
        let mut rx = RecvBatch::new()?;
        let mut next_socket = 0usize;
        let mut next_tick = TokioInstant::now() + self.crypto_tick;
        // One timer, moved when the deadline changes, instead of a new one
        // registered per packet.
        let sleep = tokio::time::sleep_until(next_tick);
        tokio::pin!(sleep);

        let result = loop {
            let now = self.now();
            let wake = self
                .engine
                .poll_timeout(now)
                .map(|t| self.to_tokio(t))
                .map_or(next_tick, |t| t.min(next_tick));
            if sleep.deadline() != wake {
                sleep.as_mut().reset(wake);
            }
            // Read the device only when a path can carry something: packets
            // then wait in the device's queue instead of being sealed into
            // nothing (a crypto handshake lost that way stalls for seconds).
            let can_send = self
                .engine
                .session()
                .paths()
                .any(|p| p.usable_for(Class::Ctrl));
            let streams_on = self.streams.is_some();
            let wake = Arc::clone(&self.wake);

            tokio::select! {
                biased;
                cmd = self.commands.recv() => {
                    match cmd {
                        Some(c) => if !self.on_command(c) { break Ok(()) },
                        None => break Ok(()),
                    }
                }
                i = std::future::poll_fn(|cx| {
                    poll_sockets(&self.sockets, &mut next_socket, cx, &mut rx)
                }) => {
                    let mut next = Some(i);
                    let mut rounds = 0;
                    while let Some(i) = next {
                        for (from, data) in rx.datagrams() {
                            self.on_inbound(i, from, data);
                        }
                        rounds += 1;
                        next = if rounds < RECV_ROUNDS { try_recv_any(&self.sockets, &mut rx) } else { None };
                    }
                    // One write for the batch: the device can coalesce it.
                    write_frames(&*device, self.engine.frames_mut(), &mut self.stats).await;
                }
                Some(inbound) = self.inbound_rx.recv() => {
                    let mut next = Some(inbound);
                    let mut count = 0;
                    while let Some(inbound) = next {
                        self.on_inbound(inbound.socket, inbound.from, &inbound.data);
                        count += 1;
                        next = if count < BATCH { self.inbound_rx.try_recv().ok() } else { None };
                    }
                    write_frames(&*device, self.engine.frames_mut(), &mut self.stats).await;
                }
                Some((id, msg)) = self.app_rx.recv(), if streams_on => {
                    if let Some(host) = self.streams.as_mut() {
                        host.on_app(id, msg);
                        for _ in 1..BATCH {
                            let Ok((id, msg)) = self.app_rx.try_recv() else { break };
                            host.on_app(id, msg);
                        }
                    }
                    self.pump_streams();
                }
                Some(d) = self.datagrams_rx.recv() => {
                    let mut next = Some(d);
                    let mut count = 0;
                    while let Some(d) = next {
                        if can_send {
                            let now = self.now();
                            self.engine.send_datagram(now, &d);
                            self.flush_if_full();
                        } else {
                            self.stats.datagrams_dropped += 1;
                        }
                        count += 1;
                        next = if count < BATCH { self.datagrams_rx.try_recv().ok() } else { None };
                    }
                }
                () = wake.notified(), if streams_on => {
                    if let Some(host) = self.streams.as_mut() {
                        host.on_wake();
                    }
                    self.pump_streams();
                }
                r = device.recv(&mut dev_buf), if can_send => {
                    match r {
                        Ok(n) => {
                            if let Some(pkt) = dev_buf.get(..n) {
                                self.engine.on_device_packet(self.now(), pkt);
                                self.flush_if_full();
                            }
                            for _ in 1..BATCH {
                                let Ok(n) = device.try_recv(&mut dev_buf) else { break };
                                if let Some(pkt) = dev_buf.get(..n) {
                                    self.engine.on_device_packet(self.now(), pkt);
                                    self.flush_if_full();
                                }
                            }
                        }
                        Err(e) => break Err(e),
                    }
                }
                () = &mut sleep => {
                    if TokioInstant::now() >= next_tick {
                        next_tick = TokioInstant::now() + self.crypto_tick;
                        self.engine.crypto_tick(self.now());
                    }
                    self.on_timer();
                }
            }
            // Due timers run after the branch, not before it: the select is
            // biased towards packets and commands, and under a steady flow
            // its timer branch would never be polled (no path evaluation, no
            // loss detection). Evaluating before reading would instead judge
            // paths on a silence whose feedback already waits in the socket:
            // each such spurious exit gives back everything in flight.
            let now = self.now();
            if self.engine.session_due(now) {
                self.on_timer();
            }
            self.flush_outbox();
        };
        self.sockets.clear();
        result
    }
}

/// The socket and remote a path sends through.
fn route(
    bindings: &[Option<PathBinding>; 256],
    sockets: &[Option<SocketSlot>],
    path_id: u8,
) -> Option<(usize, SocketAddr)> {
    let b = bindings.get(usize::from(path_id)).copied().flatten()?;
    let remote = b.remote?;
    matches!(sockets.get(b.socket), Some(Some(_))).then_some((b.socket, remote))
}

/// Write the inner packets the last datagrams carried.
async fn write_frames<D: PacketDevice>(device: &D, frames: &mut Vec<Vec<u8>>, stats: &mut Stats) {
    if frames.is_empty() {
        return;
    }
    match device.send_many(frames).await {
        Ok(n) => stats.device_tx += n as u64,
        Err(e) => log_device_error(&e),
    }
    frames.clear();
}

fn log_device_error(e: &io::Error) {
    tracing::warn!(error = %e, "device write failed");
}
