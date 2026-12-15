//! tresse adaptation layer (BRIEF section 3), I/O-free part: what is
//! decided about an inner packet **before** the crypto module hides it.
//!
//! - [`classify`]: traffic class (interactive or bulk) and 16-bit flow label,
//!   from the IP header of the inner packet.
//! - [`udp`]: UDP datagrams read from and written to IP packets, and the
//!   relay frame that carries them between client and PoP (ADR 0014).
//! - [`reorder`]: the reorder buffer of a striped flow (ADR 0016).
//! - [`fec`]: forward error correction of interactive flows (ADR 0018).
//!
//! Opening a TUN device is I/O and lives in `tresse-io` (ADR 0005); this
//! crate is embeddable like the core (ADR 0003): `no_std`, no `alloc`, no
//! floating point, no panicking path.
#![no_std]
#![deny(
    clippy::indexing_slicing,
    clippy::float_arithmetic,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic
)]

mod classify;
pub mod fec;
pub mod reorder;
pub mod udp;

pub use classify::{Classified, Classifier, Policy};
