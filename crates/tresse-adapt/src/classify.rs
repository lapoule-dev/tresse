//! Classification of inner IP packets.
//!
//! The network may erase DSCP (BRIEF section 4); here the packet is read at
//! the source, before encryption, where the markings the application set are
//! still intact. The result travels in the `tresse` header.
//!
//! Rules, in order:
//! 1. [`Policy::Uniform`]: one class and one label for everything (the option
//!    BRIEF section 3 asks for, against metadata leaks).
//! 2. DSCP set by the application: EF, VOICE-ADMIT, CS4, CS5, AF4x → interactive.
//! 3. ICMP, ICMPv6, DNS → interactive (small, latency-bound).
//! 4. UDP to or from well-known real-time ports (STUN/TURN, SIP, Zoom,
//!    Google Meet) → interactive.
//! 5. Everything else → bulk, pinned per flow.
//!
//! The flow label is a keyed hash of the 5-tuple (protocol, addresses,
//! ports), so labels do not correlate across sessions. Unparsable packets get
//! class bulk and label 0.

use core::hash::Hasher;

use siphasher::sip::SipHasher24;
use tresse_proto::Class;

/// Classification policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Policy {
    /// The rules of the module documentation.
    #[default]
    Rules,
    /// Every packet gets this class and label 0.
    Uniform(Class),
}

/// Result of classifying one packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Classified {
    pub class: Class,
    pub flow_label: u16,
}

/// Classifier of one session. The key keeps flow labels unlinkable across
/// sessions; it comes from the caller's entropy.
#[derive(Debug, Clone)]
pub struct Classifier {
    key: [u8; 16],
    policy: Policy,
}

const PROTO_ICMP: u8 = 1;
const PROTO_TCP: u8 = 6;
const PROTO_UDP: u8 = 17;
const PROTO_ICMPV6: u8 = 58;

/// UDP port ranges of real-time services, inclusive.
const RT_UDP_PORTS: &[(u16, u16)] = &[
    (53, 53),       // DNS
    (123, 123),     // NTP
    (3478, 3481),   // STUN/TURN (WebRTC, Teams, FaceTime relays)
    (5060, 5061),   // SIP
    (8801, 8810),   // Zoom media
    (19302, 19309), // Google Meet
];

/// DSCP code points of interactive traffic (RFC 4594, RFC 5865).
fn dscp_interactive(dscp: u8) -> bool {
    matches!(dscp, 46 | 44 | 32 | 40 | 34 | 36 | 38)
}

fn port_interactive(p: u16) -> bool {
    RT_UDP_PORTS.iter().any(|&(lo, hi)| p >= lo && p <= hi)
}

/// What the IP header says.
struct Parsed<'a> {
    dscp: u8,
    proto: u8,
    src: &'a [u8],
    dst: &'a [u8],
    l4: &'a [u8],
}

fn parse(pkt: &[u8]) -> Option<Parsed<'_>> {
    let first = *pkt.first()?;
    match first >> 4 {
        4 => {
            let ihl = usize::from(first & 0x0f) * 4;
            if ihl < 20 {
                return None;
            }
            let tos = *pkt.get(1)?;
            let frag = u16::from_be_bytes([*pkt.get(6)?, *pkt.get(7)?]);
            // Non-first fragments carry no ports: classify on addresses only.
            let l4 = if frag & 0x1fff != 0 {
                &[][..]
            } else {
                pkt.get(ihl..)?
            };
            Some(Parsed {
                dscp: tos >> 2,
                proto: *pkt.get(9)?,
                src: pkt.get(12..16)?,
                dst: pkt.get(16..20)?,
                l4,
            })
        }
        6 => {
            let tc = (u16::from_be_bytes([*pkt.first()?, *pkt.get(1)?]) >> 4) as u8;
            Some(Parsed {
                dscp: tc >> 2,
                // Extension headers are not walked: such packets classify on
                // their first next-header value (bulk unless rules match).
                proto: *pkt.get(6)?,
                src: pkt.get(8..24)?,
                dst: pkt.get(24..40)?,
                l4: pkt.get(40..)?,
            })
        }
        _ => None,
    }
}

fn ports(l4: &[u8]) -> Option<(u16, u16)> {
    let b = l4.get(..4)?;
    let src = u16::from_be_bytes([*b.first()?, *b.get(1)?]);
    let dst = u16::from_be_bytes([*b.get(2)?, *b.get(3)?]);
    Some((src, dst))
}

impl Classifier {
    pub fn new(key: [u8; 16], policy: Policy) -> Self {
        Self { key, policy }
    }

    pub fn policy(&self) -> Policy {
        self.policy
    }

    /// Classify one inner packet.
    pub fn classify(&self, pkt: &[u8]) -> Classified {
        if let Policy::Uniform(class) = self.policy {
            return Classified {
                class,
                flow_label: 0,
            };
        }
        let Some(p) = parse(pkt) else {
            return Classified {
                class: Class::Bulk,
                flow_label: 0,
            };
        };
        let ports = match p.proto {
            PROTO_TCP | PROTO_UDP => ports(p.l4),
            _ => None,
        };
        let interactive = dscp_interactive(p.dscp)
            || matches!(p.proto, PROTO_ICMP | PROTO_ICMPV6)
            || (p.proto == PROTO_UDP
                && ports.is_some_and(|(s, d)| port_interactive(s) || port_interactive(d)));
        Classified {
            class: if interactive { Class::Rt } else { Class::Bulk },
            flow_label: self.label(&p, ports),
        }
    }

    /// Keyed hash of the 5-tuple. Symmetric in neither direction on purpose:
    /// each direction is its own flow for the sender's scheduler.
    fn label(&self, p: &Parsed<'_>, ports: Option<(u16, u16)>) -> u16 {
        let mut h = SipHasher24::new_with_key(&self.key);
        h.write_u8(p.proto);
        h.write(p.src);
        h.write(p.dst);
        let (s, d) = ports.unwrap_or((0, 0));
        h.write_u16(s);
        h.write_u16(d);
        let x = h.finish();
        (x ^ (x >> 16) ^ (x >> 32) ^ (x >> 48)) as u16
    }
}
