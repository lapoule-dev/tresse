//! Lightweight header authentication (BRIEF section 3): SipHash-2-4, 64 bits.
//!
//! It is not encryption. For data and control packets it covers the header
//! only, never the payload, which the crypto module protects. For the
//! local-hop envelope it covers the envelope and the whole inner packet, so a
//! relay can check who sent a packet before carrying it on its own link.
//!
//! Each packet kind uses its own domain byte, so a MAC computed for one layout
//! can never validate another.

use core::fmt;
use core::hash::Hasher;

use siphasher::sip::SipHasher24;
use siphasher::sip128::{Hasher128, SipHasher24 as SipHasher128};

use crate::header::{CompactHeader, Header, PacketKind, peek_kind};
use crate::hop::HopEnvelope;
use crate::{COMPACT_HEADER_LEN, Error, HEADER_LEN, HOP_ENVELOPE_LEN, Result};

/// 128-bit MAC key. Header keys come from the session's control channel;
/// hop keys from the lending token (derivation lives in `tresse-crypto` and
/// `tresse-node`).
#[derive(Clone, PartialEq, Eq)]
pub struct MacKey(pub [u8; 16]);

impl fmt::Debug for MacKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("MacKey(..)")
    }
}

/// Header key of one path (ADR 0015): a pseudo-random function of the
/// session's header key, the path id and the generation of that id, so a
/// packet captured under an earlier use of the id fails the check of a
/// later one.
pub fn path_key(session: &MacKey, path_id: u8, generation: u32) -> MacKey {
    let mut h = SipHasher128::new_with_key(&session.0);
    h.write(b"tresse path key");
    h.write_u8(path_id);
    h.write_u32(generation);
    MacKey(h.finish128().as_bytes())
}

fn compute(key: &MacKey, kind: PacketKind, parts: &[&[u8]]) -> u64 {
    let mut h = SipHasher24::new_with_key(&key.0);
    h.write_u8(kind as u8);
    for part in parts {
        h.write(part);
    }
    h.finish()
}

/// Bytes covered by the MAC, the MAC offset, and the kind, for one packet.
fn layout(packet: &[u8]) -> Result<(PacketKind, usize, usize)> {
    let kind = peek_kind(packet)?;
    let (len, off) = match kind {
        PacketKind::Data | PacketKind::Control => (HEADER_LEN, Header::MAC_OFFSET),
        PacketKind::Compact => (COMPACT_HEADER_LEN, CompactHeader::MAC_OFFSET),
        PacketKind::Hop => (HOP_ENVELOPE_LEN, HopEnvelope::MAC_OFFSET),
    };
    if packet.len() < len {
        return Err(Error::Truncated);
    }
    Ok((kind, len, off))
}

fn mac_of(key: &MacKey, packet: &[u8]) -> Result<(u64, usize)> {
    let (kind, len, off) = layout(packet)?;
    let covered = &packet[..off];
    let mac = match kind {
        PacketKind::Hop => compute(key, kind, &[covered, &packet[len..]]),
        _ => compute(key, kind, &[covered]),
    };
    Ok((mac, off))
}

/// Compute the MAC of an encoded packet and write it in place.
pub fn seal(key: &MacKey, packet: &mut [u8]) -> Result<()> {
    let (mac, off) = mac_of(key, packet)?;
    packet[off..off + 8].copy_from_slice(&mac.to_be_bytes());
    Ok(())
}

/// Check the MAC of an encoded packet. Call before any state update.
pub fn verify(key: &MacKey, packet: &[u8]) -> Result<bool> {
    let (mac, off) = mac_of(key, packet)?;
    let mut carried = [0u8; 8];
    carried.copy_from_slice(&packet[off..off + 8]);
    // Fixed-width integer comparison: no data-dependent early exit.
    Ok(u64::from_be_bytes(carried) == mac)
}
