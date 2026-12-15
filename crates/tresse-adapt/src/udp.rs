//! UDP relay (ADR 0014), I/O-free part.
//!
//! - [`parse_udp`] reads a UDP datagram out of an IPv4 or IPv6 packet taken
//!   from the TUN device: addresses, ports, DSCP and payload.
//! - [`build_udp`] writes the reverse packet, with the IPv4 header checksum
//!   and the UDP checksum, to hand back to the TUN device.
//! - [`encode_frame`] and [`decode_frame`] carry one datagram, or one
//!   piece of it, between the client and the PoP:
//!   `[flow u32][kind u8][seq u16][ttl u8][ip 4 or 16][port u16][payload]`.
//!   The address is the remote end: the destination going up, the source
//!   coming down. The kind is the address family (4 or 6) in its low bits,
//!   the [`Part`] in bits 4 and 5 and the [`Mode`] in bits 6 and 7: the
//!   PoP sends replies in the mode the client chose. `seq` numbers the
//!   flow's frames in each direction, for the receiver's reorder buffer
//!   (ADR 0016). `ttl` is the datagram's TTL (hop limit) as it reached the
//!   relay: the other end sends it on one lower, so the relay counts as
//!   one hop, as a router would (ADR 0017).
//!   Bit 3 of the kind marks a frame protected by forward error correction
//!   (ADR 0018); a kind with both mode bits set is an FEC frame of the
//!   flow instead, `[flow u32][kind u8][body]`, read by [`decode_fec`]:
//!   a repair ([`crate::fec`]) or the receiver's loss report.
//! - [`parse_fragment`] reads an IPv4 or IPv6 fragment, and
//!   [`fragment_ip`] cuts an IP packet into fragments that fit an MTU: a
//!   datagram larger than the tunnel's MTU is put back together before it
//!   is relayed, and cut again on its way out (ADR 0017).
//!
//! IPv6 extension headers other than one fragment header are not parsed:
//! such packets are left to the regular tunnel.

use core::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

const PROTO_UDP: u8 = 17;
/// TTL of the packets the relay writes when the TTL they arrived with is
/// unknown.
pub const DEFAULT_TTL: u8 = 64;
const UDP_HEADER: usize = 8;
const V4_HEADER: usize = 20;
const V6_HEADER: usize = 40;

/// Largest overhead of a relay frame over its payload (IPv6 remote).
pub const FRAME_OVERHEAD: usize = 4 + 1 + 2 + 1 + 16 + 2;
/// Largest UDP payload (IPv4: 65 535 less 28 bytes of headers).
pub const MAX_UDP_PAYLOAD: usize = 65_507;

const RT_BIT: u8 = 0x80;
const STRIPE_BIT: u8 = 0x40;
const MODE: u8 = 0xc0;
/// More pieces of the same datagram follow this one.
const MORE_BIT: u8 = 0x20;
/// This piece continues the datagram of the previous frame.
const CONT_BIT: u8 = 0x10;
/// The frame is protected by forward error correction (ADR 0018).
const FEC_BIT: u8 = 0x08;
const FAMILY: u8 = 0x07;
/// Kind of an FEC frame: both mode bits, and the operation below them.
const FEC_KIND: u8 = 0xc0;
const OP_REPAIR: u8 = 1;
const OP_REPORT: u8 = 2;
/// Bytes of an FEC frame before its body.
pub const FEC_HEADER: usize = 5;
const PROTO_FRAGMENT: u8 = 44;
const FRAG_HEADER: usize = 8;

/// Which piece of a datagram a frame carries: a datagram larger than one
/// frame is cut into consecutive frames (consecutive `seq`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Part {
    #[default]
    Whole,
    First,
    Middle,
    Last,
}

impl Part {
    fn bits(self) -> u8 {
        match self {
            Part::Whole => 0,
            Part::First => MORE_BIT,
            Part::Middle => MORE_BIT | CONT_BIT,
            Part::Last => CONT_BIT,
        }
    }

    fn of(kind: u8) -> Part {
        match (kind & MORE_BIT != 0, kind & CONT_BIT != 0) {
            (false, false) => Part::Whole,
            (true, false) => Part::First,
            (true, true) => Part::Middle,
            (false, true) => Part::Last,
        }
    }

