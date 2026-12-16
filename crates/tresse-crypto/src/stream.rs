//! Protection of stream payloads (ADR 0010): ChaCha20-Poly1305 under keys
//! from the session handshake, one per direction.
//!
//! Wire format of a sealed payload: `counter (8, big endian) ‖ ciphertext ‖
//! tag (16)`. The nonce is four zero bytes then the counter; the counter
//! never repeats under one key. A payload sent twice (duplicated on two
//! paths) is the same bytes, so duplication reuses no nonce.
//!
//! The cipher is `ring`'s: assembly on every target we ship (NEON on
//! aarch64, AVX2 on x86-64), the same code WireGuard's packets go through
//! in `boringtun` (ADR 0030).
//!
//! No replay window here: the session rejects a replayed datagram first
//! (per-path anti-replay under the header MAC), and the stream layer
//! ignores bytes it already has.

use ring::aead::{Aad, CHACHA20_POLY1305, LessSafeKey, Nonce, UnboundKey};
use tresse_proto::PayloadType;

use crate::{CryptoError, StreamKeys};

/// Bytes a sealed payload adds to its frames.
pub const STREAM_OVERHEAD: usize = 8 + 16;

const AAD: &[u8] = b"tresse v1 stream";
/// Relayed datagrams share the key and counter, never the associated data:
/// a stream payload cannot be passed off as a datagram, nor the reverse.
const AAD_DATAGRAM: &[u8] = b"tresse v1 datagram";

/// Seals and opens stream payloads, or passes them in clear.
// One per session, used for every payload: the keys stay inline rather
// than behind a pointer.
#[allow(clippy::large_enum_variant)]
pub enum StreamCipher {
    Sealed {
        seal: LessSafeKey,
        open: LessSafeKey,
        counter: u64,
    },
    /// No protection (`null` crypto module): bench and trusted networks.
    Clear,
    /// The cipher would not take the keys: nothing passes, in or out.
    Refusing,
}

impl core::fmt::Debug for StreamCipher {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Sealed { counter, .. } => write!(f, "StreamCipher::Sealed(counter {counter})"),
            Self::Clear => f.write_str("StreamCipher::Clear"),
            Self::Refusing => f.write_str("StreamCipher::Refusing"),
        }
    }
}

fn nonce(counter: u64) -> Nonce {
    let mut n = [0u8; 12];
    n[4..].copy_from_slice(&counter.to_be_bytes());
    Nonce::assume_unique_for_key(n)
}

fn key(bytes: &[u8; 32]) -> Option<LessSafeKey> {
    UnboundKey::new(&CHACHA20_POLY1305, bytes)
        .ok()
        .map(LessSafeKey::new)
}

impl StreamCipher {
    pub fn new(keys: &StreamKeys) -> Self {
        // A 32-byte key is the only length the cipher takes: this cannot
        // fail, and if it did the session must not run in clear. The
        // caller refuses what `payload_type` says it did not ask for.
        match (key(&keys.seal), key(&keys.open)) {
            (Some(seal), Some(open)) => Self::Sealed {
                seal,
                open,
                counter: 0,
            },
            _ => Self::Refusing,
        }
    }

    /// Payload type of what [`StreamCipher::seal`] produces.
    pub fn payload_type(&self) -> PayloadType {
        match self {
            Self::Sealed { .. } | Self::Refusing => PayloadType::STREAM,
            Self::Clear => PayloadType::STREAM_CLEAR,
        }
    }

    /// Bytes added to each payload.
    pub fn overhead(&self) -> usize {
        match self {
            Self::Sealed { .. } | Self::Refusing => STREAM_OVERHEAD,
            Self::Clear => 0,
        }
    }

    /// Payload type of what [`StreamCipher::seal_datagram`] produces.
    pub fn datagram_payload_type(&self) -> PayloadType {
        match self {
            Self::Sealed { .. } | Self::Refusing => PayloadType::DATAGRAM,
            Self::Clear => PayloadType::DATAGRAM_CLEAR,
        }
    }

    /// Protect `frames` into `out`; returns the payload length.
    pub fn seal(&mut self, frames: &[u8], out: &mut [u8]) -> Result<usize, CryptoError> {
        self.seal_with(AAD, frames, out)
    }

