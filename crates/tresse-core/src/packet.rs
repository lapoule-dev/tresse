//! Authentication gate: the only way to obtain an [`Authenticated`] packet is
//! to verify its MAC first, so no state can be updated from an unverified
//! packet (BRIEF section 4, "Safety").

use tresse_proto::mac::{self, MacKey};
use tresse_proto::{Class, CompactHeader, Header, PacketKind, peek_kind};

/// Why a datagram was dropped. Receivers stay silent in every case.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dropped {
    /// Not parseable.
    Malformed(tresse_proto::Error),
    /// MAC mismatch.
    BadMac,
    /// A hop envelope: handled by the node layer, not by a session.
    HopEnvelope,
}

/// Header of an authenticated packet, full or compact.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnyHeader {
    Full(Header),
    Compact(CompactHeader),
}

/// A datagram whose header MAC was verified.
#[derive(Debug, Clone, Copy)]
pub struct Authenticated<'a> {
    header: AnyHeader,
    payload: &'a [u8],
    wire_len: usize,
}

impl<'a> Authenticated<'a> {
    pub fn header(&self) -> &AnyHeader {
        &self.header
    }

    pub fn payload(&self) -> &'a [u8] {
        self.payload
    }

    pub fn wire_len(&self) -> usize {
        self.wire_len
    }

    pub fn path_id(&self) -> u8 {
        match &self.header {
            AnyHeader::Full(h) => h.path_id,
            AnyHeader::Compact(h) => h.path_id,
        }
    }

    pub fn session_id(&self) -> u32 {
        match &self.header {
            AnyHeader::Full(h) => h.session_id,
            AnyHeader::Compact(h) => h.session_id,
        }
    }

    pub fn class(&self) -> Class {
        match &self.header {
            AnyHeader::Full(h) => h.class,
            AnyHeader::Compact(h) => h.class,
        }
    }

    pub fn is_control(&self) -> bool {
        matches!(&self.header, AnyHeader::Full(h) if h.kind == PacketKind::Control)
    }
}

/// Verify the MAC of `bytes`, then decode its header.
pub fn authenticate<'a>(key: &MacKey, bytes: &'a [u8]) -> Result<Authenticated<'a>, Dropped> {
    let kind = peek_kind(bytes).map_err(Dropped::Malformed)?;
    if kind == PacketKind::Hop {
        return Err(Dropped::HopEnvelope);
    }
    if !mac::verify(key, bytes).map_err(Dropped::Malformed)? {
        return Err(Dropped::BadMac);
    }
    let (header, payload) = match kind {
        PacketKind::Compact => {
            let (h, p) = CompactHeader::decode(bytes).map_err(Dropped::Malformed)?;
            (AnyHeader::Compact(h), p)
        }
        _ => {
            let (h, p) = Header::decode(bytes).map_err(Dropped::Malformed)?;
            (AnyHeader::Full(h), p)
        }
    };
    Ok(Authenticated {
        header,
        payload,
        wire_len: bytes.len(),
    })
}
