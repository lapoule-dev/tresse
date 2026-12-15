//! The event loop: drives one I/O-free [`Session`] with real sockets, a
//! packet device, a crypto module and the clock.
//!
//! ```text
//!  device ─recv─▶ classify ─▶ crypto.seal ─▶ session.send ─▶ outbox ─▶ sockets
//!  sockets ─recv─▶ session.on_datagram ─▶ inbox ─▶ crypto.open ─▶ device.send
//!  clock ───────▶ session.on_timeout, crypto.tick
//! ```
//!
//! With [`Driver::with_datagrams`], the driver also relays UDP datagrams
//! (ADR 0014): [`DriverHandle::send_datagram`] seals one under the stream
//! AEAD and sends it once, unreliably; the peer's arrive on the returned
//! queue.
//!
//! The core's callbacks are synchronous; the driver collects what they
//! produce in a bounded outbox (datagrams) and inbox (deliveries), then
//! carries it out. A full socket buffer drops the datagram (UDP semantics);
//! every drop is counted.
//!
//! Remote addresses: a path either has a fixed remote (client: the PoP) or
//! learns it from the last authenticated datagram that the session accepted
//! on it (PoP: the device behind NAT). A replayed or forged datagram is
//! rejected by the session before any address changes.

use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::net::UdpSocket;
use tokio::sync::{Notify, mpsc, oneshot};
use tokio::time::Instant as TokioInstant;
use tresse_adapt::udp::{
    FRAME_OVERHEAD, FecFrame, Frame, Mode, Part, decode_fec, decode_frame, encode_frame,
};
use tresse_adapt::{Classifier, Policy};
use tresse_core::{
    Deliver, Delivery, Event, HOST_STASH, Instant, PathConfig, PathMeta, PathState, Role, Session,
    SessionConfig, SessionError, SessionKeys, Transmit,
};
use tresse_crypto::{CryptoError, CryptoModule, Opened, Sealed};
use tresse_proto::{Class, PayloadType};

use crate::device::PacketDevice;
use crate::fec::{FecFlows, FecStats};
use crate::streams::{Accepted, AppMsg, StreamHost, StreamRx, StreamSetup, StreamStats, StreamTx};

/// Largest inner packet or datagram handled.
const BUF: usize = 2048;
/// Datagrams injected for shared sockets, queued for the loop.
const INBOUND_QUEUE: usize = 1024;
/// Datagrams one core call may produce before the outbox drops.
const OUTBOX_ITEMS: usize = 128;
/// Room kept in the outbox for one more core call (duplicates on every path).
const OUTBOX_HEADROOM: usize = 16;
/// Most datagrams in one offloaded send (the kernel takes up to 64).
const GSO_SEGMENTS: usize = 32;
/// Deliveries one datagram may produce (one, in practice).
const INBOX_ITEMS: usize = 8;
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
    pub remote: Option<SocketAddr>,
}

/// Counters of one driver.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Stats {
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
    /// Payloads the crypto module refused.
    pub open_rejected: u64,
    /// Relayed datagrams sent and delivered (ADR 0014).
    pub datagrams_tx: u64,
    pub datagrams_rx: u64,
    /// Relayed datagrams dropped: full queue, no relay, too large, no path,
    /// congested window, or refused on opening.
    pub datagrams_dropped: u64,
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

/// One relayed UDP datagram (ADR 0014). `remote` is the far end: where it
/// goes when sent from the client, where it came from when delivered there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Datagram {
    /// Identifies the flow at both ends; chosen by the client.
    pub flow: u32,
    pub remote: SocketAddr,
    /// How the datagram crosses the paths; the peer learns it with the
    /// datagram.
    pub mode: Mode,
    /// The flow's frame number in this direction, for the receiver's
    /// reorder buffer (striped flows) and to put a cut datagram together.
    pub seq: u16,
    /// TTL (hop limit) of the datagram as it reached the relay (ADR 0017).
    pub ttl: u8,
    /// Which piece of a datagram larger than [`MAX_PIECE`] this is.
    pub part: Part,
    /// Protect with forward error correction (ADR 0018): set by the
    /// sender for interactive flows, and seen by the receiver.
    pub fec: bool,
    /// At most [`MAX_PIECE`] bytes.
    pub payload: Vec<u8>,
}

/// Bytes a repair adds over the frame it follows: FEC headers, and room
/// for the stream AEAD.
const FEC_SPARE_OVERHEAD: usize = 64;

