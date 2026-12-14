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

/// Stream AEAD keys of a session, oriented for one side (ADR 0010).
#[derive(Clone, PartialEq, Eq)]
pub struct StreamKeys {
    pub seal: [u8; 32],
    pub open: [u8; 32],
}

impl core::fmt::Debug for StreamKeys {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("StreamKeys(..)")
    }
}

/// Keys of one direction of a session.
pub(crate) struct DirectionKeys {
    /// Header MAC key (ADR 0002).
    pub(crate) mac: MacKey,
    /// Key of the stream payload AEAD (ADR 0010).
    pub(crate) stream: [u8; 32],
}

/// Keys of both directions from the Noise split: the transport keys of the
/// finished handshake, secret to the two sides. Never from the handshake
/// hash, which an observer of the handshake can compute: it hashes only
/// public keys and ciphertexts.
pub(crate) fn session_keys(split: &([u8; 32], [u8; 32])) -> (DirectionKeys, DirectionKeys) {
    let derive = |key: &[u8; 32], label: &[u8]| {
        let mut mac = <Blake2sMac256 as KeyInit>::new_from_slice(key)
            .unwrap_or_else(|_| <Blake2sMac256 as KeyInit>::new(&Default::default()));
        mac.update(label);
        let out: [u8; 32] = mac.finalize().into_bytes().into();
        out
    };
    let direction = |key: &[u8; 32]| DirectionKeys {
        mac: truncate(&derive(key, b"tresse v1 header mac")),
        stream: derive(key, b"tresse v1 stream aead"),
    };
    // The split gives the initiator-to-responder key first.
    (direction(&split.0), direction(&split.1))
}

/// Fill an array from the operating system's entropy (seeds, temporary ids,
/// flow-label keys). `None` if the system has none to give.
pub fn random<const N: usize>() -> Option<[u8; N]> {
    use snow::resolvers::CryptoResolver;
    let mut rng = snow::resolvers::DefaultResolver.resolve_rng()?;
    let mut out = [0u8; N];
    rng.try_fill_bytes(&mut out).ok()?;
    Some(out)
}

/// Lower-case hexadecimal of a key, for configuration files and logs.
pub fn to_hex(bytes: &[u8; 32]) -> String {
    use core::fmt::Write;
    let mut s = String::with_capacity(64);
    for b in bytes {
        let _ = write!(s, "{b:02x}");
    }
    s
}

/// Parse 64 hexadecimal digits.
pub fn from_hex(s: &str) -> Option<[u8; 32]> {
    let s = s.trim().as_bytes();
    if s.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, o) in out.iter_mut().enumerate() {
        let pair = core::str::from_utf8(s.get(2 * i..2 * i + 2)?).ok()?;
        *o = u8::from_str_radix(pair, 16).ok()?;
    }
    Some(out)
}

impl StaticKeypair {
    /// Rebuild a key pair from its private key.
    pub fn from_private(private: [u8; 32]) -> Self {
        let public =
            boringtun::x25519::PublicKey::from(&boringtun::x25519::StaticSecret::from(private));
        Self {
            private,
            public: public.to_bytes(),
        }
    }
}
