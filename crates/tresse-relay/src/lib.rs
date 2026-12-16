//! The relay engine (ADR 0020): everything a tresse host does between its
//! sockets and its packet device, without I/O, threads or clock.
//!
//! - [`engine`]: one session with its crypto module, classifier and
//!   relayed datagrams. Fed datagrams, inner packets and time; it leaves
//!   datagrams to send on paths, inner packets and datagrams to deliver.
//! - [`fec`]: forward error correction of relayed interactive flows
//!   (ADR 0018).
//! - [`fq_codel`]: the ingress queue of striped frames (ADR 0021).
//!
//! `tresse-io` runs the engine with real sockets, a TUN and the clock; the
//! simulator runs it in simulated time, so what it does is reproducible to
//! the packet. Unlike `tresse-core`, it allocates: flow tables, queues.

use std::net::SocketAddr;

use tresse_adapt::udp::{FRAME_OVERHEAD, Mode, Part};

pub mod engine;
pub mod fec;
pub mod fq_codel;
pub mod pcap;

pub use engine::{Engine, EngineConfig, EngineStats, HostSession, Transmits};
pub use fec::{FecFlows, FecStats};
pub use fq_codel::{FqCodel, FqCodelConfig, FqCodelStats};

/// Largest frames carried in one payload, before sealing: one inner packet
/// of the tunnel's default MTU (1380) plus WireGuard's 32 bytes, minus the
/// AEAD's 24, so stream and relay datagrams are no larger than tunnel
/// datagrams.
pub const MAX_FRAMES: usize = 1388;

/// Largest payload of one [`Datagram`]: its frame stays within
/// [`MAX_FRAMES`], so a relayed datagram is no larger on the paths than a
/// tunnel packet. Larger datagrams go in several pieces.
pub const MAX_PIECE: usize = MAX_FRAMES - FRAME_OVERHEAD;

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