/// Largest payload of one [`Datagram`]: its frame stays within
/// [`crate::streams::MAX_FRAMES`], so a relayed datagram is no larger on
/// the paths than a tunnel packet. Larger datagrams go in several pieces.
pub const MAX_PIECE: usize = crate::streams::MAX_FRAMES - FRAME_OVERHEAD;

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

/// Datagrams produced by one core call, in one buffer.
struct Outbox {
    buf: Vec<u8>,
    items: Vec<(u8, usize, usize)>,
    dropped: u64,
}

impl Outbox {
    fn new() -> Self {
        Self {
            buf: Vec::with_capacity(OUTBOX_ITEMS * 256),
            items: Vec::with_capacity(OUTBOX_ITEMS),
            dropped: 0,
        }
    }
}

impl Transmit for Outbox {
    fn transmit(&mut self, path_id: u8, datagram: &[u8]) {
        if self.items.len() >= OUTBOX_ITEMS {
            self.dropped += 1;
            return;
        }
        let start = self.buf.len();
        self.buf.extend_from_slice(datagram);
        self.items.push((path_id, start, datagram.len()));
    }
}

/// Payloads delivered by one core call.
struct Inbox {
    buf: Vec<u8>,
    items: Vec<(PayloadType, usize, usize)>,
}

impl Deliver for Inbox {
    fn deliver(&mut self, d: Delivery<'_>) {
        if self.items.len() >= INBOX_ITEMS {
            return;
        }
        let start = self.buf.len();
        self.buf.extend_from_slice(d.payload);
        self.items.push((d.payload_type, start, d.payload.len()));
    }
}

/// The session a host runs: with a stash for reinjection (ADR 0013).
type HostSession = Session<8, 1024, 32, Box<[u8]>>;

/// One session's event loop.
pub struct Driver<D: PacketDevice, C: CryptoModule> {
    session: Box<HostSession>,
    crypto: C,
    classifier: Classifier,
    device: Arc<D>,
    /// Sockets by index; a released index is reused.
    sockets: Vec<Option<SocketSlot>>,
    bindings: [Option<PathBinding>; 256],
    origin: TokioInstant,
    crypto_tick: Duration,
    inbound_tx: mpsc::Sender<Inbound>,
    inbound_rx: mpsc::Receiver<Inbound>,
    commands: mpsc::Receiver<Command>,
    outbox: Outbox,
    /// Datagrams of one offloaded send, end to end.
    gather: Vec<u8>,
    inbox: Inbox,
    stats: Stats,
    /// Streams, if enabled; their applications' messages, and their wake-up.
    streams: Option<Box<StreamHost>>,
    app_tx: mpsc::UnboundedSender<AppMsg>,
    app_rx: mpsc::UnboundedReceiver<AppMsg>,
    wake: Arc<Notify>,
    /// Datagrams to relay, and where the peer's go (ADR 0014).
    datagrams_rx: mpsc::Receiver<Datagram>,
    datagrams_out: Option<mpsc::Sender<Datagram>>,
    fec: FecFlows,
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

/// Wait until one of the sockets the loop reads has a datagram, read it
/// into `buf`: `(socket index, sender, length)`. Starts after the socket
/// served last, so a busy socket cannot hide the others.
fn poll_sockets(
    sockets: &[Option<SocketSlot>],
    next: &mut usize,
    cx: &mut Context<'_>,
    buf: &mut [u8],
) -> Poll<(usize, SocketAddr, usize)> {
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
            let mut rb = tokio::io::ReadBuf::new(buf);
            match slot.socket.poll_recv_from(cx, &mut rb) {
                Poll::Ready(Ok(from)) => {
                    *next = (i + 1) % count;
                    return Poll::Ready((i, from, rb.filled().len()));
                }
                Poll::Ready(Err(_)) => continue,
                Poll::Pending => break,
            }
        }
    }
    Poll::Pending
}

/// A datagram already queued on one of the read sockets, if any.
fn try_recv_any(
    sockets: &[Option<SocketSlot>],
    buf: &mut [u8],
) -> Option<(usize, SocketAddr, usize)> {
    sockets.iter().enumerate().find_map(|(i, s)| {
        let slot = s.as_ref().filter(|s| s.read)?;
        let (n, from) = slot.socket.try_recv_from(buf).ok()?;
        Some((i, from, n))
    })
}

