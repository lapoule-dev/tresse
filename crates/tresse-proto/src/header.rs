//! Full and compact packet headers (BRIEF section 5).
//!
//! Full header, 32 bytes, big-endian, in clear, authenticated by `header_mac`:
//!
//! ```text
//!  0        1        2        3
//! +--------+--------+--------+--------+
//! | ver/knd| flags  | path_id| class  |
//! +--------+--------+--------+--------+
//! |            session_id             |
//! |            path_seq               |
//! |            global_seq             |
//! |            ts_tx (µs)             |
//! +--------+--------+--------+--------+
//! |   flow_label    |  frag  | ptype  |
//! +--------+--------+--------+--------+
//! |            header_mac (64)        |
//! +-----------------------------------+
//! ```
//!
//! Compact header, 24 bytes, data packets only:
//!
//! ```text
//! | ver/knd| flags  | path_id| cls|pt |
//! |            session_id             |
//! |   path_seq16    |  global_seq16   |
//! |   ts_tx16       |   flow_label    |
//! |            header_mac (64)        |
//! ```
//!
//! `ts_tx16` counts units of 128 µs; the 16-bit fields are expanded against
//! the receiver's latest values (see [`crate::seq::expand`]). The compact form
//! carries no fragment byte: compact packets are never fragmented.

use crate::codec::{Reader, Writer};
use crate::{COMPACT_HEADER_LEN, Error, HEADER_LEN, Result, VERSION, seq};

/// Packet kind, in the low nibble of the first byte.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum PacketKind {
    /// Data packet with the full header.
    Data = 0,
    /// Control packet (full header, payload is a sequence of frames).
    Control = 1,
    /// Data packet with the compact header.
    Compact = 2,
    /// Local-hop envelope wrapping a whole tresse packet.
    Hop = 3,
}

impl PacketKind {
    fn from_nibble(n: u8) -> Result<Self> {
        match n {
            0 => Ok(Self::Data),
            1 => Ok(Self::Control),
            2 => Ok(Self::Compact),
            3 => Ok(Self::Hop),
            other => Err(Error::BadKind(other)),
        }
    }
}

/// Encode the first byte from the version and kind.
pub(crate) fn first_byte(kind: PacketKind) -> u8 {
    (VERSION << 4) | kind as u8
}

/// Read the first byte of a datagram: check the version and return the kind.
/// This is the demultiplexing step before any other parsing.
pub fn peek_kind(buf: &[u8]) -> Result<PacketKind> {
    let b = *buf.first().ok_or(Error::Truncated)?;
    let version = b >> 4;
    if version != VERSION {
        return Err(Error::BadVersion(version));
    }
    PacketKind::from_nibble(b & 0x0F)
}

/// Path id of a data, control or compact packet, read before its MAC is
/// checked: the header key depends on the path (ADR 0015). Nothing else
/// may be trusted before the check.
pub fn peek_path_id(buf: &[u8]) -> Result<u8> {
    match peek_kind(buf)? {
        PacketKind::Hop => Err(Error::InvalidField("path_id")),
        _ => buf.get(2).copied().ok_or(Error::Truncated),
    }
}

/// Traffic class. Classification happens before encryption; its result
/// travels in clear (BRIEF section 3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[repr(u8)]
pub enum Class {
    /// Control frames: always duplicated.
    Ctrl = 0,
    /// Interactive: duplicated on the two best uncorrelated paths, no buffer.
    Rt = 1,
    /// Bulk: flowlets, one path at a time.
    Bulk = 2,
    /// Per-packet striping of one flow.
    Stripe = 3,
}

impl TryFrom<u8> for Class {
    type Error = Error;
    fn try_from(v: u8) -> Result<Self> {
        match v {
            0 => Ok(Self::Ctrl),
            1 => Ok(Self::Rt),
            2 => Ok(Self::Bulk),
            3 => Ok(Self::Stripe),
            other => Err(Error::BadClass(other)),
        }
    }
}

/// Session id of a data, control or compact packet, read **before**
/// authentication: only to find which session's key verifies the MAC.
pub fn peek_session_id(buf: &[u8]) -> Result<u32> {
    match peek_kind(buf)? {
        PacketKind::Data | PacketKind::Control | PacketKind::Compact => {
            let mut r = Reader::new(buf);
            r.u32()?;
            r.u32()
        }
        other => Err(Error::BadKind(other as u8)),
    }
}

/// Header flags. Unknown bits are carried and authenticated, and ignored.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Flags(pub u8);

impl Flags {
    /// The payload is already protected by another tresse node (BRIEF 4d):
    /// do not duplicate it again.
    pub const ALREADY_PROTECTED: u8 = 0x01;
    /// This packet is a duplicate copy sent on a second path.
    pub const DUPLICATE: u8 = 0x02;
    /// Padding probe (path MTU discovery); the payload carries no data.
    pub const PROBE: u8 = 0x04;
    /// Key phase of the header MAC key (ADR 0002): flips at each rekey, so
    /// the receiver knows which key to try without losing packets.
    pub const KEY_PHASE: u8 = 0x08;

