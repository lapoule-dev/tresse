//! Sources and sinks of inner packets.

use std::future::Future;
use std::io;

use tokio::sync::{Mutex, mpsc};

/// A device that carries whole IP packets: a TUN interface on Linux and
/// macOS, `packetFlow` on iOS (PR 12), an in-memory channel in tests.
pub trait PacketDevice: Send + Sync + 'static {
    /// Receive one packet into `buf`; returns its length.
    fn recv(&self, buf: &mut [u8]) -> impl Future<Output = io::Result<usize>> + Send;
    /// Send one packet.
    fn send(&self, packet: &[u8]) -> impl Future<Output = io::Result<usize>> + Send;
    /// Receive one packet if one is already queued, without waiting
    /// (`WouldBlock` otherwise). Lets the driver handle a batch of packets
    /// per wake-up; the default never has one.
    fn try_recv(&self, _buf: &mut [u8]) -> io::Result<usize> {
        Err(io::ErrorKind::WouldBlock.into())
    }
}

/// In-memory device: the driver side. Bounded both ways.
#[derive(Debug)]
pub struct MemDevice {
    from_peer: Mutex<mpsc::Receiver<Vec<u8>>>,
    to_peer: mpsc::Sender<Vec<u8>>,
}

/// In-memory device: the test side.
#[derive(Debug)]
pub struct MemPeer {
    pub tx: mpsc::Sender<Vec<u8>>,
    pub rx: mpsc::Receiver<Vec<u8>>,
}

impl MemDevice {
    /// A device and its peer, each direction holding up to `cap` packets.
    pub fn pair(cap: usize) -> (MemDevice, MemPeer) {
        let (to_dev, from_peer) = mpsc::channel(cap);
        let (to_peer, from_dev) = mpsc::channel(cap);
        (
            MemDevice {
                from_peer: Mutex::new(from_peer),
                to_peer,
            },
            MemPeer {
                tx: to_dev,
                rx: from_dev,
            },
        )
    }
}

impl PacketDevice for MemDevice {
    async fn recv(&self, buf: &mut [u8]) -> io::Result<usize> {
        let pkt = self
            .from_peer
            .lock()
            .await
            .recv()
            .await
            .ok_or_else(|| io::Error::from(io::ErrorKind::BrokenPipe))?;
        let dst = buf
            .get_mut(..pkt.len())
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        dst.copy_from_slice(&pkt);
        Ok(pkt.len())
    }

    async fn send(&self, packet: &[u8]) -> io::Result<usize> {
        // Full means the reader is slow: drop, as a NIC would.
        match self.to_peer.try_send(packet.to_vec()) {
            Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => Ok(packet.len()),
            Err(mpsc::error::TrySendError::Closed(_)) => Err(io::ErrorKind::BrokenPipe.into()),
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod tun {
    use std::io;
    use std::net::{Ipv4Addr, Ipv6Addr};

    use super::PacketDevice;

    /// How to create a TUN interface.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct TunSpec {
        /// Interface name (Linux); macOS assigns `utunN`.
        pub name: Option<String>,
        /// Address and prefix length of the tunnel interface.
        pub ipv4: (Ipv4Addr, u8),
        /// IPv6 address and prefix length, if the tunnel carries IPv6.
        pub ipv6: Option<(Ipv6Addr, u8)>,
        pub mtu: u16,
    }

    /// Create the interface and bring it up. Needs `CAP_NET_ADMIN` on Linux.
    pub fn open_tun(spec: &TunSpec) -> io::Result<tun_rs::AsyncDevice> {
        let mut b = tun_rs::DeviceBuilder::new()
            .ipv4(spec.ipv4.0, spec.ipv4.1, None)
            .mtu(spec.mtu);
        if let Some((a, p)) = spec.ipv6 {
            b = b.ipv6(a, p);
        }
        if let Some(name) = &spec.name {
            b = b.name(name.clone());
        }
        b.build_async()
    }

    impl PacketDevice for tun_rs::AsyncDevice {
        async fn recv(&self, buf: &mut [u8]) -> io::Result<usize> {
            tun_rs::AsyncDevice::recv(self, buf).await
        }
        async fn send(&self, packet: &[u8]) -> io::Result<usize> {
            tun_rs::AsyncDevice::send(self, packet).await
        }
        fn try_recv(&self, buf: &mut [u8]) -> io::Result<usize> {
            tun_rs::AsyncDevice::try_recv(self, buf)
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use tun::{TunSpec, open_tun};
