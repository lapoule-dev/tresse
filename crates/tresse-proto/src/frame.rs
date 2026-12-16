//! Control frames (BRIEF section 5 and section 4d).
//!
//! The payload of a [`crate::PacketKind::Control`] packet is a sequence of
//! frames, each `type (u8) | length (u16, big-endian) | body`. Because every
//! frame is length-prefixed, a receiver skips frame types it does not know
//! ([`Frame::Unknown`]): the registry can grow without breaking old nodes.
//!
//! Frames borrow from the input buffer; decoding never allocates.

use crate::codec::{Reader, Writer};
use crate::{Error, MAX_HOPS, Result};

/// Frame type registry.
pub mod types {
    pub const PATH_CHALLENGE: u8 = 0x01;
    pub const PATH_RESPONSE: u8 = 0x02;
    pub const PATH_STATUS: u8 = 0x03;
    pub const KEEPALIVE: u8 = 0x04;
    pub const CLOSE: u8 = 0x05;
    /// Reserved: cross-path retransmission request (M2).
    pub const NACK: u8 = 0x06;
    /// Reserved: forward error correction repair symbol (M2).
    pub const FEC_REPAIR: u8 = 0x07;
    /// Reserved: PoP handover (M8).
    pub const POP_HANDOVER: u8 = 0x08;
    /// Close one named path, sent on any path (ADR 0015).
    pub const PATH_ABANDON: u8 = 0x09;
    /// Mark a path available or backup (ADR 0015).
    pub const PATH_PREFERENCE: u8 = 0x0A;
    /// Highest number of paths open at once the sender accepts (ADR 0015).
    pub const PATH_CREDIT: u8 = 0x0B;
    /// Fills a datagram up to a size being tried on its path (ADR 0032).
    pub const MTU_PROBE: u8 = 0x0C;
    /// A probe arrived whole: its number and the datagram's size.
    pub const MTU_ACK: u8 = 0x0D;
    pub const NODE_HELLO: u8 = 0x10;
    pub const HANDSHAKE: u8 = 0x11;
    pub const PATH_PROPERTIES: u8 = 0x12;
    pub const ROUTE_ADVERT: u8 = 0x13;
    pub const ROUTE_SETUP: u8 = 0x14;
    pub const ROUTE_TEARDOWN: u8 = 0x15;
    pub const TOKEN: u8 = 0x16;
    pub const REVOKE: u8 = 0x17;
    pub const RECEIPT: u8 = 0x18;
}

/// `PATH_ABANDON` codes (ADR 0015). A receiver treats an unknown code as
/// [`abandon::NO_ERROR`].
pub mod abandon {
    pub const NO_ERROR: u16 = 0;
    pub const INTERFACE_GONE: u16 = 1;
    pub const CLOSED_BY_USER: u16 = 2;
    pub const TOKEN_ENDED: u16 = 3;
    pub const VALIDATION_FAILED: u16 = 4;
    pub const IDLE: u16 = 5;
}

/// Short node identifier: the first 8 bytes of a hash of the node's public
/// key for one relationship (keys are per relationship, BRIEF 4d).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct NodeId(pub [u8; 8]);

/// A chain of at most [`MAX_HOPS`] nodes, as carried by route frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Chain {
    len: u8,
    ids: [NodeId; MAX_HOPS],
}

impl Chain {
    /// Build a chain from a slice of at most [`MAX_HOPS`] nodes.
    pub fn new(ids: &[NodeId]) -> Result<Self> {
        if ids.len() > MAX_HOPS {
            return Err(Error::InvalidField("chain.len"));
        }
        let mut chain = Chain::default();
        chain.ids[..ids.len()].copy_from_slice(ids);
        chain.len = ids.len() as u8;
        Ok(chain)
    }

    /// The nodes, in order.
    pub fn as_slice(&self) -> &[NodeId] {
        &self.ids[..usize::from(self.len)]
    }

    /// Number of nodes.
    pub fn len(&self) -> usize {
        usize::from(self.len)
    }

    /// No node.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Whether `id` is already in the chain (loop prevention, as in BGP's path attribute).
    pub fn contains(&self, id: NodeId) -> bool {
        self.as_slice().contains(&id)
    }

