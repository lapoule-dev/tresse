//! Interface-bound UDP sockets.
//!
//! A path is a network interface (Wi-Fi, a cellular modem, a tethered phone).
//! The socket of a path is bound to its interface at the socket level, so the
//! kernel sends through it whatever the routing table says:
//! `SO_BINDTODEVICE` on Linux and Android, `IP_BOUND_IF` / `IPV6_BOUND_IF` on
//! Apple systems.

use std::io;
use std::net::SocketAddr;
#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "tvos",
    target_os = "watchos"
))]
use std::num::NonZeroU32;

use socket2::{Domain, Protocol, Socket, Type};

/// Interface a socket is bound to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Interface {
    /// By name (Linux, Android).
    #[cfg(any(target_os = "linux", target_os = "android"))]
    Name(String),
    /// By index (Apple systems).
    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "tvos",
        target_os = "watchos"
    ))]
    Index(NonZeroU32),
}

/// How to open the socket of one path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BindSpec {
    /// Local address; port 0 lets the kernel choose.
    pub local: SocketAddr,
    /// Interface to bind to; `None` follows the routing table.
    pub interface: Option<Interface>,
    /// Socket buffer sizes, best effort (the kernel may cap them).
    pub buffer_bytes: usize,
}

impl BindSpec {
    pub fn any(local: SocketAddr) -> Self {
        Self {
            local,
            interface: None,
            buffer_bytes: 4 << 20,
        }
    }
}

/// Open a non-blocking UDP socket as `spec` says, registered with the
/// current Tokio runtime.
pub fn bind_udp(spec: &BindSpec) -> io::Result<tokio::net::UdpSocket> {
    let domain = Domain::for_address(spec.local);
    let socket = Socket::new(domain, Type::DGRAM, Some(Protocol::UDP))?;
    if spec.local.is_ipv6() {
        socket.set_only_v6(false).ok();
    }
    // Best effort: a capped buffer is not an error.
    socket.set_recv_buffer_size(spec.buffer_bytes).ok();
    socket.set_send_buffer_size(spec.buffer_bytes).ok();
    if let Some(iface) = &spec.interface {
        bind_interface(&socket, iface, spec.local.is_ipv6())?;
    }
    socket.set_nonblocking(true)?;
    socket.bind(&spec.local.into())?;
    tokio::net::UdpSocket::from_std(socket.into())
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn bind_interface(socket: &Socket, iface: &Interface, _v6: bool) -> io::Result<()> {
    let Interface::Name(name) = iface;
    socket.bind_device(Some(name.as_bytes()))
}

#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "tvos",
    target_os = "watchos"
))]
fn bind_interface(socket: &Socket, iface: &Interface, v6: bool) -> io::Result<()> {
    let Interface::Index(index) = iface;
    if v6 {
        socket.bind_device_by_index_v6(Some(*index))
    } else {
        socket.bind_device_by_index_v4(Some(*index))
    }
}

/// Datagrams read from a UDP socket in one system call (`recvmmsg` on
/// Linux, through quinn-udp; one at a time elsewhere). The buffers are
/// allocated once.
pub struct RecvBatch {
    state: quinn_udp::UdpSocketState,
    buf: Vec<u8>,
    meta: [quinn_udp::RecvMeta; RECV_BATCH],
    count: usize,
}

/// Datagrams one read can give.
pub const RECV_BATCH: usize = 32;
/// Room for one datagram: more than a tunnel datagram ever needs.
const RECV_SLOT: usize = 2048;

impl std::fmt::Debug for RecvBatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RecvBatch")
            .field("count", &self.count)
            .finish_non_exhaustive()
    }
}

impl RecvBatch {
    /// The state quinn-udp wants is made on a throwaway socket: making it on
    /// the path socket would change that socket's path MTU behaviour
    /// (ADR 0019). Reading does not use it.
    pub fn new() -> io::Result<Self> {
        let probe = std::net::UdpSocket::bind((std::net::Ipv4Addr::UNSPECIFIED, 0))?;
        Ok(Self {
            state: quinn_udp::UdpSocketState::new((&probe).into())?,
            buf: vec![0; RECV_BATCH * RECV_SLOT],
            meta: [quinn_udp::RecvMeta::default(); RECV_BATCH],
            count: 0,
        })
    }

    /// Read what `socket` has queued, waiting for at least one datagram.
    /// Returns how many were read.
    pub fn poll_recv(
        &mut self,
        socket: &tokio::net::UdpSocket,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<usize>> {
        loop {
            match socket.poll_recv_ready(cx) {
                std::task::Poll::Ready(Ok(())) => {}
                std::task::Poll::Ready(Err(e)) => return std::task::Poll::Ready(Err(e)),
                std::task::Poll::Pending => return std::task::Poll::Pending,
            }
            match self.try_recv(socket) {
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => continue,
                r => return std::task::Poll::Ready(r),
            }
        }
    }

    /// Read what `socket` has queued, without waiting (`WouldBlock` if
    /// nothing is).
    pub fn try_recv(&mut self, socket: &tokio::net::UdpSocket) -> io::Result<usize> {
        self.count = 0;
        let Self {
            state, buf, meta, ..
        } = self;
        let mut slots = buf.chunks_mut(RECV_SLOT);
        let mut iovs: [std::io::IoSliceMut<'_>; RECV_BATCH] =
            std::array::from_fn(|_| std::io::IoSliceMut::new(slots.next().unwrap_or_default()));
        let n = socket.try_io(tokio::io::Interest::READABLE, || {
            state.recv(socket.into(), &mut iovs, meta)
        })?;
        self.count = n.min(RECV_BATCH);
        Ok(self.count)
    }

    /// The datagrams of the last read: sender and bytes. A slot holding
    /// several datagrams of one sender (receive offload) gives each.
    pub fn datagrams(&self) -> impl Iterator<Item = (SocketAddr, &[u8])> + '_ {
        self.meta
            .iter()
            .take(self.count)
            .enumerate()
            .flat_map(move |(i, m)| {
                let slot = self
                    .buf
                    .get(i * RECV_SLOT..i * RECV_SLOT + m.len.min(RECV_SLOT))
                    .unwrap_or_default();
                slot.chunks(m.stride.max(1)).map(move |d| (m.addr, d))
            })
    }
}