    /// Whether a datagram starts with this piece.
    pub fn starts(self) -> bool {
        matches!(self, Part::Whole | Part::First)
    }

    /// Whether a datagram ends with this piece.
    pub fn ends(self) -> bool {
        matches!(self, Part::Whole | Part::Last)
    }

    /// The part of piece `i` of `n`.
    pub fn nth(i: usize, n: usize) -> Part {
        match (i == 0, i + 1 >= n) {
            (true, true) => Part::Whole,
            (true, false) => Part::First,
            (false, false) => Part::Middle,
            (false, true) => Part::Last,
        }
    }
}

/// How a relayed flow crosses the paths.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mode {
    /// On one path at a time, like any bulk flow (flowlets).
    #[default]
    Bulk,
    /// Each datagram on the path where it arrives first; the receiver
    /// restores the order (ADR 0016).
    Stripe,
    /// Real-time traffic (calls): duplicated on two paths.
    Rt,
}

/// One relayed datagram, as carried between client and PoP.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Frame<'a> {
    pub flow: u32,
    pub remote: SocketAddr,
    pub mode: Mode,
    /// The flow's frame number in this direction.
    pub seq: u16,
    /// TTL (hop limit) of the datagram as it reached the relay.
    pub ttl: u8,
    pub part: Part,
    /// Protected by forward error correction (ADR 0018): the receiver
    /// keeps it to decode repairs.
    pub fec: bool,
    pub payload: &'a [u8],
}

/// An FEC frame of a flow (ADR 0018).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FecFrame<'a> {
    /// A repair body, for [`crate::fec::Decoder::on_repair`].
    Repair(&'a [u8]),
    /// What the receiver of the flow's protected frames saw.
    Report(crate::fec::Report),
}

/// Packets sent with a TTL (hop limit) below this are path probes
/// (traceroute and the like), never an application's ordinary traffic
/// (initial TTLs are 64 or more): they stay in the tunnel, where each
/// router, the PoP included, decrements the TTL and answers with ICMP. A
/// relay or a proxy would re-send them with a fresh TTL and hide every hop.
pub const PROBE_TTL: u8 = 32;

/// A UDP datagram read from an IP packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UdpPacket<'a> {
    pub src: SocketAddr,
    pub dst: SocketAddr,
    pub dscp: u8,
    /// TTL (IPv4) or hop limit (IPv6).
    pub ttl: u8,
    pub payload: &'a [u8],
}

impl UdpPacket<'_> {
    /// Whether this is a path probe (see [`PROBE_TTL`]).
    pub fn is_probe(&self) -> bool {
        self.ttl < PROBE_TTL
    }
}

fn be16(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes([*b.get(at)?, *b.get(at + 1)?]))
}

fn v4(b: &[u8]) -> Option<Ipv4Addr> {
    let a: [u8; 4] = b.try_into().ok()?;
    Some(Ipv4Addr::from(a))
}

fn v6(b: &[u8]) -> Option<Ipv6Addr> {
    let a: [u8; 16] = b.try_into().ok()?;
    Some(Ipv6Addr::from(a))
}