    /// Return a new chain with `id` prepended, or an error past the ceiling.
    pub fn prepend(&self, id: NodeId) -> Result<Self> {
        if self.len() >= MAX_HOPS {
            return Err(Error::InvalidField("chain.len"));
        }
        let mut chain = Chain::default();
        chain.ids[0] = id;
        chain.ids[1..=self.len()].copy_from_slice(self.as_slice());
        chain.len = self.len + 1;
        Ok(chain)
    }

    fn encoded_len(&self) -> usize {
        1 + 8 * self.len()
    }

    fn write(&self, w: &mut Writer<'_>) -> Result<()> {
        w.u8(self.len)?;
        for id in self.as_slice() {
            w.put(&id.0)?;
        }
        Ok(())
    }

    fn read(r: &mut Reader<'_>) -> Result<Self> {
        let len = usize::from(r.u8()?);
        if len > MAX_HOPS {
            return Err(Error::InvalidField("chain.len"));
        }
        let mut ids = [NodeId::default(); MAX_HOPS];
        for id in ids.iter_mut().take(len) {
            *id = NodeId(r.array()?);
        }
        Chain::new(&ids[..len])
    }
}

/// Maximum number of acknowledgement ranges in one `PATH_STATUS`, besides the first.
pub const MAX_ACK_RANGES: usize = 16;

/// One acknowledgement range below the previous one, encoded as in QUIC:
/// the range's largest number is `previous_smallest - gap - 2`, and it
/// covers `len + 1` numbers going down.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct AckRange {
    pub gap: u32,
    pub len: u32,
}

/// Received packet numbers of one path, as descending ranges: the first
/// range ends at `largest` and covers `first_range + 1` numbers; each further
/// range lies below the previous one. All arithmetic wraps (serial numbers).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct AckRanges {
    pub largest: u32,
    pub first_range: u32,
    count: u8,
    more: [AckRange; MAX_ACK_RANGES],
}

impl AckRanges {
    /// Ranges with only the first one.
    pub fn new(largest: u32, first_range: u32) -> Self {
        Self {
            largest,
            first_range,
            ..Self::default()
        }
    }

    /// Append a range below the last one. Fails past [`MAX_ACK_RANGES`].
    pub fn push(&mut self, range: AckRange) -> Result<()> {
        let slot = self
            .more
            .get_mut(usize::from(self.count))
            .ok_or(Error::InvalidField("ack.ranges"))?;
        *slot = range;
        self.count += 1;
        Ok(())
    }

    /// Ranges after the first.
    pub fn more(&self) -> &[AckRange] {
        &self.more[..usize::from(self.count)]
    }

    /// Inclusive `(smallest, largest)` pairs, from the highest range down.
    pub fn iter(&self) -> impl Iterator<Item = (u32, u32)> + '_ {
        let first = (self.largest.wrapping_sub(self.first_range), self.largest);
        let mut low = first.0;
        core::iter::once(first).chain(self.more().iter().map(move |r| {
            let hi = low.wrapping_sub(r.gap).wrapping_sub(2);
            let lo = hi.wrapping_sub(r.len);
            low = lo;
            (lo, hi)
        }))
    }

    /// Smallest number covered by the reported span.
    pub fn smallest(&self) -> u32 {
        self.iter().last().map_or(self.largest, |(lo, _)| lo)
    }

    /// Whether `n` is acknowledged by these ranges.
    pub fn contains(&self, n: u32) -> bool {
        use crate::seq::diff;
        self.iter()
            .any(|(lo, hi)| diff(n, lo) >= 0 && diff(hi, n) >= 0)
    }

    fn encoded_len(&self) -> usize {
        4 + 4 + 1 + 8 * usize::from(self.count)
    }
}

