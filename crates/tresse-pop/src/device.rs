//! The packet device of one session at the PoP: a slice of the shared TUN.

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::Arc;

use tokio::sync::{Mutex, mpsc};
use tresse_io::PacketDevice;

/// Packets routed from the TUN to one session, bounded.
pub(crate) const SESSION_QUEUE: usize = 1024;

/// Receives what the router sends to this session's address; sends to the
/// shared TUN only packets whose source is the session's address.
pub(crate) struct SessionDevice<T: PacketDevice> {
    pub(crate) rx: Mutex<mpsc::Receiver<Vec<u8>>>,
    pub(crate) tun: Arc<T>,
    pub(crate) address: Ipv4Addr,
    pub(crate) address6: Option<Ipv6Addr>,
}

/// Source address of an IPv4 or IPv6 packet.
pub(crate) fn ip_src(p: &[u8]) -> Option<IpAddr> {
    match p.first()? >> 4 {
        4 => Some(IpAddr::V4(<[u8; 4]>::try_from(p.get(12..16)?).ok()?.into())),
        6 => Some(IpAddr::V6(<[u8; 16]>::try_from(p.get(8..24)?).ok()?.into())),
        _ => None,
    }
}

/// Destination address of an IPv4 or IPv6 packet.
pub(crate) fn ip_dst(p: &[u8]) -> Option<IpAddr> {
    match p.first()? >> 4 {
        4 => Some(IpAddr::V4(<[u8; 4]>::try_from(p.get(16..20)?).ok()?.into())),
        6 => Some(IpAddr::V6(
            <[u8; 16]>::try_from(p.get(24..40)?).ok()?.into(),
        )),
        _ => None,
    }
}

impl<T: PacketDevice> PacketDevice for SessionDevice<T> {
    async fn recv(&self, buf: &mut [u8]) -> io::Result<usize> {
        let p = self
            .rx
            .lock()
            .await
            .recv()
            .await
            .ok_or_else(|| io::Error::from(io::ErrorKind::BrokenPipe))?;
        let dst = buf
            .get_mut(..p.len())
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        dst.copy_from_slice(&p);
        Ok(p.len())
    }

    fn try_recv(&self, buf: &mut [u8]) -> io::Result<usize> {
        let p = self
            .rx
            .try_lock()
            .map_err(|_| io::Error::from(io::ErrorKind::WouldBlock))?
            .try_recv()
            .map_err(|e| match e {
                mpsc::error::TryRecvError::Empty => io::ErrorKind::WouldBlock,
                mpsc::error::TryRecvError::Disconnected => io::ErrorKind::BrokenPipe,
            })?;
        let dst = buf
            .get_mut(..p.len())
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        dst.copy_from_slice(&p);
        Ok(p.len())
    }

    async fn send(&self, packet: &[u8]) -> io::Result<usize> {
        if !self.own(packet) {
            // Spoofed, or IPv6 from a device that has no IPv6 address:
            // dropped silently.
            return Ok(packet.len());
        }
        self.tun.send(packet).await
    }

    async fn send_many(&self, packets: &mut Vec<Vec<u8>>) -> io::Result<usize> {
        let before = packets.len();
        packets.retain(|p| self.own(p));
        let spoofed = before - packets.len();
        Ok(self.tun.send_many(packets).await? + spoofed)
    }
}

impl<T: PacketDevice> SessionDevice<T> {
    /// Whether `packet` comes from this session's address.
    fn own(&self, packet: &[u8]) -> bool {
        match ip_src(packet) {
            Some(IpAddr::V4(a)) => a == self.address,
            Some(IpAddr::V6(a)) => Some(a) == self.address6,
            None => false,
        }
    }
}