/// Reads the UDP datagram of an IP packet, or `None` when the packet is not
/// a complete, unfragmented UDP datagram.
pub fn parse_udp(pkt: &[u8]) -> Option<UdpPacket<'_>> {
    let first = *pkt.first()?;
    let (src_ip, dst_ip, dscp, ttl, l4) = match first >> 4 {
        4 => {
            let ihl = usize::from(first & 0x0f) * 4;
            if ihl < V4_HEADER || *pkt.get(9)? != PROTO_UDP {
                return None;
            }
            let frag = be16(pkt, 6)?;
            // More-fragments flag or a non-zero offset: not a whole datagram.
            if frag & 0x3fff != 0 {
                return None;
            }
            let total = usize::from(be16(pkt, 2)?);
            let pkt = pkt.get(..total)?;
            (
                IpAddr::V4(v4(pkt.get(12..16)?)?),
                IpAddr::V4(v4(pkt.get(16..20)?)?),
                *pkt.get(1)? >> 2,
                *pkt.get(8)?,
                pkt.get(ihl..)?,
            )
        }
        6 => {
            if *pkt.get(6)? != PROTO_UDP {
                return None;
            }
            let len = usize::from(be16(pkt, 4)?);
            let tc = (be16(pkt, 0)? >> 4) as u8;
            (
                IpAddr::V6(v6(pkt.get(8..24)?)?),
                IpAddr::V6(v6(pkt.get(24..40)?)?),
                tc >> 2,
                *pkt.get(7)?,
                pkt.get(V6_HEADER..V6_HEADER.checked_add(len)?)?,
            )
        }
        _ => return None,
    };
    let sport = be16(l4, 0)?;
    let dport = be16(l4, 2)?;
    let ulen = usize::from(be16(l4, 4)?);
    if ulen < UDP_HEADER {
        return None;
    }
    let payload = l4.get(UDP_HEADER..ulen)?;
    Some(UdpPacket {
        src: SocketAddr::new(src_ip, sport),
        dst: SocketAddr::new(dst_ip, dport),
        dscp,
        ttl,
        payload,
    })
}

/// One's complement sum of `data` as big-endian 16-bit words, added to `acc`.
fn sum(mut acc: u32, data: &[u8]) -> u32 {
    let mut words = data.chunks_exact(2);
    for w in &mut words {
        if let [a, b] = w {
            acc += u32::from(u16::from_be_bytes([*a, *b]));
        }
    }
    if let [last] = words.remainder() {
        acc += u32::from(*last) << 8;
    }
    acc
}

fn fold(mut acc: u32) -> u16 {
    while acc > 0xffff {
        acc = (acc & 0xffff) + (acc >> 16);
    }
    !(acc as u16)
}

fn put(out: &mut [u8], at: usize, bytes: &[u8]) -> Option<()> {
    out.get_mut(at..at.checked_add(bytes.len())?)?
        .copy_from_slice(bytes);
    Some(())
}

/// Writes an IP/UDP packet from `src` to `dst` carrying `payload` into
/// `out`, and returns its length. `None` when the families differ, the
/// datagram is too large, or `out` is too small.
pub fn build_udp(
    src: SocketAddr,
    dst: SocketAddr,
    dscp: u8,
    ttl: u8,
    payload: &[u8],
    out: &mut [u8],
) -> Option<usize> {
    let ulen = UDP_HEADER.checked_add(payload.len())?;
    let ulen16 = u16::try_from(ulen).ok()?;
    let tos = (dscp & 0x3f) << 2;
    let (ip_len, pseudo) = match (src.ip(), dst.ip()) {
        (IpAddr::V4(s), IpAddr::V4(d)) => {
            let total = u16::try_from(V4_HEADER + ulen).ok()?;
            let mut h = [0u8; V4_HEADER];
            h[0] = 0x45;
            h[1] = tos;
            h[2..4].copy_from_slice(&total.to_be_bytes());
            // Identification 0, don't fragment.
            h[6] = 0x40;
            h[8] = ttl;
            h[9] = PROTO_UDP;
            h[12..16].copy_from_slice(&s.octets());
            h[16..20].copy_from_slice(&d.octets());
            let c = fold(sum(0, &h));
            h[10..12].copy_from_slice(&c.to_be_bytes());
            put(out, 0, &h)?;
            let mut acc = sum(0, &s.octets());
            acc = sum(acc, &d.octets());
            acc += u32::from(PROTO_UDP) + u32::from(ulen16);
            (V4_HEADER, acc)
        }
        (IpAddr::V6(s), IpAddr::V6(d)) => {
            let mut h = [0u8; V6_HEADER];
            let vtc = 0x6000u16 | (u16::from(tos) << 4);
            h[0..2].copy_from_slice(&vtc.to_be_bytes());
            h[4..6].copy_from_slice(&ulen16.to_be_bytes());
            h[6] = PROTO_UDP;
            h[7] = ttl;
            h[8..24].copy_from_slice(&s.octets());
            h[24..40].copy_from_slice(&d.octets());
            put(out, 0, &h)?;
            let mut acc = sum(0, &s.octets());
            acc = sum(acc, &d.octets());
            acc += u32::from(ulen16) + u32::from(PROTO_UDP);
            (V6_HEADER, acc)
        }
        _ => return None,
    };
    let mut u = [0u8; UDP_HEADER];
    u[0..2].copy_from_slice(&src.port().to_be_bytes());
    u[2..4].copy_from_slice(&dst.port().to_be_bytes());
    u[4..6].copy_from_slice(&ulen16.to_be_bytes());
    let mut c = fold(sum(sum(pseudo, &u), payload));
    // A computed zero is sent as all ones (zero means "no checksum").
    if c == 0 {
        c = 0xffff;
    }
    u[6..8].copy_from_slice(&c.to_be_bytes());
    put(out, ip_len, &u)?;
    put(out, ip_len + UDP_HEADER, payload)?;
    Some(ip_len + ulen)
}