    /// Protect one relayed datagram (ADR 0014).
    pub fn seal_datagram(&mut self, frame: &[u8], out: &mut [u8]) -> Result<usize, CryptoError> {
        self.seal_with(AAD_DATAGRAM, frame, out)
    }

    /// Open a relayed datagram of type `ty`.
    pub fn open_datagram(
        &self,
        ty: PayloadType,
        payload: &[u8],
        out: &mut [u8],
    ) -> Result<usize, CryptoError> {
        if ty != self.datagram_payload_type() {
            return Err(CryptoError::Rejected);
        }
        self.open_with(AAD_DATAGRAM, payload, out)
    }

    fn seal_with(
        &mut self,
        aad: &[u8],
        frames: &[u8],
        out: &mut [u8],
    ) -> Result<usize, CryptoError> {
        let len = frames.len() + self.overhead();
        let out = out.get_mut(..len).ok_or(CryptoError::BufferTooSmall)?;
        match self {
            Self::Clear => {
                out.copy_from_slice(frames);
                Ok(len)
            }
            Self::Sealed { seal, counter, .. } => {
                // 2^64 payloads under one key cannot happen; refuse rather
                // than wrap.
                let c = *counter;
                *counter = c.checked_add(1).ok_or(CryptoError::Rejected)?;
                let (head, rest) = out.split_at_mut(8);
                head.copy_from_slice(&c.to_be_bytes());
                let (body, tag_out) = rest.split_at_mut(frames.len());
                body.copy_from_slice(frames);
                let tag = seal
                    .seal_in_place_separate_tag(nonce(c), Aad::from(aad), body)
                    .map_err(|_| CryptoError::Rejected)?;
                tag_out.copy_from_slice(tag.as_ref());
                Ok(len)
            }
            Self::Refusing => Err(CryptoError::Rejected),
        }
    }

    /// Open `payload` of type `ty` into `out`; returns the frames' length.
    /// Anything that fails authentication, or of the wrong type, is
    /// rejected: drop it silently.
    pub fn open(
        &self,
        ty: PayloadType,
        payload: &[u8],
        out: &mut [u8],
    ) -> Result<usize, CryptoError> {
        if ty != self.payload_type() {
            return Err(CryptoError::Rejected);
        }
        self.open_with(AAD, payload, out)
    }

