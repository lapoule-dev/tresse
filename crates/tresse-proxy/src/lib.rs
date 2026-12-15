//! tresse split TCP proxy (BRIEF section 4c, ADR 0009).
//!
//! The device terminates the application's TCP connection; the bytes cross
//! in a `tresse` stream; the PoP opens an ordinary TCP connection to the
//! real server. TLS stays end to end: the proxy never sees inside it.
//!
//! - [`policy`]: which connections the device proxies (opt-in by
//!   destination and port), and where the PoP refuses to connect.
//! - [`splice`]: one connection joined to one stream, both ways, with
//!   half-close and resets carried across.
//! - [`tproxy`]: capture on Linux by transparent redirection (`TPROXY`).
//! - [`egress`]: the PoP side.
//! - [`udp`]: the UDP relay (ADR 0014): selected UDP carried as unreliable
//!   datagrams, sent from a PoP socket per application socket.
//!
//! **End-to-end semantics change**: the device acknowledges bytes before the
//! server has them. If the PoP fails, acknowledged bytes can be lost. The
//! proxy is opt-in per destination and port.

pub mod egress;
pub mod policy;
pub mod splice;
#[cfg(target_os = "linux")]
pub mod tproxy;
pub mod udp;

pub use egress::{Egress, EgressStats};
pub use policy::{Cidr, EgressPolicy, ProxyRules};
pub use splice::{Endpoint, SpliceStats, splice, splice_tcp};
/// Below this TTL, a packet is a path probe and is never captured.
pub use tresse_adapt::udp::PROBE_TTL;
pub use udp::{Captured, UdpConfig, UdpEgress, UdpSplit, UdpStats, run_client};

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use tresse_stream::Addr;

/// Reset codes of proxied streams (beyond `tresse_stream::REFUSED` and
/// `tresse_io::streams::ABORTED`).
pub mod codes {
    /// The PoP's policy forbids the destination.
    pub const FORBIDDEN: u16 = 16;
    /// The server could not be reached (refused, timed out, unreachable).
    pub const UNREACHABLE: u16 = 17;
    /// The TCP connection was reset.
    pub const TCP_RESET: u16 = 18;
}

pub fn to_addr(s: SocketAddr) -> Addr {
    match s.ip() {
        IpAddr::V4(ip) => Addr::v4(ip.octets(), s.port()),
        // An IPv4-mapped address (a dual-stack listener) travels as IPv4.
        IpAddr::V6(ip) => match ip.to_ipv4_mapped() {
            Some(v4) => Addr::v4(v4.octets(), s.port()),
            None => Addr::v6(ip.octets(), s.port()),
        },
    }
}

pub fn to_socket_addr(a: &Addr) -> SocketAddr {
    let ip = if a.v6 {
        IpAddr::V6(Ipv6Addr::from(a.ip))
    } else {
        let mut v4 = [0u8; 4];
        v4.copy_from_slice(a.ip.get(..4).unwrap_or(&[0; 4]));
        IpAddr::V4(Ipv4Addr::from(v4))
    };
    SocketAddr::new(ip, a.port)
}
