//! Device keys and key derivations (ADR 0002).

use blake2::digest::{KeyInit, Mac};
use blake2::{Blake2s256, Blake2sMac256, Digest};
use tresse_proto::mac::MacKey;

/// A static X25519 key pair: the identity of a device or a PoP.
#[derive(Clone)]
pub struct StaticKeypair {
    pub private: [u8; 32],
    pub public: [u8; 32],
}

impl core::fmt::Debug for StaticKeypair {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("StaticKeypair")
            .field("public", &self.public)
            .finish_non_exhaustive()
    }
}

impl StaticKeypair {
    /// Generate a key pair from the operating system's entropy.
    pub fn generate() -> Result<Self, snow::Error> {
        let builder = snow::Builder::new(crate::handshake::PATTERN.parse()?);
        let kp = builder.generate_keypair()?;
        let mut private = [0u8; 32];
        let mut public = [0u8; 32];
        private.copy_from_slice(&kp.private);
        public.copy_from_slice(&kp.public);
        Ok(Self { private, public })
    }
}

fn truncate(bytes: &[u8]) -> MacKey {
    let mut k = [0u8; 16];
    k.copy_from_slice(&bytes[..16]);
    MacKey(k)
}

/// Header MAC key for handshake packets, before session keys exist: derived
/// from the PoP's static public key, as WireGuard's `mac1`. Someone who does
/// not know the PoP's key cannot make it spend work.
pub fn handshake_mac_key(pop_public: &[u8; 32]) -> MacKey {
    let mut h = Blake2s256::new();
    h.update(b"tresse v1 handshake mac");
    h.update(pop_public);
    truncate(&h.finalize())
}

/// One header MAC key per direction, from the Noise handshake hash.
pub(crate) fn session_mac_keys(handshake_hash: &[u8]) -> (MacKey, MacKey) {
    let derive = |label: &[u8]| {
        // A 32-byte handshake hash is a valid BLAKE2s key.
        let mut mac = <Blake2sMac256 as KeyInit>::new_from_slice(handshake_hash)
            .unwrap_or_else(|_| <Blake2sMac256 as KeyInit>::new(&Default::default()));
        mac.update(label);
        truncate(&mac.finalize().into_bytes())
    };
    (
        derive(b"tresse v1 initiator to responder"),
        derive(b"tresse v1 responder to initiator"),
    )
}
