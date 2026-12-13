//! The packet device of one session at the PoP: a slice of the shared TUN.

use std::io;
use std::net::Ipv4Addr;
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
}

/// Source address of an IPv4 packet.
pub(crate) fn ipv4_src(p: &[u8]) -> Option<Ipv4Addr> {
    if p.first()? >> 4 != 4 {
        return None;
    }
    let b: [u8; 4] = p.get(12..16)?.try_into().ok()?;
    Some(Ipv4Addr::from(b))
}

/// Destination address of an IPv4 packet.
pub(crate) fn ipv4_dst(p: &[u8]) -> Option<Ipv4Addr> {
    if p.first()? >> 4 != 4 {
        return None;
    }
    let b: [u8; 4] = p.get(16..20)?.try_into().ok()?;
    Some(Ipv4Addr::from(b))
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

    async fn send(&self, packet: &[u8]) -> io::Result<usize> {
        if ipv4_src(packet) != Some(self.address) {
            // Spoofed or IPv6 (not routed in the MVP): dropped silently.
            return Ok(packet.len());
        }
        self.tun.send(packet).await
    }
}