/// Per-path state feedback. Sent every 10–20 ms while traffic flows on the
/// path, slower when idle, and at once on every observed gap. It may travel
/// on any path of the session: `path_id` names the path it describes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct PathStatus {
    pub path_id: u8,
    /// Received `path_seq` numbers.
    pub acks: AckRanges,
    /// Packets received on this path since it opened (wrapping).
    pub received: u32,
    /// `ts_tx_us` of the packet that carried `acks.largest`, echoed for RTT.
    pub echo_ts_us: u32,
    /// Time between receiving that packet and sending this frame.
    pub echo_delay_us: u32,
    /// Delivery rate measured by the receiver.
    pub delivery_rate_kbps: u32,
    /// One-way delay variation relative to the path's minimum.
    pub relative_delay_us: i32,
}

impl PathStatus {
    fn encoded_len(&self) -> usize {
        1 + self.acks.encoded_len() + 4 + 4 + 4 + 4 + 4
    }
}

/// Announcement of a node on a local link. Never trusted before mutual
/// authentication ([`Frame::Handshake`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct NodeHello {
    pub node_id: NodeId,
    /// Rotating identifier derived from a token, so that only its two
    /// holders recognise each other.
    pub rotating_id: [u8; 16],
    pub capabilities: u16,
    /// Mobile network (MCC × 1000 + MNC), 0 if unknown or none.
    pub carrier: u32,
}

impl NodeHello {
    const LEN: usize = 8 + 16 + 2 + 4;
    /// Can relay to its own cellular link.
    pub const CAP_RELAY: u16 = 0x0001;
    /// Can forward in transit for the mesh.
    pub const CAP_TRANSIT: u16 = 0x0002;
    /// Running on mains power.
    pub const CAP_MAINS: u16 = 0x0004;
}

/// Advertised properties of a path offered by a peer (BRIEF 4d).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct PathProperties {
    pub path_id: u8,
    pub flags: u8,
    pub carrier: u32,
    /// Local hops to the exit.
    pub hops: u8,
    pub capacity_kbps: u32,
    pub delay_us: u32,
    pub loss_ppm: u32,
    /// Bytes left on the token; `u64::MAX` for unlimited.
    pub remaining_volume: u64,
    /// Seconds left on the token; `u32::MAX` for unlimited.
    pub remaining_secs: u32,
    /// Transit load of the weakest link, 0–255.
    pub transit_load: u8,
}

impl PathProperties {
    const LEN: usize = 1 + 1 + 4 + 1 + 4 + 4 + 4 + 8 + 4 + 1;
    /// The path already duplicates what it carries: do not double it.
    pub const ALREADY_REDUNDANT: u8 = 0x01;
    /// Data on this path is metered.
    pub const METERED: u8 = 0x02;
}

/// Path-vector advertisement of a reachable exit relay.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct RouteAdvert {
    pub exit: NodeId,
    pub carrier: u32,
    pub rate_kbps: u32,
    pub remaining_volume: u64,
    pub transit_load: u8,
    /// Devices between the advertiser and the exit, nearest first.
    pub chain: Chain,
}

/// Set-up of a source route; travels along the chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct RouteSetup {
    pub label: u32,
    pub token_id: u32,
    pub chain: Chain,
}

/// Usage receipt signed by the borrower.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Receipt {
    pub token_id: u32,
    pub sequence: u32,
    /// Cumulative bytes carried under this token.
    pub bytes: u64,
    pub signature: [u8; 64],
}

impl Receipt {
    const LEN: usize = 4 + 4 + 8 + 64;
}

/// One control frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Frame<'a> {
    PathChallenge([u8; 8]),
    PathResponse([u8; 8]),
    PathStatus(PathStatus),
    Keepalive,
    Close {
        reason: u8,
    },
    NodeHello(NodeHello),
    /// One Noise handshake message, opaque to this crate.
    Handshake {
        stage: u8,
        message: &'a [u8],
    },
    PathProperties(PathProperties),
    RouteAdvert(RouteAdvert),
    RouteSetup(RouteSetup),
    RouteTeardown {
        label: u32,
        reason: u8,
    },
    /// A signed lending token, opaque to this crate.
    Token(&'a [u8]),
    Revoke {
        token_id: u32,
    },
    Receipt(Receipt),
    /// Close the path `path_id`; `code` says why (ADR 0015).
    PathAbandon {
        path_id: u8,
        code: u16,
    },
    /// `status` 0: available, 1: backup. Ignored unless `status_seq` is
    /// above the last one seen for the path (ADR 0015).
    PathPreference {
        path_id: u8,
        status: u8,
        status_seq: u32,
    },
    /// Highest number of paths open at once the sender accepts.
    PathCredit {
        paths: u8,
    },
    /// Probe of the path's datagram size (RFC 8899): `padding` zero
    /// bytes bring the datagram that carries it to the size on trial.
    MtuProbe {
        id: u16,
        padding: u16,
    },
    /// Answer to a probe: `size` is the datagram's length as received.
    MtuAck {
        id: u16,
        size: u16,
    },
    /// A frame type this node does not know; skipped.
    Unknown {
        frame_type: u8,
        body: &'a [u8],
    },
}