    /// Whether every bit of `mask` is set.
    pub fn contains(self, mask: u8) -> bool {
        self.0 & mask == mask
    }

    /// Return a copy with the bits of `mask` set.
    #[must_use]
    pub fn with(self, mask: u8) -> Self {
        Self(self.0 | mask)
    }
}

/// Fragment byte: bit 7 = more fragments follow; bits 0–6 = fragment index.
/// `Frag(0)` means "not fragmented".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Frag(pub u8);

impl Frag {
    /// Not fragmented.
    pub const NONE: Frag = Frag(0);

    /// Build a fragment byte. `index` must be below 128.
    pub fn new(index: u8, more: bool) -> Result<Self> {
        if index >= 0x80 {
            return Err(Error::InvalidField("frag.index"));
        }
        Ok(Frag(index | if more { 0x80 } else { 0 }))
    }

    /// Fragment index.
    pub fn index(self) -> u8 {
        self.0 & 0x7F
    }

    /// More fragments follow.
    pub fn more(self) -> bool {
        self.0 & 0x80 != 0
    }
}

/// Payload type registry (BRIEF section 6). Extensible: unknown values are
/// carried as they are.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct PayloadType(pub u8);

impl PayloadType {
    /// No payload, or control frames.
    pub const NONE: PayloadType = PayloadType(0);
    /// An IPv4 or IPv6 packet, in clear (`null` crypto module).
    pub const IP: PayloadType = PayloadType(1);
    /// A WireGuard datagram (crypto module `wg-embedded` or `wg-external`).
    pub const WIREGUARD: PayloadType = PayloadType(2);
    /// An Ethernet frame (layer 2 profile, out of the MVP).
    pub const ETHERNET: PayloadType = PayloadType(3);
    /// A complete tresse packet of another node (composite path).
    pub const TRESSE: PayloadType = PayloadType(4);
    /// Stream frames sealed by the stream AEAD (ADR 0010).
    pub const STREAM: PayloadType = PayloadType(5);
    /// Stream frames in clear (`null` crypto module).
    pub const STREAM_CLEAR: PayloadType = PayloadType(6);
    /// A relayed UDP datagram sealed by the stream AEAD (ADR 0014).
    pub const DATAGRAM: PayloadType = PayloadType(7);
    /// A relayed UDP datagram in clear (`null` crypto module).
    pub const DATAGRAM_CLEAR: PayloadType = PayloadType(8);
}

/// Full 32-byte header.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Header {
    /// [`PacketKind::Data`] or [`PacketKind::Control`].
    pub kind: PacketKind,
    pub flags: Flags,
    pub path_id: u8,
    pub class: Class,
    pub session_id: u32,
    /// Per path: loss detection and anti-replay.
    pub path_seq: u32,
    /// Per session: deduplication and reordering.
    pub global_seq: u32,
    /// Transmit timestamp in microseconds, sender's clock, wrapping.
    pub ts_tx_us: u32,
    /// 16-bit hash of the inner flow.
    pub flow_label: u16,
    pub frag: Frag,
    pub payload_type: PayloadType,
    /// Keyed MAC over bytes 0..24. Set by [`crate::mac::seal`].
    pub mac: u64,
}

impl Header {
    /// Offset of the MAC field.
    pub const MAC_OFFSET: usize = 24;

    /// Encode into the first [`HEADER_LEN`] bytes of `buf`.
    pub fn encode(&self, buf: &mut [u8]) -> Result<usize> {
        if !matches!(self.kind, PacketKind::Data | PacketKind::Control) {
            return Err(Error::BadKind(self.kind as u8));
        }
        let mut w = Writer::new(buf);
        w.u8(first_byte(self.kind))?;
        w.u8(self.flags.0)?;
        w.u8(self.path_id)?;
        w.u8(self.class as u8)?;
        w.u32(self.session_id)?;
        w.u32(self.path_seq)?;
        w.u32(self.global_seq)?;
        w.u32(self.ts_tx_us)?;
        w.u16(self.flow_label)?;
        w.u8(self.frag.0)?;
        w.u8(self.payload_type.0)?;
        w.u64(self.mac)?;
        Ok(w.written())
    }

    /// Decode a full header; return it and the payload that follows.
    pub fn decode(buf: &[u8]) -> Result<(Self, &[u8])> {
        let kind = peek_kind(buf)?;
        if !matches!(kind, PacketKind::Data | PacketKind::Control) {
            return Err(Error::BadKind(kind as u8));
        }
        let mut r = Reader::new(buf);
        r.u8()?;
        let flags = Flags(r.u8()?);
        let path_id = r.u8()?;
        let class = Class::try_from(r.u8()?)?;
        let header = Header {
            kind,
            flags,
            path_id,
            class,
            session_id: r.u32()?,
            path_seq: r.u32()?,
            global_seq: r.u32()?,
            ts_tx_us: r.u32()?,
            flow_label: r.u16()?,
            frag: Frag(r.u8()?),
            payload_type: PayloadType(r.u8()?),
            mac: r.u64()?,
        };
        Ok((header, r.rest()))
    }
}