impl<D: PacketDevice, C: CryptoModule> std::fmt::Debug for Driver<D, C> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Driver")
            .field("session", &self.session.id())
            .field("sockets", &self.sockets.iter().flatten().count())
            .finish_non_exhaustive()
    }
}

impl<D: PacketDevice, C: CryptoModule + Send + 'static> Driver<D, C> {
    /// Build a driver; run it with [`Driver::run`].
    pub fn new(cfg: DriverConfig, device: Arc<D>, crypto: C) -> (Self, DriverHandle) {
        let session = Box::new(
            Session::new(
                cfg.role,
                cfg.session_id,
                cfg.keys,
                cfg.seed,
                cfg.path,
                cfg.session,
            )
            .with_stash(vec![0u8; HOST_STASH].into_boxed_slice()),
        );
        let (inbound_tx, inbound_rx) = mpsc::channel(INBOUND_QUEUE);
        let (cmd_tx, commands) = mpsc::channel(16);
        let (app_tx, app_rx) = mpsc::unbounded_channel();
        let (datagrams_tx, datagrams_rx) = mpsc::channel(DATAGRAM_QUEUE);
        let driver = Self {
            session,
            crypto,
            classifier: Classifier::new(cfg.label_key, cfg.policy),
            device,
            sockets: Vec::new(),
            bindings: [None; 256],
            origin: TokioInstant::now(),
            crypto_tick: cfg.crypto_tick,
            inbound_tx,
            inbound_rx,
            commands,
            outbox: Outbox::new(),
            gather: Vec::with_capacity(GSO_SEGMENTS * 2048),
            inbox: Inbox {
                buf: Vec::with_capacity(BUF),
                items: Vec::new(),
            },
            stats: Stats::default(),
            streams: None,
            app_tx,
            app_rx,
            wake: Arc::new(Notify::new()),
            datagrams_rx,
            datagrams_out: None,
            fec: FecFlows::default(),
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

    /// Carry streams (ADR 0009, 0010). Returns the queue of streams the peer
    /// opens; with nobody taking them, they are refused.
    pub fn with_streams(
        mut self,
        setup: StreamSetup,
    ) -> io::Result<(Self, mpsc::Receiver<Accepted>)> {
        let (host, accepted) = StreamHost::new(setup, self.app_tx.clone(), Arc::clone(&self.wake))?;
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
        self.datagrams_out = Some(tx);
        Ok((self, rx))
    }

    /// Seal and send one relayed datagram. No retransmission: a loss is the
    /// application's to handle, as on any UDP path, or the forward error
    /// correction's for a protected flow (ADR 0018).
    fn send_datagram(&mut self, d: &Datagram, frame: &mut [u8], sealed: &mut [u8]) {
        if self.streams.is_none() || d.payload.len() > MAX_PIECE {
            self.stats.datagrams_dropped += 1;
            return;
        }
        let f = Frame {
            flow: d.flow,
            remote: d.remote,
            mode: d.mode,
            seq: d.seq,
            ttl: d.ttl,
            part: d.part,
            fec: d.fec,
            payload: &d.payload,
        };
        let Some(n) = encode_frame(&f, frame) else {
            self.stats.datagrams_dropped += 1;
            return;
        };
        let class = match d.mode {
            Mode::Bulk => Class::Bulk,
            Mode::Stripe => Class::Stripe,
            Mode::Rt => Class::Rt,
        };
        let Some(bytes) = frame.get(..n) else {
            return;
        };
        let sent = self.send_frame(d.flow, class, bytes, sealed);
        if sent {
            self.stats.datagrams_tx += 1;
        } else {
            self.stats.datagrams_dropped += 1;
        }
        if d.fec {
            let now = self.now();
            if !sent {
                self.fec.refused(d.flow, now);
            }
            let due = self.fec.sent(d.flow, d.seq, bytes, now);
            for _ in 0..due {
                // In spare room only: a repair never takes the place of
                // the frames it protects.
                if self.fec.held(now) {
                    self.fec.skipped(d.flow, now, false);
                    break;
                }
                if !self.session.has_spare(n + FEC_SPARE_OVERHEAD) {
                    self.fec.skipped(d.flow, now, true);
                    break;
                }
                let Some(n) = self.fec.repair(d.flow, now, frame) else {
                    break;
                };
                // Repairs spread over the paths: a repair on one path
                // gives back a frame lost on another.
                if let Some(r) = frame.get(..n) {
                    self.send_frame(d.flow, Class::Stripe, r, sealed);
                }
            }
        }
        self.flush_if_full();
    }

    /// Repairs of the protected flows that stopped sending with frames not
    /// yet covered (ADR 0018), in spare room only.
    fn send_tail_repairs(&mut self, now: Instant) {
        if self.fec.deadline().is_none_or(|t| t > now) {
            return;
        }
        let mut flows = Vec::new();
        self.fec.tails_due(now, &mut flows);
        let mut frame = [0u8; crate::streams::MAX_FRAMES];
        let mut sealed = [0u8; crate::streams::MAX_FRAMES + FEC_SPARE_OVERHEAD];
        for (flow, count) in flows {
            for _ in 0..count {
                if self.fec.held(now) || !self.session.has_spare(frame.len()) {
                    self.fec.skipped(flow, now, !self.fec.held(now));
                    break;
                }
                match self.fec.repair(flow, now, &mut frame) {
                    Some(n) => {
                        if let Some(r) = frame.get(..n) {
                            self.send_frame(flow, Class::Stripe, r, &mut sealed);
                        }
                    }
                    // Not owed again: the deadline must move on.
                    None => {
                        self.fec.skipped(flow, now, false);
                        break;
                    }
                }
            }
        }
        self.flush_if_full();
    }

    /// Seal one relay or FEC frame of `flow` and hand it to the session;
    /// the caller flushes. Returns whether the session took it.
    fn send_frame(&mut self, flow: u32, class: Class, bytes: &[u8], sealed: &mut [u8]) -> bool {
        let Some(host) = self.streams.as_mut() else {
            return false;
        };
        let ptype = host.cipher.datagram_payload_type();
        let Some(payload) = host
            .cipher
            .seal_datagram(bytes, sealed)
            .ok()
            .and_then(|n| sealed.get(..n))
        else {
            return false;
        };
        let now = self.now();
        // One label per flow: the scheduler keeps a flow on its path.
        let label = (flow ^ (flow >> 16)) as u16;
        match self
            .session
            .send(now, class, label, ptype, payload, &mut self.outbox)
        {
            Ok(_) => true,
            Err(e) => {
                tracing::trace!(error = ?e, flow, "datagram dropped");
                false
            }
        }
    }

    /// One relayed datagram from the peer, or an FEC frame of a flow.
    fn on_datagram_payload(&mut self, ptype: PayloadType, payload: &[u8], opened: &mut [u8]) {
        let (Some(host), Some(_)) = (self.streams.as_ref(), self.datagrams_out.as_ref()) else {
            self.stats.datagrams_dropped += 1;
            return;
        };
        let Some(bytes) = host
            .cipher
            .open_datagram(ptype, payload, opened)
            .ok()
            .and_then(|n| opened.get(..n))
        else {
            self.stats.open_rejected += 1;
            return;
        };
        let now = self.now();
        if let Some((flow, f)) = decode_fec(bytes) {
            match f {
                FecFrame::Repair(body) => {
                    self.fec.on_repair(flow, body, now);
                    self.deliver_recovered(flow);
                }
                FecFrame::Report(r) => self.fec.on_report(flow, r),
            }
            return;
        }
        let Some(f) = decode_frame(bytes) else {
            self.stats.open_rejected += 1;
            return;
        };
        if f.fec && !self.fec.received(f.flow, f.seq, bytes, now) {
            // Already given back by a repair.
            return;
        }
        self.deliver_datagram(&f);
        if f.fec {
            self.deliver_recovered(f.flow);
            let mut out = [0u8; 16];
            if let Some(n) = self.fec.report(f.flow, &mut out) {
                let mut sealed = [0u8; 64];
                if let Some(r) = out.get(..n) {
                    self.send_frame(f.flow, Class::Rt, r, &mut sealed);
                    self.flush_if_full();
                }
            }
        }
    }

    fn deliver_datagram(&mut self, f: &Frame<'_>) {
        let Some(out) = self.datagrams_out.as_ref() else {
            return;
        };
        let d = Datagram {
            flow: f.flow,
            remote: f.remote,
            mode: f.mode,
            seq: f.seq,
            ttl: f.ttl,
            part: f.part,
            fec: f.fec,
            payload: f.payload.to_vec(),
        };
        if out.try_send(d).is_ok() {
            self.stats.datagrams_rx += 1;
        } else {
            self.stats.datagrams_dropped += 1;
        }
    }

    /// Hand on the frames of `flow` that repairs gave back.
    fn deliver_recovered(&mut self, flow: u32) {
        let mut buf = [0u8; crate::fec::SYMBOL];
        while let Some(n) = self.fec.recovered(flow, &mut buf) {
            if let Some(f) = buf.get(..n).and_then(decode_frame) {
                self.deliver_datagram(&f);
            }
        }
    }

    /// Move stream data: outcomes, events, then as many payloads as the
    /// paths take now.
    fn pump_streams(&mut self) {
        let Some(mut host) = self.streams.take() else {
            return;
        };
        while let Some(o) = self.session.poll_outcome() {
            host.on_outcome(o.tag, o.acked);
        }
        host.on_events();
        let now = self.now();
        let mut frames = [0u8; crate::streams::MAX_FRAMES];
        let mut sealed = [0u8; BUF];
        let overhead = host.cipher.overhead();
        let ptype = host.cipher.payload_type();
        while host.wants_to_send()
            && self
                .session
                .can_send_tagged(now, crate::streams::MAX_FRAMES + overhead)
        {
            let Some(t) = host.poll_transmit(&mut frames) else {
                break;
            };
            let Some(f) = frames.get(..t.len) else {
                host.on_outcome(t.tag, false);
                break;
            };
            let n = match host.cipher.seal(f, &mut sealed) {
                Ok(n) => n,
                Err(_) => {
                    host.on_outcome(t.tag, false);
                    break;
                }
            };
            let payload = sealed.get(..n).unwrap_or_default();
            let r = if t.urgent {
                self.session
                    .send_tagged_urgent(now, 0, ptype, payload, t.tag, &mut self.outbox)
            } else {
                self.session
                    .send_tagged(now, 0, ptype, payload, t.tag, &mut self.outbox)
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
        let _ = self.session.close_path(now, path_id);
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
        if self.outbox.items.len() + OUTBOX_HEADROOM > OUTBOX_ITEMS {
            self.flush_outbox();
        }
    }

    /// Send everything the core produced since the last flush. Datagrams to
    /// the same remote through the same socket go in one call where the
    /// kernel segments them (UDP GSO): equal sizes, the last one may be
    /// shorter. Order is kept per remote, which is all a path sees.
    fn flush_outbox(&mut self) {
        let n = self.outbox.items.len();
        let mut done = 0u128;
        for i in 0..n {
            if done & (1u128 << i) != 0 {
                continue;
            }
            let Some(&(path_id, _, len)) = self.outbox.items.get(i) else {
                break;
            };
            let Some((sock, remote)) = self.route(path_id) else {
                done |= 1u128 << i;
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
                if count >= max || done & (1u128 << j) != 0 {
                    continue;
                }
                let Some(&(pj, sj, lj)) = self.outbox.items.get(j) else {
                    break;
                };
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
                let Some(bytes) = self.outbox.buf.get(sj..sj + lj) else {
                    break;
                };
                self.gather.extend_from_slice(bytes);
                done |= 1u128 << j;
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
                    Err(_) => self.stats.udp_dropped += 1,
                }
            }
        }
        self.stats.udp_dropped += self.outbox.dropped;
        self.outbox.buf.clear();
        self.outbox.items.clear();
        self.outbox.dropped = 0;
    }

    /// The socket and remote a path sends through.
    fn route(&self, path_id: u8) -> Option<(usize, SocketAddr)> {
        let b = self.bindings.get(usize::from(path_id)).copied().flatten()?;
        let remote = b.remote?;
        matches!(self.sockets.get(b.socket), Some(Some(_))).then_some((b.socket, remote))
    }

    /// Hand a sealed payload to the session.
    fn send_payload(&mut self, class: Class, flow_label: u16, payload: &[u8]) {
        let now = self.now();
        let ptype = self.crypto.payload_type();
        match self
            .session
            .send(now, class, flow_label, ptype, payload, &mut self.outbox)
        {
            Ok(_) => {}
            Err(SessionError::Congested) => self.stats.congested += 1,
            Err(e) => {
                tracing::debug!(error = ?e, ?class, len = payload.len(), "send dropped");
                self.stats.send_dropped += 1;
            }
        }
        self.flush_if_full();
    }

    fn handle_sealed(
        &mut self,
        r: Result<Sealed, CryptoError>,
        buf: &[u8],
        class: Class,
        label: u16,
    ) {
        match r {
            Ok(Sealed::Payload(n)) => {
                if let Some(p) = buf.get(..n) {
                    self.send_payload(class, label, p);
                }
            }
            // Handshake messages go everywhere, as control traffic.
            Ok(Sealed::Handshake(n)) => {
                if let Some(p) = buf.get(..n) {
                    self.send_payload(Class::Ctrl, 0, p);
                }
            }
            Ok(Sealed::Nothing) => {}
            Err(e) => {
                tracing::debug!(error = ?e, "crypto refused to seal");
                self.stats.send_dropped += 1;
            }
        }
    }

    /// One inner packet from the device.
    fn on_device_packet(&mut self, pkt: &[u8], sealed: &mut [u8]) {
        self.stats.device_rx += 1;
        let c = self.classifier.classify(pkt);
        let r = self.crypto.seal(pkt, sealed);
        self.handle_sealed(r, sealed, c.class, c.flow_label);
    }

    /// One datagram from a socket. Returns inner packets to write.
    fn on_inbound(
        &mut self,
        socket: usize,
        from: SocketAddr,
        data: &[u8],
        opened: &mut [u8],
        frames: &mut Vec<Vec<u8>>,
    ) {
        self.stats.udp_rx += 1;
        let now = self.now();
        let accepted = self
            .session
            .on_datagram(now, data, &mut self.outbox, &mut self.inbox);
        match accepted {
            Ok(path_id) => {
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
            Err(e) => {
                tracing::debug!(error = ?e, %from, "datagram rejected");
                self.stats.rejected += 1;
            }
        }
        self.flush_if_full();

        let items = std::mem::take(&mut self.inbox.items);
        let buf = std::mem::take(&mut self.inbox.buf);
        for &(ptype, start, len) in &items {
            let Some(payload) = buf.get(start..start + len) else {
                continue;
            };
            if ptype == PayloadType::STREAM || ptype == PayloadType::STREAM_CLEAR {
                // Stream payloads have their own AEAD (ADR 0010); never the
                // IP crypto module.
                if let Some(host) = self.streams.as_mut() {
                    host.on_payload(ptype, payload);
                }
                continue;
            }
            if ptype == PayloadType::DATAGRAM || ptype == PayloadType::DATAGRAM_CLEAR {
                self.on_datagram_payload(ptype, payload, opened);
                continue;
            }
            match self.crypto.open(payload, opened) {
                Ok(Opened::Frame(n)) => {
                    if let Some(f) = opened.get(..n) {
                        frames.push(f.to_vec());
                    }
                }
                Ok(Opened::Reply(n)) => {
                    tracing::trace!(len = n, "crypto reply");
                    if let Some(reply) = opened.get(..n) {
                        self.send_payload(Class::Ctrl, 0, reply);
                    }
                    // A completed handshake may release queued packets.
                    self.drain_crypto(opened);
                }
                Ok(Opened::Nothing) => self.drain_crypto(opened),
                Err(e) => {
                    tracing::debug!(error = ?e, len, "crypto refused to open");
                    self.stats.open_rejected += 1;
                }
            }
        }
        let mut items = items;
        let mut buf = buf;
        items.clear();
        buf.clear();
        self.inbox.items = items;
        self.inbox.buf = buf;
        // Feedback carries outcomes; payloads carry credit and data.
        self.pump_streams();
    }

    fn drain_crypto(&mut self, scratch: &mut [u8]) {
        // Bounded: the crypto module's own queue is bounded.
        for _ in 0..256 {
            match self.crypto.drain(scratch) {
                Ok(Sealed::Nothing) | Err(_) => return,
                // Packets queued during a handshake lost their class; they
                // are few and go as bulk.
                r => self.handle_sealed(r, scratch, Class::Bulk, 0),
            }
        }
    }

    fn on_timer(&mut self) {
        self.stats.timer_runs += 1;
        let now = self.now();
        self.session.on_timeout(now, &mut self.outbox);
        self.flush_if_full();
        while let Some(e) = self.session.poll_event() {
            match e {
                Event::PathAdded(id) => tracing::debug!(path = id, "path added"),
                Event::Path(t) => tracing::info!(?t, "path transition"),
                Event::PathAbandoned { path_id, code } => {
                    tracing::info!(path = path_id, code, "path abandoned by the peer")
                }
                Event::PathRetired(id) => tracing::debug!(path = id, "path retired"),
            }
        }
        // Paths changed, a pace released, losses declared: streams move.
        self.pump_streams();
        self.send_tail_repairs(now);
    }

    fn snapshot(&self) -> Stats {
        let mut s = self.stats.clone();
        s.paths = self
            .session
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
                remote: self
                    .bindings
                    .get(usize::from(p.id()))
                    .copied()
                    .flatten()
                    .and_then(|b| b.remote),
            })
            .collect();
        s.streams = self.streams.as_ref().map(|h| h.snapshot());
        s.fec = self.fec.stats();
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
                let r = self.session.add_path(now, path_id, meta);
                if r.is_ok() {
                    if let Some(slot) = self.bindings.get_mut(usize::from(path_id)) {
                        *slot = Some(binding);
                    }
                    // Start probing at once.
                    self.on_timer();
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
                // Tell the peer at once (PATH_ABANDON, ADR 0015).
                self.on_timer();
            }
            Command::Stats(reply) => {
                let _ = reply.send(self.snapshot());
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
        let mut sealed = vec![0u8; BUF];
        let mut opened = vec![0u8; BUF];
        let mut frame = vec![0u8; BUF + FRAME_OVERHEAD];
        let mut rx_buf = vec![0u8; BUF];
        let mut next_socket = 0usize;
        let mut frames: Vec<Vec<u8>> = Vec::with_capacity(INBOX_ITEMS);
        let mut next_tick = TokioInstant::now() + self.crypto_tick;
        // One timer, moved when the deadline changes, instead of a new one
        // registered per packet.
        let sleep = tokio::time::sleep_until(next_tick);
        tokio::pin!(sleep);

        let result = loop {
            let now = self.now();
            let wake = self
                .session
                .poll_timeout(now)
                .into_iter()
                .chain(self.fec.deadline())
                .min()
                .map(|t| self.to_tokio(t))
                .map_or(next_tick, |t| t.min(next_tick));
            if sleep.deadline() != wake {
                sleep.as_mut().reset(wake);
            }
            // Read the device only when a path can carry something: packets
            // then wait in the device's queue instead of being sealed into
            // nothing (a crypto handshake lost that way stalls for seconds).
            let can_send = self.session.paths().any(|p| p.usable_for(Class::Ctrl));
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
                (i, from, n) = std::future::poll_fn(|cx| {
                    poll_sockets(&self.sockets, &mut next_socket, cx, &mut rx_buf)
                }) => {
                    let mut next = Some((i, from, n));
                    let mut count = 0;
                    while let Some((i, from, n)) = next {
                        if let Some(data) = rx_buf.get(..n) {
                            self.on_inbound(i, from, data, &mut opened, &mut frames);
                        }
                        count += 1;
                        next = if count < BATCH { try_recv_any(&self.sockets, &mut rx_buf) } else { None };
                    }
                    // One write for the batch: the device can coalesce it.
                    write_frames(&*device, &mut frames, &mut self.stats).await;
                }
                Some(inbound) = self.inbound_rx.recv() => {
                    let mut next = Some(inbound);
                    let mut count = 0;
                    while let Some(inbound) = next {
                        self.on_inbound(inbound.socket, inbound.from, &inbound.data, &mut opened, &mut frames);
                        count += 1;
                        next = if count < BATCH { self.inbound_rx.try_recv().ok() } else { None };
                    }
                    write_frames(&*device, &mut frames, &mut self.stats).await;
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
                            self.send_datagram(&d, &mut frame, &mut sealed);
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
                                self.on_device_packet(pkt, &mut sealed);
                            }
                            for _ in 1..BATCH {
                                let Ok(n) = device.try_recv(&mut dev_buf) else { break };
                                if let Some(pkt) = dev_buf.get(..n) {
                                    self.on_device_packet(pkt, &mut sealed);
                                }
                            }
                        }
                        Err(e) => break Err(e),
                    }
                }
                () = &mut sleep => {
                    if TokioInstant::now() >= next_tick {
                        next_tick = TokioInstant::now() + self.crypto_tick;
                        let r = self.crypto.tick(&mut sealed);
                        self.handle_sealed(r, &sealed, Class::Ctrl, 0);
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
            if self.session.poll_timeout(now).is_some_and(|t| t <= now) {
                self.on_timer();
            }
            self.flush_outbox();
        };
        self.sockets.clear();
        result
    }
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
