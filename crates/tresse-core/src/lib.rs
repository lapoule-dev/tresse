//! tresse core: an I/O-free state machine (BRIEF section 8).
//!
//! Nothing here opens a socket, reads a clock or spawns a task. The caller
//! passes the current time ([`Instant`]) and randomness in, feeds received
//! datagrams and timer expiries, and carries out the returned actions.
//!
//! The crate is embeddable (ADR 0003): `no_std` without `alloc`, no floating
//! point, no panicking path. Capacities are const generics; every structure
//! is a plain value the caller places wherever its environment wants.
#![no_std]
#![deny(
    clippy::indexing_slicing,
    clippy::float_arithmetic,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic
)]
#![cfg_attr(
    test,
    allow(
        clippy::indexing_slicing,
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic
    )
)]

#[cfg(test)]
extern crate std;
pub mod clock;
pub mod config;
pub mod dedup;
pub mod flows;
mod law;
pub mod packet;
pub mod path;
pub mod pmtu;
pub mod ranges;
pub mod replay;
pub mod ring;
pub mod rng;
pub mod rtt;
pub mod session;
pub mod stash;
pub mod time;
pub mod trace;

pub use config::PathConfig;
pub use packet::{Authenticated, Dropped, authenticate};
pub use path::{Need, Outcome, Path, PathError, PathState, Role, RxVerdict, Transition};
pub use session::{
    Deliver, Delivery, Event, HOST_STASH, PathMeta, SendReport, Session, SessionConfig,
    SessionError, SessionKeys, Transmit,
};
pub use time::Instant;