impl Frame<'_> {
    /// Type code of this frame.
    pub fn frame_type(&self) -> u8 {
        use types::*;
        match self {
            Frame::PathChallenge(_) => PATH_CHALLENGE,
            Frame::PathResponse(_) => PATH_RESPONSE,
            Frame::PathStatus(_) => PATH_STATUS,
            Frame::Keepalive => KEEPALIVE,
            Frame::Close { .. } => CLOSE,
            Frame::NodeHello(_) => NODE_HELLO,
            Frame::Handshake { .. } => HANDSHAKE,
            Frame::PathProperties(_) => PATH_PROPERTIES,
            Frame::RouteAdvert(_) => ROUTE_ADVERT,
            Frame::RouteSetup(_) => ROUTE_SETUP,
            Frame::RouteTeardown { .. } => ROUTE_TEARDOWN,
            Frame::Token(_) => TOKEN,
            Frame::Revoke { .. } => REVOKE,
            Frame::Receipt(_) => RECEIPT,
            Frame::PathAbandon { .. } => PATH_ABANDON,
            Frame::PathPreference { .. } => PATH_PREFERENCE,
            Frame::PathCredit { .. } => PATH_CREDIT,
            Frame::MtuProbe { .. } => MTU_PROBE,
            Frame::MtuAck { .. } => MTU_ACK,
            Frame::Unknown { frame_type, .. } => *frame_type,
        }
    }

    fn body_len(&self) -> usize {
        match self {
            Frame::PathChallenge(_) | Frame::PathResponse(_) => 8,
            Frame::PathStatus(s) => s.encoded_len(),
            Frame::Keepalive => 0,
            Frame::Close { .. } => 1,
            Frame::NodeHello(_) => NodeHello::LEN,
            Frame::Handshake { message, .. } => 1 + message.len(),
            Frame::PathProperties(_) => PathProperties::LEN,
            Frame::RouteAdvert(a) => 8 + 4 + 4 + 8 + 1 + a.chain.encoded_len(),
            Frame::RouteSetup(s) => 4 + 4 + s.chain.encoded_len(),
            Frame::RouteTeardown { .. } => 5,
            Frame::Token(t) => t.len(),
            Frame::Revoke { .. } => 4,
            Frame::Receipt(_) => Receipt::LEN,
            Frame::PathAbandon { .. } => 3,
            Frame::PathPreference { .. } => 6,
            Frame::PathCredit { .. } => 1,
            Frame::MtuProbe { padding, .. } => 2 + usize::from(*padding),
            Frame::MtuAck { .. } => 4,
            Frame::Unknown { body, .. } => body.len(),
        }
    }

    /// Encoded length, frame header included.
    pub fn encoded_len(&self) -> usize {
        3 + self.body_len()
    }

    /// Encode at the start of `buf`; return the number of bytes written.
    pub fn encode(&self, buf: &mut [u8]) -> Result<usize> {
        let body_len = u16::try_from(self.body_len()).map_err(|_| Error::FrameTooLong)?;
        let mut w = Writer::new(buf);
        w.u8(self.frame_type())?;
        w.u16(body_len)?;
        match self {
            Frame::PathChallenge(d) | Frame::PathResponse(d) => w.put(d)?,
            Frame::PathStatus(s) => {
                w.u8(s.path_id)?;
                w.u32(s.acks.largest)?;
                w.u32(s.acks.first_range)?;
                w.u8(s.acks.count)?;
                for r in s.acks.more() {
                    w.u32(r.gap)?;
                    w.u32(r.len)?;
                }
                w.u32(s.received)?;
                w.u32(s.echo_ts_us)?;
                w.u32(s.echo_delay_us)?;
                w.u32(s.delivery_rate_kbps)?;
                w.i32(s.relative_delay_us)?;
            }
            Frame::Keepalive => {}
            Frame::Close { reason } => w.u8(*reason)?,
            Frame::NodeHello(h) => {
                w.put(&h.node_id.0)?;
                w.put(&h.rotating_id)?;
                w.u16(h.capabilities)?;
                w.u32(h.carrier)?;
            }
            Frame::Handshake { stage, message } => {
                w.u8(*stage)?;
                w.put(message)?;
            }
            Frame::PathProperties(p) => {
                w.u8(p.path_id)?;
                w.u8(p.flags)?;
                w.u32(p.carrier)?;
                w.u8(p.hops)?;
                w.u32(p.capacity_kbps)?;
                w.u32(p.delay_us)?;
                w.u32(p.loss_ppm)?;
                w.u64(p.remaining_volume)?;
                w.u32(p.remaining_secs)?;
                w.u8(p.transit_load)?;
            }
            Frame::RouteAdvert(a) => {
                w.put(&a.exit.0)?;
                w.u32(a.carrier)?;
                w.u32(a.rate_kbps)?;
                w.u64(a.remaining_volume)?;
                w.u8(a.transit_load)?;
                a.chain.write(&mut w)?;
            }
            Frame::RouteSetup(s) => {
                w.u32(s.label)?;
                w.u32(s.token_id)?;
                s.chain.write(&mut w)?;
            }
            Frame::RouteTeardown { label, reason } => {
                w.u32(*label)?;
                w.u8(*reason)?;
            }
            Frame::Token(t) => w.put(t)?,
            Frame::Revoke { token_id } => w.u32(*token_id)?,
            Frame::Receipt(r) => {
                w.u32(r.token_id)?;
                w.u32(r.sequence)?;
                w.u64(r.bytes)?;
                w.put(&r.signature)?;
            }
            Frame::PathAbandon { path_id, code } => {
                w.u8(*path_id)?;
                w.u16(*code)?;
            }
            Frame::PathPreference {
                path_id,
                status,
                status_seq,
            } => {
                w.u8(*path_id)?;
                w.u8(*status)?;
                w.u32(*status_seq)?;
            }
            Frame::PathCredit { paths } => w.u8(*paths)?,
            Frame::MtuProbe { id, padding } => {
                w.u16(*id)?;
                w.zeros(usize::from(*padding))?;
            }
            Frame::MtuAck { id, size } => {
                w.u16(*id)?;
                w.u16(*size)?;
            }
            Frame::Unknown { body, .. } => w.put(body)?,
        }
        Ok(w.written())
    }
}

