//! tresse PoP (BRIEF section 4d): the fixed end of every device's session.
//!
//! - One UDP socket receives every device's datagrams. A dispatcher reads
//!   the session id (unauthenticated, only to pick a key) and hands the
//!   datagram to that session's driver, which verifies the MAC first.
//! - A datagram of no known session may be a handshake (ADR 0002): MAC
//!   checked with the key derived from the PoP's public key, then Noise IK.
//!   Only devices listed in the configuration are accepted; a replayed first
//!   message is refused by its timestamp.
//! - One session per device, with a stable identity: a device that shakes
//!   hands again (restart, new paths) gets back its session id and inner
//!   address. Its paths are whatever addresses its datagrams come from.
//! - One TUN interface for all sessions. Packets read from it are routed to
//!   the session owning the destination address; packets from a session
//!   leave only with that session's source address (as WireGuard's allowed
//!   IPs). NAT towards the Internet is the host's (`scripts/pop-nat.sh`).

pub mod config;
mod device;
mod pop;

pub use config::{CryptoChoice, DeviceConfig, PopConfig, TunConfig};
pub use pop::{CrossShard, Pop, PopHandle, SessionInfo};