/// The datagram an IP fragment belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FragKey {
    pub src: IpAddr,
    pub dst: IpAddr,
    pub id: u32,
    /// Protocol of the datagram (17 for UDP).
    pub proto: u8,
}

/// One IPv4 or IPv6 fragment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fragment<'a> {
    pub key: FragKey,
    /// Offset of `data` in the datagram, in bytes.
    pub offset: usize,
    /// More fragments follow.
    pub more: bool,
    /// The fixed IP header (IPv4 with its options; IPv6 without the
    /// fragment header): the start of the reassembled packet.
    pub header: &'a [u8],
    pub data: &'a [u8],
}

/// Reads `pkt` as a fragment, or `None` when it is a whole packet or not
/// IP. An IPv6 fragment is read only when its fragment header comes right
/// after the fixed header.
pub fn parse_fragment(pkt: &[u8]) -> Option<Fragment<'_>> {
    let first = *pkt.first()?;
    match first >> 4 {
        4 => {
            let ihl = usize::from(first & 0x0f) * 4;
            let frag = be16(pkt, 6)?;
            if ihl < V4_HEADER || frag & 0x3fff == 0 {
                return None;
            }
            let total = usize::from(be16(pkt, 2)?);
            let pkt = pkt.get(..total)?;
            Some(Fragment {
                key: FragKey {
                    src: IpAddr::V4(v4(pkt.get(12..16)?)?),
                    dst: IpAddr::V4(v4(pkt.get(16..20)?)?),
                    id: u32::from(be16(pkt, 4)?),
                    proto: *pkt.get(9)?,
                },
                offset: usize::from(frag & 0x1fff) * 8,
                more: frag & 0x2000 != 0,
                header: pkt.get(..ihl)?,
                data: pkt.get(ihl..)?,
            })
        }
        6 => {
            if *pkt.get(6)? != PROTO_FRAGMENT {
                return None;
            }
            let len = usize::from(be16(pkt, 4)?);
            let pkt = pkt.get(..V6_HEADER.checked_add(len)?)?;
            let f = pkt.get(V6_HEADER..V6_HEADER + FRAG_HEADER)?;
            let off = be16(f, 2)?;
            Some(Fragment {
                key: FragKey {
                    src: IpAddr::V6(v6(pkt.get(8..24)?)?),
                    dst: IpAddr::V6(v6(pkt.get(24..40)?)?),
                    id: u32::from_be_bytes(f.get(4..8)?.try_into().ok()?),
                    proto: *f.first()?,
                },
                offset: usize::from(off & 0xfff8),
                more: off & 1 != 0,
                header: pkt.get(..V6_HEADER)?,
                data: pkt.get(V6_HEADER + FRAG_HEADER..)?,
            })
        }
        _ => None,
    }
}