fn decode_body<'a>(frame_type: u8, body: &'a [u8]) -> Result<Frame<'a>> {
    use types::*;
    let mut r = Reader::new(body);
    let frame = match frame_type {
        PATH_CHALLENGE => Frame::PathChallenge(r.array()?),
        PATH_RESPONSE => Frame::PathResponse(r.array()?),
        PATH_STATUS => Frame::PathStatus(PathStatus {
            path_id: r.u8()?,
            acks: {
                let mut acks = AckRanges::new(r.u32()?, r.u32()?);
                let count = r.u8()?;
                if usize::from(count) > MAX_ACK_RANGES {
                    return Err(Error::InvalidField("ack.ranges"));
                }
                for _ in 0..count {
                    acks.push(AckRange {
                        gap: r.u32()?,
                        len: r.u32()?,
                    })?;
                }
                acks
            },
            received: r.u32()?,
            echo_ts_us: r.u32()?,
            echo_delay_us: r.u32()?,
            delivery_rate_kbps: r.u32()?,
            relative_delay_us: r.i32()?,
        }),
        KEEPALIVE => Frame::Keepalive,
        CLOSE => Frame::Close { reason: r.u8()? },
        NODE_HELLO => Frame::NodeHello(NodeHello {
            node_id: NodeId(r.array()?),
            rotating_id: r.array()?,
            capabilities: r.u16()?,
            carrier: r.u32()?,
        }),
        HANDSHAKE => {
            let stage = r.u8()?;
            let message = r.take(r.rest().len())?;
            Frame::Handshake { stage, message }
        }
        PATH_PROPERTIES => Frame::PathProperties(PathProperties {
            path_id: r.u8()?,
            flags: r.u8()?,
            carrier: r.u32()?,
            hops: r.u8()?,
            capacity_kbps: r.u32()?,
            delay_us: r.u32()?,
            loss_ppm: r.u32()?,
            remaining_volume: r.u64()?,
            remaining_secs: r.u32()?,
            transit_load: r.u8()?,
        }),
        ROUTE_ADVERT => Frame::RouteAdvert(RouteAdvert {
            exit: NodeId(r.array()?),
            carrier: r.u32()?,
            rate_kbps: r.u32()?,
            remaining_volume: r.u64()?,
            transit_load: r.u8()?,
            chain: Chain::read(&mut r)?,
        }),
        ROUTE_SETUP => Frame::RouteSetup(RouteSetup {
            label: r.u32()?,
            token_id: r.u32()?,
            chain: Chain::read(&mut r)?,
        }),
        ROUTE_TEARDOWN => Frame::RouteTeardown {
            label: r.u32()?,
            reason: r.u8()?,
        },
        TOKEN => Frame::Token(r.take(r.rest().len())?),
        REVOKE => Frame::Revoke { token_id: r.u32()? },
        RECEIPT => Frame::Receipt(Receipt {
            token_id: r.u32()?,
            sequence: r.u32()?,
            bytes: r.u64()?,
            signature: r.array()?,
        }),
        PATH_ABANDON => Frame::PathAbandon {
            path_id: r.u8()?,
            code: r.u16()?,
        },
        PATH_PREFERENCE => Frame::PathPreference {
            path_id: r.u8()?,
            status: r.u8()?,
            status_seq: r.u32()?,
        },
        PATH_CREDIT => Frame::PathCredit { paths: r.u8()? },
        MTU_PROBE => {
            let id = r.u16()?;
            // The padding says nothing: only its length counts.
            let padding = r.rest().len();
            r.take(padding)?;
            Frame::MtuProbe {
                id,
                padding: u16::try_from(padding).map_err(|_| Error::FrameTooLong)?,
            }
        }
        MTU_ACK => Frame::MtuAck {
            id: r.u16()?,
            size: r.u16()?,
        },
        other => {
            return Ok(Frame::Unknown {
                frame_type: other,
                body,
            });
        }
    };
    // A known frame must use its whole body: trailing bytes are an error.
    if !r.is_empty() {
        return Err(Error::InvalidField("frame.trailing"));
    }
    Ok(frame)
}