    fn open_with(&self, aad: &[u8], payload: &[u8], out: &mut [u8]) -> Result<usize, CryptoError> {
        match self {
            Self::Clear => {
                let out = out
                    .get_mut(..payload.len())
                    .ok_or(CryptoError::BufferTooSmall)?;
                out.copy_from_slice(payload);
                Ok(payload.len())
            }
            Self::Sealed { open, .. } => {
                let body_len = payload
                    .len()
                    .checked_sub(STREAM_OVERHEAD)
                    .ok_or(CryptoError::Rejected)?;
                let (head, sealed) = payload.split_at(8);
                let mut c = [0u8; 8];
                c.copy_from_slice(head);
                // The cipher opens in place, tag included: `out` takes the
                // ciphertext and its tag, and gives back the frames.
                let out = out
                    .get_mut(..sealed.len())
                    .ok_or(CryptoError::BufferTooSmall)?;
                out.copy_from_slice(sealed);
                open.open_in_place(nonce(u64::from_be_bytes(c)), Aad::from(aad), out)
                    .map_err(|_| CryptoError::Rejected)?;
                Ok(body_len)
            }
            Self::Refusing => Err(CryptoError::Rejected),
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn pair() -> (StreamCipher, StreamCipher) {
        let a = StreamKeys {
            seal: [1; 32],
            open: [2; 32],
        };
        let b = StreamKeys {
            seal: [2; 32],
            open: [1; 32],
        };
        (StreamCipher::new(&a), StreamCipher::new(&b))
    }

    #[test]
    fn round_trip_and_fresh_nonces() {
        let (mut a, b) = pair();
        let mut p1 = [0u8; 64];
        let mut p2 = [0u8; 64];
        let n1 = a.seal(b"frames", &mut p1).unwrap();
        let n2 = a.seal(b"frames", &mut p2).unwrap();
        assert_eq!(n1, 6 + STREAM_OVERHEAD);
        assert_ne!(p1[..n1], p2[..n2], "same frames, different nonce");
        let mut out = [0u8; 64];
        let n = b.open(PayloadType::STREAM, &p1[..n1], &mut out).unwrap();
        assert_eq!(&out[..n], b"frames");
    }

    #[test]
    fn tampering_wrong_key_or_type_is_rejected() {
        let (mut a, b) = pair();
        let mut p = [0u8; 64];
        let n = a.seal(b"frames", &mut p).unwrap();
        let mut out = [0u8; 64];
        for i in 0..n {
            let mut q = p;
            q[i] ^= 1;
            assert_eq!(
                b.open(PayloadType::STREAM, &q[..n], &mut out),
                Err(CryptoError::Rejected)
            );
        }
        // Its own direction's key does not open it.
        assert!(a.open(PayloadType::STREAM, &p[..n], &mut out).is_err());
        assert!(
            b.open(PayloadType::STREAM_CLEAR, &p[..n], &mut out)
                .is_err()
        );
        assert!(b.open(PayloadType::STREAM, &p[..10], &mut out).is_err());
    }

    #[test]
    fn datagrams_and_stream_payloads_cannot_pass_for_each_other() {
        let (mut a, b) = pair();
        let mut p = [0u8; 64];
        let mut out = [0u8; 64];
        let n = a.seal_datagram(b"udp", &mut p).unwrap();
        let m = b
            .open_datagram(PayloadType::DATAGRAM, &p[..n], &mut out)
            .unwrap();
        assert_eq!(&out[..m], b"udp");
        // Relabelled as a stream payload: the associated data differs.
        assert!(b.open(PayloadType::STREAM, &p[..n], &mut out).is_err());
        let n = a.seal(b"frames", &mut p).unwrap();
        assert!(
            b.open_datagram(PayloadType::DATAGRAM, &p[..n], &mut out)
                .is_err()
        );
    }

    #[test]
    fn clear_passes_frames_as_they_are() {
        let mut c = StreamCipher::Clear;
        let mut p = [0u8; 16];
        let n = c.seal(b"abc", &mut p).unwrap();
        let mut out = [0u8; 16];
        let m = c
            .open(PayloadType::STREAM_CLEAR, &p[..n], &mut out)
            .unwrap();
        assert_eq!(&out[..m], b"abc");
        assert!(c.open(PayloadType::STREAM, &p[..n], &mut out).is_err());
    }

    /// The wire format is RFC 8439's, whoever computes it: what `ring`
    /// seals, the RustCrypto implementation opens, and the reverse.
    #[test]
    fn interoperates_with_another_implementation() {
        use chacha20poly1305::aead::{AeadInPlace, KeyInit};
        use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce, Tag};
        let (mut a, b) = pair();
        let reference = ChaCha20Poly1305::new(Key::from_slice(&[1; 32]));
        let frames: Vec<u8> = (0..1337u32).map(|i| i as u8).collect();
        let mut sealed = vec![0u8; frames.len() + STREAM_OVERHEAD];
        for counter in 0..3u64 {
            let n = a.seal(&frames, &mut sealed).unwrap();
            assert_eq!(sealed[..8], counter.to_be_bytes());
            let mut nonce = [0u8; 12];
            nonce[4..].copy_from_slice(&counter.to_be_bytes());
            let (body, tag) = sealed[8..n].split_at(frames.len());
            let mut clear = body.to_vec();
            reference
                .decrypt_in_place_detached(
                    Nonce::from_slice(&nonce),
                    AAD,
                    &mut clear,
                    Tag::from_slice(tag),
                )
                .unwrap();
            assert_eq!(clear, frames);
            // And back: sealed by the reference, opened by ours.
            let mut theirs = frames.clone();
            let tag = reference
                .encrypt_in_place_detached(Nonce::from_slice(&nonce), AAD, &mut theirs)
                .unwrap();
            let mut payload = counter.to_be_bytes().to_vec();
            payload.extend_from_slice(&theirs);
            payload.extend_from_slice(&tag);
            let mut out = vec![0u8; payload.len()];
            let m = b.open(PayloadType::STREAM, &payload, &mut out).unwrap();
            assert_eq!(out[..m], frames[..]);
        }
    }
}
