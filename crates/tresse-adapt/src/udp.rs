//! UDP relay (ADR 0014), I/O-free part.
//!
//! - [`parse_udp`] reads a UDP datagram out of an IPv4 or IPv6 packet taken
//!   from the TUN device: addresses, ports, DSCP and payload.
//! - [`build_udp`] writes the reverse packet, with the IPv4 header checksum
//!   and the UDP checksum, to hand back to the TUN device.
//! - [`encode_frame`] and [`decode_frame`] carry one datagram between the
//!   client and the PoP: `[flow u32][kind u8][ip 4 or 16][port u16][payload]`.
//!   The address is the remote end: the destination going up, the source
//!   coming down. The kind is the address family (4 or 6), with its high
//!   bit set for real-time traffic: the PoP sends replies in the class the
//!   client chose.
//!
//! Fragments and IPv6 extension headers are not parsed: such packets are
//! left to the regular tunnel.

use core::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

const PROTO_UDP: u8 = 17;
const TTL: u8 = 64;
const UDP_HEADER: usize = 8;
const V4_HEADER: usize = 20;
const V6_HEADER: usize = 40;

/// Largest overhead of a relay frame over its payload (IPv6 remote).
pub const FRAME_OVERHEAD: usize = 4 + 1 + 16 + 2;

const RT_BIT: u8 = 0x80;

/// One relayed datagram, as carried between client and PoP.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Frame<'a> {
    pub flow: u32,
    pub remote: SocketAddr,
    /// Real-time traffic (calls): sent in the interactive class.
    pub rt: bool,
    pub payload: &'a [u8],
}

/// A UDP datagram read from an IP packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UdpPacket<'a> {
    pub src: SocketAddr,
    pub dst: SocketAddr,
    pub dscp: u8,
    pub payload: &'a [u8],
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
    let (src_ip, dst_ip, dscp, l4) = match first >> 4 {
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
            h[8] = TTL;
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
            h[7] = TTL;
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

/// Writes a relay frame into `out` and returns its length.
pub fn encode_frame(f: &Frame<'_>, out: &mut [u8]) -> Option<usize> {
    let rt = if f.rt { RT_BIT } else { 0 };
    put(out, 0, &f.flow.to_be_bytes())?;
    let at = match f.remote.ip() {
        IpAddr::V4(a) => {
            put(out, 4, &[4 | rt])?;
            put(out, 5, &a.octets())?;
            9
        }
        IpAddr::V6(a) => {
            put(out, 4, &[6 | rt])?;
            put(out, 5, &a.octets())?;
            21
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
    let (ip, at) = match kind & !RT_BIT {
        4 => (IpAddr::V4(v4(frame.get(5..9)?)?), 9),
        6 => (IpAddr::V6(v6(frame.get(5..21)?)?), 21),
        _ => return None,
    };
    let port = be16(frame, at)?;
    Some(Frame {
        flow,
        remote: SocketAddr::new(ip, port),
        rt: kind & RT_BIT != 0,
        payload: frame.get(at + 2..)?,
    })
}
#[cfg(test)]
#[allow(clippy::indexing_slicing, clippy::unwrap_used)]
mod tests {
    use super::*;
    use proptest::prelude::*;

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
        let n = build_udp(src, dst, 46, b"odd payload", &mut out).unwrap();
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
        let n = build_udp(src, dst, 0, b"quic", &mut out).unwrap();
        let pkt = &out[..n];
        let mut pseudo = sum(0, &pkt[8..40]);
        pseudo += 17 + (n as u32 - 40);
        verify_l4(pkt, 40, pseudo);
        assert_eq!(parse_udp(pkt).unwrap().payload, b"quic");
    }

    #[test]
    fn fragments_and_mixed_families_are_refused() {
        let mut out = [0u8; 64];
        let n = build_udp(a4([1, 2, 3, 4], 1), a4([5, 6, 7, 8], 2), 0, b"x", &mut out).unwrap();
        out[6] |= 0x20; // more fragments
        assert!(parse_udp(&out[..n]).is_none());
        assert!(build_udp(a4([1, 2, 3, 4], 1), a6([0; 16], 2), 0, b"x", &mut out).is_none());
        assert!(
            build_udp(
                a4([1, 2, 3, 4], 1),
                a4([5, 6, 7, 8], 2),
                0,
                &[0; 64],
                &mut out
            )
            .is_none()
        );
    }

    #[test]
    fn tcp_is_not_udp() {
        let mut out = [0u8; 64];
        let n = build_udp(a4([1, 2, 3, 4], 1), a4([5, 6, 7, 8], 2), 0, b"x", &mut out).unwrap();
        out[9] = 6;
        assert!(parse_udp(&out[..n]).is_none());
    }

    proptest! {
        #[test]
        fn frames_round_trip(flow: u32, v6addr: bool, rt: bool, ip: [u8; 16], port: u16,
                             payload in proptest::collection::vec(any::<u8>(), 0..300)) {
            let remote = if v6addr { a6(ip, port) } else { a4([ip[0], ip[1], ip[2], ip[3]], port) };
            let mut out = [0u8; 400];
            let f = Frame { flow, remote, rt, payload: &payload };
            let n = encode_frame(&f, &mut out).unwrap();
            prop_assert!(n <= payload.len() + FRAME_OVERHEAD);
            prop_assert_eq!(decode_frame(&out[..n]).unwrap(), f);
        }

        #[test]
        fn packets_round_trip(v6addr: bool, s: [u8; 16], d: [u8; 16], sp: u16, dp: u16, dscp in 0u8..64,
                              payload in proptest::collection::vec(any::<u8>(), 0..300)) {
            let (src, dst) = if v6addr {
                (a6(s, sp), a6(d, dp))
            } else {
                (a4([s[0], s[1], s[2], s[3]], sp), a4([d[0], d[1], d[2], d[3]], dp))
            };
            let mut out = [0u8; 400];
            let n = build_udp(src, dst, dscp, &payload, &mut out).unwrap();
            let p = parse_udp(&out[..n]).unwrap();
            prop_assert_eq!((p.src, p.dst, p.dscp, p.payload), (src, dst, dscp, &payload[..]));
        }

        #[test]
        fn garbage_never_panics(b in proptest::collection::vec(any::<u8>(), 0..200)) {
            let _ = parse_udp(&b);
            let _ = decode_frame(&b);
        }
    }
}