/// Writes into `out` the whole packet of a reassembled datagram: `header`
/// (of its first fragment, [`Fragment::header`]) and its `data`. Returns
/// its length; `None` when it would exceed an IP packet or `out`.
pub fn join_fragments(header: &[u8], proto: u8, data: &[u8], out: &mut [u8]) -> Option<usize> {
    let hl = header.len();
    let total = hl.checked_add(data.len())?;
    put(out, 0, header)?;
    put(out, hl, data)?;
    match header.first()? >> 4 {
        4 => {
            let t = u16::try_from(total).ok()?;
            put(out, 2, &t.to_be_bytes())?;
            put(out, 6, &[0, 0])?;
            put(out, 10, &[0, 0])?;
            let c = fold(sum(0, out.get(..hl)?));
            put(out, 10, &c.to_be_bytes())?;
        }
        6 => {
            let l = u16::try_from(data.len()).ok()?;
            put(out, 4, &l.to_be_bytes())?;
            put(out, 6, &[proto])?;
        }
        _ => return None,
    }
    Some(total)
}

/// Writes into `out` fragment `index` of the whole IP packet `pkt` cut to
/// fit `mtu`, with identification `id`. Returns its length and whether
/// more fragments follow; `None` past the last one. A packet that fits is
/// its own only fragment.
pub fn fragment_ip(
    pkt: &[u8],
    mtu: usize,
    id: u32,
    index: usize,
    out: &mut [u8],
) -> Option<(usize, bool)> {
    if pkt.len() <= mtu {
        if index > 0 {
            return None;
        }
        put(out, 0, pkt)?;
        return Some((pkt.len(), false));
    }
    let first = *pkt.first()?;
    let (hl, per) = match first >> 4 {
        4 => {
            let ihl = usize::from(first & 0x0f) * 4;
            (ihl, mtu.checked_sub(ihl)? & !7)
        }
        6 => (V6_HEADER, mtu.checked_sub(V6_HEADER + FRAG_HEADER)? & !7),
        _ => return None,
    };
    if per == 0 {
        return None;
    }
    let data = pkt.get(hl..)?;
    let offset = index.checked_mul(per)?;
    if offset >= data.len() {
        return None;
    }
    let end = offset.saturating_add(per).min(data.len());
    let chunk = data.get(offset..end)?;
    let more = end < data.len();
    if first >> 4 == 4 {
        put(out, 0, pkt.get(..hl)?)?;
        let total = u16::try_from(hl + chunk.len()).ok()?;
        put(out, 2, &total.to_be_bytes())?;
        put(out, 4, &(id as u16).to_be_bytes())?;
        let frag = u16::try_from(offset / 8).ok()? | if more { 0x2000 } else { 0 };
        put(out, 6, &frag.to_be_bytes())?;
        put(out, 10, &[0, 0])?;
        let c = fold(sum(0, out.get(..hl)?));
        put(out, 10, &c.to_be_bytes())?;
        put(out, hl, chunk)?;
        Some((hl + chunk.len(), more))
    } else {
        put(out, 0, pkt.get(..V6_HEADER)?)?;
        let len = u16::try_from(FRAG_HEADER + chunk.len()).ok()?;
        put(out, 4, &len.to_be_bytes())?;
        put(out, 6, &[PROTO_FRAGMENT])?;
        let off = u16::try_from(offset).ok()? | u16::from(more);
        let mut f = [0u8; FRAG_HEADER];
        f[0] = *pkt.get(6)?;
        f[2..4].copy_from_slice(&off.to_be_bytes());
        f[4..8].copy_from_slice(&id.to_be_bytes());
        put(out, V6_HEADER, &f)?;
        put(out, V6_HEADER + FRAG_HEADER, chunk)?;
        Some((V6_HEADER + FRAG_HEADER + chunk.len(), more))
    }
}

/// Writes a relay frame into `out` and returns its length.
pub fn encode_frame(f: &Frame<'_>, out: &mut [u8]) -> Option<usize> {
    let mode = match f.mode {
        Mode::Bulk => 0,
        Mode::Stripe => STRIPE_BIT,
        Mode::Rt => RT_BIT,
    } | f.part.bits()
        | if f.fec { FEC_BIT } else { 0 };
    put(out, 0, &f.flow.to_be_bytes())?;
    put(out, 5, &f.seq.to_be_bytes())?;
    put(out, 7, &[f.ttl])?;
    let at = match f.remote.ip() {
        IpAddr::V4(a) => {
            put(out, 4, &[4 | mode])?;
            put(out, 8, &a.octets())?;
            12
        }
        IpAddr::V6(a) => {
            put(out, 4, &[6 | mode])?;
            put(out, 8, &a.octets())?;
            24
        }
    };
    put(out, at, &f.remote.port().to_be_bytes())?;
    put(out, at + 2, f.payload)?;
    Some(at + 2 + f.payload.len())
}

