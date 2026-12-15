//! Session establishment between a device and its PoP (ADR 0002): one
//! Noise IK round trip, unmodified (`snow`). The device knows the PoP's static
//! key; the PoP learns and authenticates the device's static key.
//!
//! The messages are opaque bytes; the caller carries them in `HANDSHAKE`
//! control frames, MACed with [`crate::handshake_mac_key`].

use tresse_core::SessionKeys;

use crate::keys::{StaticKeypair, StreamKeys, session_keys};

pub(crate) const PATTERN: &str = "Noise_IK_25519_ChaChaPoly_BLAKE2s";

/// Largest handshake message produced.
pub const HANDSHAKE_MAX: usize = 256;

/// Errors of the handshake.
#[derive(Debug)]
pub enum HandshakeError {
    /// Malformed or unauthenticated message: drop it silently.
    Rejected,
    /// Local misuse or crypto back-end failure.
    Internal(snow::Error),
}

impl From<snow::Error> for HandshakeError {
    fn from(e: snow::Error) -> Self {
        HandshakeError::Internal(e)
    }
}

/// What both sides hold once the handshake is complete.
#[derive(Debug)]
pub struct Established {
    /// Session identifier assigned by the PoP.
    pub session_id: u32,
    /// Header MAC keys, oriented for this side.
    pub keys: SessionKeys,
    /// Stream AEAD keys, oriented for this side.
    pub stream_keys: StreamKeys,
    /// Static public key of the other side (the device's, on the PoP).
    pub peer_static: [u8; 32],
    /// The device's handshake timestamp (microseconds of its wall clock).
    /// The PoP accepts a device's handshake only if this is greater than the
    /// last one it accepted from that device: a replayed first message is
    /// refused, as WireGuard's TAI64N timestamp does.
    pub timestamp: u64,
}

/// Device side.
pub struct Initiator {
    state: snow::HandshakeState,
    timestamp: u64,
}

impl core::fmt::Debug for Initiator {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("Initiator(..)")
    }
}

impl Initiator {
    /// Start a handshake; write the first message into `out` and return its
    /// length. `timestamp` must grow between handshakes of one device
    /// (microseconds of the wall clock).
    pub fn start(
        local: &StaticKeypair,
        pop_public: &[u8; 32],
        timestamp: u64,
        out: &mut [u8],
    ) -> Result<(Self, usize), HandshakeError> {
        let mut state = snow::Builder::new(PATTERN.parse()?)
            .local_private_key(&local.private)?
            .remote_public_key(pop_public)?
            .build_initiator()?;
        let n = state.write_message(&timestamp.to_be_bytes(), out)?;
        Ok((Self { state, timestamp }, n))
    }

    /// Read the PoP's answer and finish.
    pub fn finish(mut self, message: &[u8]) -> Result<Established, HandshakeError> {
        let mut payload = [0u8; HANDSHAKE_MAX];
        let n = self
            .state
            .read_message(message, &mut payload)
            .map_err(|_| HandshakeError::Rejected)?;
        let id: [u8; 4] = payload
            .get(..4)
            .filter(|_| n == 4)
            .and_then(|b| b.try_into().ok())
            .ok_or(HandshakeError::Rejected)?;
        let (i2r, r2i) = session_keys(&self.state.dangerously_get_raw_split());
        let mut peer_static = [0u8; 32];
        if let Some(rs) = self.state.get_remote_static() {
            peer_static.copy_from_slice(rs);
        }
        Ok(Established {
            session_id: u32::from_be_bytes(id),
            keys: SessionKeys {
                tx: i2r.mac,
                rx: r2i.mac,
            },
            stream_keys: StreamKeys {
                seal: i2r.stream,
                open: r2i.stream,
            },
            peer_static,
            timestamp: self.timestamp,
        })
    }
}

/// PoP side: stateless until a first message authenticates.
#[derive(Debug)]
pub struct Responder;

impl Responder {
    /// Answer a first message. `assign` sees the device's static key and
    /// timestamp once they are authenticated, and returns the session id
    /// (so a returning device keeps its id), or `None` to refuse the device
    /// (unknown key, replayed timestamp): then nothing is sent.
    /// Returns the established session and the answer's length in `out`.
    pub fn respond(
        local: &StaticKeypair,
        message: &[u8],
        assign: impl FnOnce(&[u8; 32], u64) -> Option<u32>,
        out: &mut [u8],
    ) -> Result<(Established, usize), HandshakeError> {
        let mut state = snow::Builder::new(PATTERN.parse()?)
            .local_private_key(&local.private)?
            .build_responder()?;
        let mut payload = [0u8; HANDSHAKE_MAX];
        let n = state
            .read_message(message, &mut payload)
            .map_err(|_| HandshakeError::Rejected)?;
        let timestamp = payload
            .get(..8)
            .filter(|_| n == 8)
            .and_then(|b| b.try_into().ok())
            .map(u64::from_be_bytes)
            .ok_or(HandshakeError::Rejected)?;
        let mut peer_static = [0u8; 32];
        peer_static.copy_from_slice(state.get_remote_static().ok_or(HandshakeError::Rejected)?);
        let session_id = assign(&peer_static, timestamp).ok_or(HandshakeError::Rejected)?;
        let n = state.write_message(&session_id.to_be_bytes(), out)?;
        let (i2r, r2i) = session_keys(&state.dangerously_get_raw_split());
        Ok((
            Established {
                session_id,
                keys: SessionKeys {
                    tx: r2i.mac,
                    rx: i2r.mac,
                },
                stream_keys: StreamKeys {
                    seal: r2i.stream,
                    open: i2r.stream,
                },
                peer_static,
                timestamp,
            },
            n,
        ))
    }
}
