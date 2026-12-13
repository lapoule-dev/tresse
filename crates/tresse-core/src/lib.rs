//! tresse core: an I/O-free state machine (BRIEF section 8).
//!
//! Nothing here opens a socket, reads a clock or spawns a task. The caller
//! passes the current time ([`Instant`]) and randomness in, feeds received
//! datagrams and timer expiries, and carries out the returned actions.
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]

pub mod config;
pub mod packet;
pub mod path;
pub mod replay;
pub mod rtt;
pub mod time;

pub use config::PathConfig;
pub use packet::{Authenticated, Dropped, authenticate};
pub use path::{Need, Path, PathError, PathState, Role, RxVerdict, Transition};
pub use time::Instant;
