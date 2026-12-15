//! tresse platform I/O (BRIEF sections 3 and 8): everything the I/O-free core
//! does not do.
//!
//! - [`socket`]: UDP sockets bound to one network interface, so each path
//!   leaves through its own link whatever the routing table says.
//! - [`device`]: where inner packets come from and go to: a TUN device, or an
//!   in-memory device for tests and the bench.
//! - [`driver`]: the event loop. It owns a [`tresse_core::Session`], a crypto
//!   module and a classifier, feeds them datagrams, inner packets and time,
//!   and carries out what they return.
//! - [`fec`]: forward error correction of relayed interactive flows.
//!
//! One driver is one session. The PoP runs one per device (PR 7).

pub mod device;
pub mod driver;
pub mod fec;
pub mod handshake;
pub mod socket;
pub mod streams;

pub use device::{MemDevice, MemPeer, PacketDevice};
pub use driver::{
    Command, Datagram, Driver, DriverConfig, DriverHandle, Inbound, MAX_PIECE, PathBinding,
    PathInfo, Stats,
};
pub use handshake::{ConnectOptions, connect};
pub use socket::{BindSpec, Interface, RECV_BATCH, RecvBatch, bind_udp, bind_udp_shards};
pub use streams::{Accepted, FromStream, StreamRx, StreamSetup, StreamStats, StreamTx};

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use device::{Tun, TunQueue, TunSpec, open_tun, open_tun_queues};
