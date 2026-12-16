//! tresse client: the Linux and macOS daemon, and in [`tunnel`] the portable part
//! the iOS and Android shells run through `tresse-ffi`. On Linux: one session to the PoP over every configured
//! interface at once.
//!
//! - Each path is a UDP socket bound to one interface (`SO_BINDTODEVICE`), so
//!   it leaves through that link whatever the routing table says.
//! - The handshake (ADR 0002) runs on the first path that answers.
//! - Inner traffic enters through a TUN interface; the configured prefixes
//!   are routed into it. The default route is not replaced: use
//!   `0.0.0.0/1` and `128.0.0.0/1` to send everything, as `wg-quick` does,
//!   which leaves each interface's own default route for the bound sockets.
//! - `tresse-ctl status` reads the path table from a Unix control socket.
//! - With a `[usb]` section, phones tethered over USB are detected while
//!   the client runs and pooled as extra paths (`usb`).

pub mod config;
pub mod control;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod daemon;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod links;
#[cfg(target_os = "macos")]
mod macos;
pub mod tunnel;
pub mod usb;

pub use config::{ClientConfig, PathConfig};
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use daemon::run;
