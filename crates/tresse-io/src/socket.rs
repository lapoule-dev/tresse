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