/// Reads a relay frame.
pub fn decode_frame(frame: &[u8]) -> Option<Frame<'_>> {
    let flow = u32::from_be_bytes(frame.get(..4)?.try_into().ok()?);
    let kind = *frame.get(4)?;
    let mode = match kind & MODE {
        0 => Mode::Bulk,
        STRIPE_BIT => Mode::Stripe,
        RT_BIT => Mode::Rt,
        _ => return None,
    };
    let seq = be16(frame, 5)?;
    let ttl = *frame.get(7)?;
    let (ip, at) = match kind & FAMILY {
        4 => (IpAddr::V4(v4(frame.get(8..12)?)?), 12),
        6 => (IpAddr::V6(v6(frame.get(8..24)?)?), 24),
        _ => return None,
    };
    let port = be16(frame, at)?;
    Some(Frame {
        flow,
        remote: SocketAddr::new(ip, port),
        mode,
        seq,
        ttl,
        part: Part::of(kind),
        fec: kind & FEC_BIT != 0,
        payload: frame.get(at + 2..)?,
    })
}

/// Writes the header of a repair frame of `flow`: the repair body goes
/// after [`FEC_HEADER`] bytes.
pub fn encode_repair_header(flow: u32, out: &mut [u8]) -> Option<usize> {
    put(out, 0, &flow.to_be_bytes())?;
    put(out, 4, &[FEC_KIND | OP_REPAIR])?;
    Some(FEC_HEADER)
}

/// Writes a report frame of `flow`.
pub fn encode_report(flow: u32, r: crate::fec::Report, out: &mut [u8]) -> Option<usize> {
    put(out, 0, &flow.to_be_bytes())?;
    put(out, 4, &[FEC_KIND | OP_REPORT])?;
    let n = r.encode(out.get_mut(FEC_HEADER..)?)?;
    Some(FEC_HEADER + n)
}

/// Reads an FEC frame; `None` for a relay frame or anything else.
pub fn decode_fec(frame: &[u8]) -> Option<(u32, FecFrame<'_>)> {
    let flow = u32::from_be_bytes(frame.get(..4)?.try_into().ok()?);
    let kind = *frame.get(4)?;
    if kind & MODE != FEC_KIND {
        return None;
    }
    let body = frame.get(FEC_HEADER..)?;
    match kind & !MODE {
        OP_REPAIR => Some((flow, FecFrame::Repair(body))),
        OP_REPORT => Some((flow, FecFrame::Report(crate::fec::Report::decode(body)?))),
        _ => None,
    }
}

/// The sequence number of a relay frame, without reading the rest.
pub fn frame_seq(frame: &[u8]) -> Option<u16> {
    be16(frame, 5)
}

#[cfg(test)]
#[allow(clippy::indexing_slicing, clippy::unwrap_used)]
mod tests {
    extern crate std;
    use super::*;
    use proptest::prelude::*;
    use std::vec;
    use std::vec::Vec;

