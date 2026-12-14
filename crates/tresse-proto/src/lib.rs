//! tresse wire format: header, control frames, encoding and decoding.
//!
//! This crate performs no I/O, holds no clock and never allocates. Every
//! decoder works on borrowed buffers and returns an error, never panics, on
//! malformed input. See `BRIEF.md`, section 5, and `docs/adr/0001-wire-format.md`.
//!
//! Three packet layouts share the first byte (version in the high nibble,
//! packet kind in the low nibble):
//!
//! - [`Header`]: the full 32-byte header, for data and control packets.
//! - [`CompactHeader`]: a 24-byte form for small interactive data packets.
//! - [`HopEnvelope`]: a 24-byte envelope that wraps a whole tresse packet on a
//!   local hop between nodes of a pool (relay and mesh transit).
#![cfg_attr(not(test), no_std)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]

mod codec;
mod error;
pub mod frame;
mod header;
mod hop;
pub mod mac;
pub mod seq;

pub use error::Error;
pub use frame::{Chain, Frame, Frames, NodeId};
pub use header::{
    Class, CompactHeader, Flags, Frag, Header, PacketKind, PayloadType, peek_kind, peek_session_id,
};
pub use hop::{HopEnvelope, HopFlags};

/// Wire format version carried in the high nibble of the first byte.
pub const VERSION: u8 = 1;
/// Length of the full header.
pub const HEADER_LEN: usize = 32;
/// Length of the compact header.
pub const COMPACT_HEADER_LEN: usize = 24;
/// Length of the local-hop envelope.
pub const HOP_ENVELOPE_LEN: usize = 24;
/// Ceiling on local hops through the mesh (BRIEF section 4d).
pub const MAX_HOPS: usize = 5;
/// Reordering lanes of class `STRIPE` (ADR 0009): a flow uses lane
/// `flow_label % STRIPE_LANES`, and its packets carry that lane's sequence
/// number in `global_seq`.
pub const STRIPE_LANES: usize = 16;

/// Result type of this crate.
pub type Result<T> = core::result::Result<T, Error>;
