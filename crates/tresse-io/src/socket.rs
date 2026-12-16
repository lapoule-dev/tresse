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

/// The index of the interface called `name` (Apple systems bind by index).
#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "tvos",
    target_os = "watchos"
))]
pub fn interface_index(name: &str) -> io::Result<NonZeroU32> {
    let index = nix::net::if_::if_nametoindex(name).map_err(io::Error::from)?;
    NonZeroU32::new(index).ok_or_else(|| io::ErrorKind::NotFound.into())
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
    tokio::net::UdpSocket::from_std(open_udp(spec, false)?.into())
}

/// Open `shards` UDP sockets on the same address, one per core of a
/// sharded PoP (ADR 0019). The kernel hands each datagram of a session to
/// the socket of index `session id % shards`: a classic BPF program on the
/// `SO_REUSEPORT` group reads the session id from the header. Datagrams
/// without one (handshakes, junk) go to any socket. The sockets are not
/// registered with a runtime: register each in the thread that reads it.
pub fn bind_udp_shards(spec: &BindSpec, shards: usize) -> io::Result<Vec<std::net::UdpSocket>> {
    if shards <= 1 {
        return Ok(vec![open_udp(spec, false)?.into()]);
    }
    #[cfg(target_os = "linux")]
    {
        let mut out: Vec<Socket> = Vec::with_capacity(shards);
        let mut spec = spec.clone();
        for _ in 0..shards {
            let s = open_udp(&spec, true)?;
            // Port 0: the others join the port the first one got.
            if let Some(local) = s.local_addr()?.as_socket() {
                spec.local = local;
            }
            out.push(s);
        }
        // The group's indices follow the order of binding; the program is
        // the group's, set through any member.
        if let Some(first) = out.first() {
            steer::by_session(first, shards)?;
        }
        Ok(out.into_iter().map(Into::into).collect())
    }
    #[cfg(not(target_os = "linux"))]
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "sharded sockets need Linux",
    ))
}

#[cfg(target_os = "linux")]
mod steer {
    use std::io;

    use nix::sys::socket::{setsockopt, sockopt::AttachReusePortCbpf};
    use socket2::Socket;

    /// Offset of the session id in a data, control or compact header
    /// (ADR 0001, `tresse_proto::peek_session_id`), big-endian.
    const SESSION_ID_AT: u32 = 4;

    // Classic BPF opcodes (linux/filter.h).
    /// `BPF_LD | BPF_W | BPF_ABS` (0x00 | 0x00 | 0x20).
    const LD_W_ABS: u16 = 0x20;
    /// `BPF_ALU | BPF_MOD | BPF_K`.
    const ALU_MOD_K: u16 = 0x04 | 0x90;
    /// `BPF_RET | BPF_A`.
    const RET_A: u16 = 0x06 | 0x10;

    /// Attach to the socket's reuseport group a program returning
    /// `session id % shards`. A datagram too short to hold an id ends the
    /// program early: the kernel then picks by hash.
    pub(super) fn by_session(socket: &Socket, shards: usize) -> io::Result<()> {
        let n = u32::try_from(shards).map_err(|_| io::ErrorKind::InvalidInput)?;
        let mut prog = [
            libc::sock_filter {
                code: LD_W_ABS,
                jt: 0,
                jf: 0,
                k: SESSION_ID_AT,
            },
            libc::sock_filter {
                code: ALU_MOD_K,
                jt: 0,
                jf: 0,
                k: n,
            },
            libc::sock_filter {
                code: RET_A,
                jt: 0,
                jf: 0,
                k: 0,
            },
        ];
        let fprog = libc::sock_fprog {
            len: 3,
            filter: prog.as_mut_ptr(),
        };
        setsockopt(socket, AttachReusePortCbpf, &fprog).map_err(io::Error::from)
    }
}

fn open_udp(spec: &BindSpec, reuse_port: bool) -> io::Result<Socket> {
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
    // Best effort: where it is refused, routers or the kernel fragment
    // and the search finds the ceiling, as before it existed.
    dont_fragment(&socket, spec.local.is_ipv6()).ok();
    #[cfg(any(target_os = "linux", target_os = "android"))]
    if reuse_port {
        socket.set_reuse_port(true)?;
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    let _ = reuse_port;
    socket.set_nonblocking(true)?;
    socket.bind(&spec.local.into())?;
    Ok(socket)
}

/// No datagram of this socket is fragmented, here or on the way: one too
/// large for a link is dropped, which is what the search for each path's
/// datagram size measures (ADR 0032, RFC 8899 section 3). On Linux the
/// "probe" mode: the kernel sets the flag and does not apply its own
/// estimate of the route's MTU, so a probe above it still leaves.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn dont_fragment(socket: &Socket, v6: bool) -> io::Result<()> {
    use rustix::net::sockopt;
    // On an IPv6 socket too: it may carry IPv4 through mapped addresses.
    let v4 = sockopt::set_ip_mtu_discover(socket, sockopt::Ipv4PathMtuDiscovery::PROBE);
    if !v6 {
        return Ok(v4?);
    }
    sockopt::set_ipv6_mtu_discover(socket, sockopt::Ipv6PathMtuDiscovery::PROBE)?;
    // The mode alone still lets the kernel fragment IPv6 at the source.
    #[cfg(target_os = "linux")]
    nix::sys::socket::setsockopt(socket, nix::sys::socket::sockopt::Ipv6DontFrag, &true)?;
    Ok(())
}

#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "tvos",
    target_os = "watchos"
))]
fn dont_fragment(socket: &Socket, v6: bool) -> io::Result<()> {
    use nix::sys::socket::{setsockopt, sockopt};
    if v6 {
        setsockopt(socket, sockopt::Ipv6DontFrag, &true)?;
    } else {
        setsockopt(socket, sockopt::IpDontFrag, &true)?;
    }
    Ok(())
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

#[cfg(all(test, target_os = "linux"))]
#[allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]
mod tests {
    use super::*;

    /// Each session's datagrams reach the socket of index `id % shards`.
    #[test]
    fn sharded_sockets_are_steered_by_session_id() {
        let shards = 4;
        let sockets =
            bind_udp_shards(&BindSpec::any("127.0.0.1:0".parse().unwrap()), shards).unwrap();
        let to = sockets[0].local_addr().unwrap();
        assert!(sockets.iter().all(|s| s.local_addr().unwrap() == to));
        let sender = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        for id in [1u32, 2, 3, 4, 5, 0x1234_5679, u32::MAX] {
            let mut pkt = [0u8; 32];
            pkt[4..8].copy_from_slice(&id.to_be_bytes());
            sender.send_to(&pkt, to).unwrap();
            let want = (id % 4) as usize;
            let s = &sockets[want];
            s.set_read_timeout(Some(std::time::Duration::from_secs(1)))
                .unwrap();
            s.set_nonblocking(false).unwrap();
            let mut buf = [0u8; 64];
            let (n, _) = s
                .recv_from(&mut buf)
                .unwrap_or_else(|e| panic!("id {id}: {e}"));
            assert_eq!(&buf[4..8], &id.to_be_bytes(), "id {id} on socket {want}");
            assert_eq!(n, 32);
        }
    }
}