    fn a4(s: [u8; 4], p: u16) -> SocketAddr {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::from(s)), p)
    }

    fn a6(s: [u8; 16], p: u16) -> SocketAddr {
        SocketAddr::new(IpAddr::V6(Ipv6Addr::from(s)), p)
    }

    fn verify_l4(pkt: &[u8], ip_len: usize, pseudo: u32) {
        assert_eq!(fold(sum(pseudo, &pkt[ip_len..])), 0, "UDP checksum");
    }

    #[test]
    fn ipv4_checksums_verify() {
        let src = a4([10, 0, 0, 2], 40000);
        let dst = a4([142, 250, 1, 1], 3478);
        let mut out = [0u8; 128];
        let n = build_udp(src, dst, 46, DEFAULT_TTL, b"odd payload", &mut out).unwrap();
        let pkt = &out[..n];
        assert_eq!(fold(sum(0, &pkt[..20])), 0, "IPv4 header checksum");
        let mut pseudo = sum(0, &pkt[12..20]);
        pseudo += 17 + (n as u32 - 20);
        verify_l4(pkt, 20, pseudo);
        let p = parse_udp(pkt).unwrap();
        assert_eq!(
            (p.src, p.dst, p.dscp, p.payload),
            (src, dst, 46, &b"odd payload"[..])
        );
        assert_eq!(p.ttl, DEFAULT_TTL);
        assert!(!p.is_probe());
        let mut probe = pkt.to_vec();
        probe[8] = 3;
        assert!(parse_udp(&probe).unwrap().is_probe());
    }

    #[test]
    fn ipv6_checksum_verifies() {
        let src = a6(
            [0x20, 1, 0xd, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2],
            5000,
        );
        let dst = a6(
            [0x20, 1, 0xd, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 9],
            443,
        );
        let mut out = [0u8; 128];
        let n = build_udp(src, dst, 0, DEFAULT_TTL, b"quic", &mut out).unwrap();
        let pkt = &out[..n];
        let mut pseudo = sum(0, &pkt[8..40]);
        pseudo += 17 + (n as u32 - 40);
        verify_l4(pkt, 40, pseudo);
        assert_eq!(parse_udp(pkt).unwrap().payload, b"quic");
    }

    #[test]
    fn fragments_and_mixed_families_are_refused() {
        let mut out = [0u8; 64];
        let n = build_udp(
            a4([1, 2, 3, 4], 1),
            a4([5, 6, 7, 8], 2),
            0,
            64,
            b"x",
            &mut out,
        )
        .unwrap();
        out[6] |= 0x20; // more fragments
        assert!(parse_udp(&out[..n]).is_none());
        assert!(build_udp(a4([1, 2, 3, 4], 1), a6([0; 16], 2), 0, 64, b"x", &mut out).is_none());
        assert!(
            build_udp(
                a4([1, 2, 3, 4], 1),
                a4([5, 6, 7, 8], 2),
                0,
                64,
                &[0; 64],
                &mut out
            )
            .is_none()
        );
    }

    #[test]
    fn tcp_is_not_udp() {
        let mut out = [0u8; 64];
        let n = build_udp(
            a4([1, 2, 3, 4], 1),
            a4([5, 6, 7, 8], 2),
            0,
            64,
            b"x",
            &mut out,
        )
        .unwrap();
        out[9] = 6;
        assert!(parse_udp(&out[..n]).is_none());
    }

    proptest! {
        #[test]
        fn frames_round_trip(flow: u32, v6addr: bool, m in 0u8..3, seq: u16, ttl: u8, pt in 0usize..4,
                             fec: bool, ip: [u8; 16], port: u16,
                             payload in proptest::collection::vec(any::<u8>(), 0..300)) {
            let remote = if v6addr { a6(ip, port) } else { a4([ip[0], ip[1], ip[2], ip[3]], port) };
            let mut out = [0u8; 400];
            let mode = [Mode::Bulk, Mode::Stripe, Mode::Rt][usize::from(m)];
            let part = [Part::Whole, Part::First, Part::Middle, Part::Last][pt];
            let f = Frame { flow, remote, mode, seq, ttl, part, fec, payload: &payload };
            let n = encode_frame(&f, &mut out).unwrap();
            prop_assert!(n <= payload.len() + FRAME_OVERHEAD);
            prop_assert_eq!(decode_frame(&out[..n]).unwrap(), f);
            prop_assert_eq!(frame_seq(&out[..n]), Some(seq));
            prop_assert!(decode_fec(&out[..n]).is_none());
        }

        #[test]
        fn fec_frames_round_trip(flow: u32, loss in 0u16..=1000, burst: u8,
                                 body in proptest::collection::vec(any::<u8>(), 0..300)) {
            let mut out = [0u8; 400];
            let n = encode_repair_header(flow, &mut out).unwrap();
            out[n..n + body.len()].copy_from_slice(&body);
            let frame = &out[..n + body.len()];
            prop_assert_eq!(decode_fec(frame), Some((flow, FecFrame::Repair(&body[..]))));
            prop_assert!(decode_frame(frame).is_none());
            let r = crate::fec::Report { loss_permille: loss, burst };
            let n = encode_report(flow, r, &mut out).unwrap();
            prop_assert_eq!(decode_fec(&out[..n]), Some((flow, FecFrame::Report(r))));
            prop_assert!(decode_frame(&out[..n]).is_none());
        }

        #[test]
        fn packets_round_trip(v6addr: bool, s: [u8; 16], d: [u8; 16], sp: u16, dp: u16, dscp in 0u8..64, ttl: u8,
                              payload in proptest::collection::vec(any::<u8>(), 0..300)) {
            let (src, dst) = if v6addr {
                (a6(s, sp), a6(d, dp))
            } else {
                (a4([s[0], s[1], s[2], s[3]], sp), a4([d[0], d[1], d[2], d[3]], dp))
            };
            let mut out = [0u8; 400];
            let n = build_udp(src, dst, dscp, ttl, &payload, &mut out).unwrap();
            let p = parse_udp(&out[..n]).unwrap();
            prop_assert_eq!((p.src, p.dst, p.dscp, p.ttl, p.payload), (src, dst, dscp, ttl, &payload[..]));
        }

        /// Cut a datagram into fragments, read them back in any order, put
        /// it together: the same packet, with valid checksums.
        #[test]
        fn fragments_round_trip(v6addr: bool, mtu in 100usize..1500, id: u32, rot: usize,
                                payload in proptest::collection::vec(any::<u8>(), 0..5000)) {
            let (src, dst) = if v6addr {
                (a6([0x20, 1, 0xd, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2], 5000),
                 a6([0x20, 1, 0xd, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 9], 443))
            } else {
                (a4([10, 0, 0, 2], 5000), a4([192, 0, 2, 9], 443))
            };
            let mut whole = vec![0u8; 6000];
            let n = build_udp(src, dst, 0, 64, &payload, &mut whole).unwrap();
            let whole = &whole[..n];
            let mut frags = Vec::new();
            let mut out = [0u8; 1600];
            let mut i = 0;
            while let Some((len, more)) = fragment_ip(whole, mtu, id, i, &mut out) {
                prop_assert!(len <= mtu);
                frags.push(out[..len].to_vec());
                i += 1;
                if !more { break; }
            }
            if whole.len() <= mtu {
                prop_assert_eq!(frags.len(), 1);
                prop_assert_eq!(&frags[0][..], whole);
                return Ok(());
            }
            if !v6addr {
                for f in &frags {
                    prop_assert_eq!(fold(sum(0, &f[..20])), 0, "fragment header checksum");
                }
            }
            let k = frags.len();
            frags.rotate_left(rot % k);
            let mut data = vec![0u8; whole.len()];
            let mut header = Vec::new();
            let mut end = 0;
            for f in &frags {
                let p = parse_fragment(f).unwrap();
                prop_assert_eq!(p.key.id, if v6addr { id } else { u32::from(id as u16) });
                prop_assert_eq!(p.key.proto, 17);
                prop_assert!(parse_udp(f).is_none());
                data[p.offset..p.offset + p.data.len()].copy_from_slice(p.data);
                if p.offset == 0 { header = p.header.to_vec(); }
                if !p.more { end = p.offset + p.data.len(); }
            }
            let mut back = vec![0u8; 6000];
            let m = join_fragments(&header, 17, &data[..end], &mut back).unwrap();
            let p = parse_udp(&back[..m]).unwrap();
            prop_assert_eq!((p.src, p.dst, p.payload), (src, dst, &payload[..]));
            if !v6addr {
                prop_assert_eq!(fold(sum(0, &back[..20])), 0, "joined header checksum");
            }
        }

        #[test]
        fn garbage_never_panics(b in proptest::collection::vec(any::<u8>(), 0..200)) {
            let _ = parse_udp(&b);
            let _ = decode_frame(&b);
            let _ = parse_fragment(&b);
            let mut out = [0u8; 300];
            let _ = fragment_ip(&b, 68, 1, 1, &mut out);
        }
    }
}