/// Iterator over the frames of a control payload. Stops after the first error.
#[derive(Debug, Clone)]
pub struct Frames<'a> {
    rest: &'a [u8],
    failed: bool,
}

impl<'a> Frames<'a> {
    /// Iterate over the frames of `payload`.
    pub fn new(payload: &'a [u8]) -> Self {
        Self {
            rest: payload,
            failed: false,
        }
    }
}

impl<'a> Iterator for Frames<'a> {
    type Item = Result<Frame<'a>>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.failed || self.rest.is_empty() {
            return None;
        }
        let mut r = Reader::new(self.rest);
        let result = (|| {
            let frame_type = r.u8()?;
            let len = usize::from(r.u16()?);
            let body = r.take(len)?;
            decode_body(frame_type, body)
        })();
        match result {
            Ok(frame) => {
                self.rest = r.rest();
                Some(Ok(frame))
            }
            Err(e) => {
                self.failed = true;
                Some(Err(e))
            }
        }
    }
}

/// Encode a sequence of frames into `buf`; return the bytes written.
pub fn encode_all(frames: &[Frame<'_>], buf: &mut [u8]) -> Result<usize> {
    let mut written = 0;
    for frame in frames {
        let dst = buf.get_mut(written..).ok_or(Error::BufferTooSmall)?;
        written += frame.encode(dst)?;
    }
    Ok(written)
}