/// Compact 24-byte header for small interactive data packets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CompactHeader {
    pub flags: Flags,
    pub path_id: u8,
    pub class: Class,
    /// Payload type, limited to 0..=15 in the compact form.
    pub payload_type: PayloadType,
    pub session_id: u32,
    pub path_seq16: u16,
    pub global_seq16: u16,
    /// Transmit timestamp in units of 128 µs, low 16 bits.
    pub ts_tx16: u16,
    pub flow_label: u16,
    /// Keyed MAC over bytes 0..16.
    pub mac: u64,
}

impl CompactHeader {
    /// Offset of the MAC field.
    pub const MAC_OFFSET: usize = 16;
    /// Timestamp unit of the compact form, as a shift of microseconds.
    pub const TS_SHIFT: u32 = 7;

    /// Build the compact form of a full data header, if it fits: data kind,
    /// not fragmented, payload type below 16.
    pub fn from_header(h: &Header) -> Option<Self> {
        if h.kind != PacketKind::Data || h.frag != Frag::NONE || h.payload_type.0 > 0x0F {
            return None;
        }
        Some(Self {
            flags: h.flags,
            path_id: h.path_id,
            class: h.class,
            payload_type: h.payload_type,
            session_id: h.session_id,
            path_seq16: h.path_seq as u16,
            global_seq16: h.global_seq as u16,
            ts_tx16: (h.ts_tx_us >> Self::TS_SHIFT) as u16,
            flow_label: h.flow_label,
            mac: 0,
        })
    }

    /// Rebuild the full header against the receiver's references: the latest
    /// `path_seq` seen on this path, the latest `global_seq` seen in the
    /// session, and the latest sender timestamp seen. The timestamp loses its
    /// 7 low bits. The MAC is copied as is (it covers the compact bytes).
    pub fn expand(&self, path_seq_ref: u32, global_seq_ref: u32, ts_ref_us: u32) -> Header {
        let ts_units = seq::expand(ts_ref_us >> Self::TS_SHIFT, u32::from(self.ts_tx16), 16);
        Header {
            kind: PacketKind::Data,
            flags: self.flags,
            path_id: self.path_id,
            class: self.class,
            session_id: self.session_id,
            path_seq: seq::expand(path_seq_ref, u32::from(self.path_seq16), 16),
            global_seq: seq::expand(global_seq_ref, u32::from(self.global_seq16), 16),
            ts_tx_us: ts_units << Self::TS_SHIFT,
            flow_label: self.flow_label,
            frag: Frag::NONE,
            payload_type: self.payload_type,
            mac: self.mac,
        }
    }

    /// Encode into the first [`COMPACT_HEADER_LEN`] bytes of `buf`.
    pub fn encode(&self, buf: &mut [u8]) -> Result<usize> {
        if self.payload_type.0 > 0x0F {
            return Err(Error::InvalidField("compact.payload_type"));
        }
        let mut w = Writer::new(buf);
        w.u8(first_byte(PacketKind::Compact))?;
        w.u8(self.flags.0)?;
        w.u8(self.path_id)?;
        w.u8(((self.class as u8) << 4) | self.payload_type.0)?;
        w.u32(self.session_id)?;
        w.u16(self.path_seq16)?;
        w.u16(self.global_seq16)?;
        w.u16(self.ts_tx16)?;
        w.u16(self.flow_label)?;
        w.u64(self.mac)?;
        debug_assert_eq!(w.written(), COMPACT_HEADER_LEN);
        Ok(w.written())
    }

    /// Decode a compact header; return it and the payload that follows.
    pub fn decode(buf: &[u8]) -> Result<(Self, &[u8])> {
        let kind = peek_kind(buf)?;
        if kind != PacketKind::Compact {
            return Err(Error::BadKind(kind as u8));
        }
        let mut r = Reader::new(buf);
        r.u8()?;
        let flags = Flags(r.u8()?);
        let path_id = r.u8()?;
        let cls_pt = r.u8()?;
        let header = CompactHeader {
            flags,
            path_id,
            class: Class::try_from(cls_pt >> 4)?,
            payload_type: PayloadType(cls_pt & 0x0F),
            session_id: r.u32()?,
            path_seq16: r.u16()?,
            global_seq16: r.u16()?,
            ts_tx16: r.u16()?,
            flow_label: r.u16()?,
            mac: r.u64()?,
        };
        Ok((header, r.rest()))
    }
}

const _: () = assert!(HEADER_LEN == 32 && COMPACT_HEADER_LEN == 24);
