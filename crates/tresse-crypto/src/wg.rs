//! Embedded user-space WireGuard (boringtun), carried by `tresse` (ADR 0004).

use boringtun::noise::{Tunn, TunnResult};
use boringtun::x25519::{PublicKey, StaticSecret};
use tresse_proto::PayloadType;

use crate::{CryptoError, CryptoModule, Opened, Sealed};

/// One WireGuard peer relationship, without sockets: datagrams in and out
/// are `tresse` payloads.
pub struct WgEmbedded {
    tunn: Tunn,
}

impl core::fmt::Debug for WgEmbedded {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("WgEmbedded(..)")
    }
}

impl WgEmbedded {
    /// `index` distinguishes local sessions (WireGuard receiver index base).
    pub fn new(
        static_private: [u8; 32],
        peer_public: [u8; 32],
        preshared: Option<[u8; 32]>,
        keepalive_secs: Option<u16>,
        index: u32,
    ) -> Self {
        let tunn = Tunn::new(
            StaticSecret::from(static_private),
            PublicKey::from(peer_public),
            preshared,
            keepalive_secs,
            index,
            None,
        );
        Self { tunn }
    }
}

fn sealed(r: TunnResult<'_>) -> Result<Sealed, CryptoError> {
    match r {
        TunnResult::Done => Ok(Sealed::Nothing),
        TunnResult::WriteToNetwork(b) => Ok(Sealed::Payload(b.len())),
        TunnResult::Err(_) => Err(CryptoError::Rejected),
        TunnResult::WriteToTunnelV4(..) | TunnResult::WriteToTunnelV6(..) => {
            Err(CryptoError::Rejected)
        }
    }
}

impl CryptoModule for WgEmbedded {
    fn payload_type(&self) -> PayloadType {
        PayloadType::WIREGUARD
    }

    fn seal(&mut self, frame: &[u8], out: &mut [u8]) -> Result<Sealed, CryptoError> {
        if out.len() < frame.len() + 32 {
            return Err(CryptoError::BufferTooSmall);
        }
        let had_session = self.tunn.time_since_last_handshake().is_some();
        match sealed(self.tunn.encapsulate(frame, out))? {
            // Without a session, boringtun queues the frame and returns a
            // handshake initiation instead.
            Sealed::Payload(n) if !had_session => Ok(Sealed::Handshake(n)),
            other => Ok(other),
        }
    }

    fn open(&mut self, payload: &[u8], out: &mut [u8]) -> Result<Opened, CryptoError> {
        if payload.is_empty() {
            return Ok(Opened::Nothing);
        }
        match self.tunn.decapsulate(None, payload, out) {
            TunnResult::Done => Ok(Opened::Nothing),
            TunnResult::WriteToNetwork(b) => Ok(Opened::Reply(b.len())),
            TunnResult::WriteToTunnelV4(b, _) | TunnResult::WriteToTunnelV6(b, _) => {
                Ok(Opened::Frame(b.len()))
            }
            TunnResult::Err(_) => Err(CryptoError::Rejected),
        }
    }

    fn drain(&mut self, out: &mut [u8]) -> Result<Sealed, CryptoError> {
        // boringtun releases queued packets when decapsulate gets an empty datagram.
        sealed(self.tunn.decapsulate(None, &[], out))
    }

    fn tick(&mut self, out: &mut [u8]) -> Result<Sealed, CryptoError> {
        sealed(self.tunn.update_timers(out))
    }
}
