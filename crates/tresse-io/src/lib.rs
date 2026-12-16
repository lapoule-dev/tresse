//! tresse platform I/O (BRIEF sections 3 and 8): everything the I/O-free core
//! does not do.
//!
//! - [`socket`]: UDP sockets bound to one network interface, so each path
//!   leaves through its own link whatever the routing table says.
//! - [`device`]: where inner packets come from and go to: a TUN device, or an
//!   in-memory device for tests and the bench.
//! - [`driver`]: the event loop. It owns a [`tresse_relay::Engine`] (the
//!   session, its crypto module, classifier and relayed datagrams), feeds it
//!   datagrams, inner packets and time, and carries out what it returns.
//!
//! One driver is one session. The PoP runs one per device (PR 7).

pub mod device;
pub mod driver;
pub mod handshake;
pub mod limit;
pub mod socket;
pub mod streams;

pub use device::{MemDevice, MemPeer, PacketDevice};
pub use driver::{
    Command, Driver, DriverConfig, DriverHandle, Inbound, PathBinding, PathInfo, Stats,
};
pub use handshake::{ConnectOptions, connect};
pub use limit::SendLimit;
pub use socket::{BindSpec, Interface, RECV_BATCH, RecvBatch, bind_udp, bind_udp_shards};
pub use streams::{Accepted, FromStream, StreamRx, StreamSetup, StreamStats, StreamTx};
pub use tresse_relay::{Datagram, MAX_PIECE, fec};

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use device::{Tun, TunQueue, TunSpec, open_tun, open_tun_queues};

#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "tvos",
    target_os = "watchos"
))]
pub use socket::interface_index;
