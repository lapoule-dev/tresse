//! Local-hop envelope (BRIEF section 4d, "Transit and mesh").
//!
//! On a local link between two nodes of a pool, a whole tresse packet is
//! wrapped in this envelope. A relay or transit node reads only the envelope,
//! checks it with the hop key derived from the lending token, and forwards
//! the inner packet without being able to read its payload.
//!
//! ```text
//!  0        1        2        3
//! | ver/knd|  hops  |   hop_flags     |
//! |           route_label             |  0 = direct to the exit relay
//! |            token_id               |
//! |            hop_seq                |  anti-replay on this hop
//! |            hop_mac (64)           |  over bytes 0..16 and the inner packet
//! ```

use crate::codec::{Reader, Writer};
use crate::header::{PacketKind, first_byte, peek_kind};
use crate::{Error, HOP_ENVELOPE_LEN, MAX_HOPS, Result};

/// Envelope flags. Unknown bits are carried and authenticated, and ignored.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct HopFlags(pub u16);

impl HopFlags {
    /// Packet travels from the PoP side back towards the source.
    pub const DOWNSTREAM: u16 = 0x0001;
}

/// Local-hop envelope.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct HopEnvelope {
    /// Local hops already travelled, at most [`MAX_HOPS`].
    pub hops: u8,
    pub flags: HopFlags,
    /// Route label set up by `ROUTE_SETUP`; 0 for a direct hop.
    pub route_label: u32,
    /// Identifier of the lending token that authorises this hop.
    pub token_id: u32,
    /// Per-hop sequence number, for anti-replay on the local link.
    pub hop_seq: u32,
    /// Keyed MAC with the hop key. Set by [`crate::mac::seal`].
    pub mac: u64,
}

impl HopEnvelope {
    /// Offset of the MAC field.
    pub const MAC_OFFSET: usize = 16;

    /// Encode into the first [`HOP_ENVELOPE_LEN`] bytes of `buf`.
    pub fn encode(&self, buf: &mut [u8]) -> Result<usize> {
        if usize::from(self.hops) > MAX_HOPS {
            return Err(Error::InvalidField("hop.hops"));
        }
        let mut w = Writer::new(buf);
        w.u8(first_byte(PacketKind::Hop))?;
        w.u8(self.hops)?;
        w.u16(self.flags.0)?;
        w.u32(self.route_label)?;
        w.u32(self.token_id)?;
        w.u32(self.hop_seq)?;
        w.u64(self.mac)?;
        debug_assert_eq!(w.written(), HOP_ENVELOPE_LEN);
        Ok(w.written())
    }

    /// Decode an envelope; return it and the inner packet.
    pub fn decode(buf: &[u8]) -> Result<(Self, &[u8])> {
        let kind = peek_kind(buf)?;
        if kind != PacketKind::Hop {
            return Err(Error::BadKind(kind as u8));
        }
        let mut r = Reader::new(buf);
        r.u8()?;
        let hops = r.u8()?;
        if usize::from(hops) > MAX_HOPS {
            return Err(Error::InvalidField("hop.hops"));
        }
        let env = HopEnvelope {
            hops,
            flags: HopFlags(r.u16()?),
            route_label: r.u32()?,
            token_id: r.u32()?,
            hop_seq: r.u32()?,
            mac: r.u64()?,
        };
        let inner = r.rest();
        // The inner packet must itself be a tresse packet, and never another envelope.
        match peek_kind(inner)? {
            PacketKind::Hop => Err(Error::BadKind(PacketKind::Hop as u8)),
            _ => Ok((env, inner)),
        }
    }
}
