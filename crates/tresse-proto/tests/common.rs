// Shared proptest strategies; included by the test files with `mod common;`.
#![allow(dead_code, clippy::unwrap_used)]

use proptest::prelude::*;
use tresse_proto::frame::{
    AckRange, AckRanges, MAX_ACK_RANGES, NodeHello, PathProperties, PathStatus, Receipt,
    RouteAdvert, RouteSetup,
};
use tresse_proto::{
    Chain, Class, CompactHeader, Flags, Frag, Frame, Header, HopEnvelope, HopFlags, MAX_HOPS,
    NodeId, PacketKind, PayloadType,
};

pub fn class() -> impl Strategy<Value = Class> {
    prop_oneof![
        Just(Class::Ctrl),
        Just(Class::Rt),
        Just(Class::Bulk),
        Just(Class::Stripe)
    ]
}

pub fn header() -> impl Strategy<Value = Header> {
    (
        prop_oneof![Just(PacketKind::Data), Just(PacketKind::Control)],
        any::<u8>(),
        any::<u8>(),
        class(),
        any::<[u32; 4]>(),
        any::<u16>(),
        any::<u8>(),
        any::<u8>(),
        any::<u64>(),
    )
        .prop_map(
            |(kind, flags, path_id, class, w, flow_label, frag, pt, mac)| Header {
                kind,
                flags: Flags(flags),
                path_id,
                class,
                session_id: w[0],
                path_seq: w[1],
                global_seq: w[2],
                ts_tx_us: w[3],
                flow_label,
                frag: Frag(frag),
                payload_type: PayloadType(pt),
                mac,
            },
        )
}

pub fn compact() -> impl Strategy<Value = CompactHeader> {
    (
        any::<u8>(),
        any::<u8>(),
        class(),
        0u8..16,
        any::<u32>(),
        any::<[u16; 4]>(),
        any::<u64>(),
    )
        .prop_map(
            |(flags, path_id, class, pt, session_id, w, mac)| CompactHeader {
                flags: Flags(flags),
                path_id,
                class,
                payload_type: PayloadType(pt),
                session_id,
                path_seq16: w[0],
                global_seq16: w[1],
                ts_tx16: w[2],
                flow_label: w[3],
                mac,
            },
        )
}

pub fn hop() -> impl Strategy<Value = HopEnvelope> {
    (
        0..=MAX_HOPS as u8,
        any::<u16>(),
        any::<[u32; 3]>(),
        any::<u64>(),
    )
        .prop_map(|(hops, flags, w, mac)| HopEnvelope {
            hops,
            flags: HopFlags(flags),
            route_label: w[0],
            token_id: w[1],
            hop_seq: w[2],
            mac,
        })
}

pub fn chain() -> impl Strategy<Value = Chain> {
    prop::collection::vec(any::<[u8; 8]>().prop_map(NodeId), 0..=MAX_HOPS)
        .prop_map(|ids| Chain::new(&ids).unwrap())
}

pub fn ack_ranges() -> impl Strategy<Value = AckRanges> {
    (
        any::<u32>(),
        any::<u32>(),
        prop::collection::vec((any::<u32>(), any::<u32>()), 0..=MAX_ACK_RANGES),
    )
        .prop_map(|(largest, first, more)| {
            let mut acks = AckRanges::new(largest, first);
            for (gap, len) in more {
                acks.push(AckRange { gap, len }).unwrap();
            }
            acks
        })
}

/// Frames with fixed-size bodies, plus owned bytes for the borrowed ones.
#[derive(Debug, Clone)]
pub enum OwnedFrame {
    Fixed(Frame<'static>),
    Handshake(u8, Vec<u8>),
    Token(Vec<u8>),
    Unknown(u8, Vec<u8>),
}

impl OwnedFrame {
    pub fn as_frame(&self) -> Frame<'_> {
        match self {
            OwnedFrame::Fixed(f) => *f,
            OwnedFrame::Handshake(stage, m) => Frame::Handshake {
                stage: *stage,
                message: m,
            },
            OwnedFrame::Token(t) => Frame::Token(t),
            OwnedFrame::Unknown(ty, b) => Frame::Unknown {
                frame_type: *ty,
                body: b,
            },
        }
    }
}

pub fn frame() -> impl Strategy<Value = OwnedFrame> {
    let bytes = || prop::collection::vec(any::<u8>(), 0..512);
    prop_oneof![
        any::<[u8; 8]>().prop_map(|d| OwnedFrame::Fixed(Frame::PathChallenge(d))),
        any::<[u8; 8]>().prop_map(|d| OwnedFrame::Fixed(Frame::PathResponse(d))),
        (any::<u8>(), ack_ranges(), any::<[u32; 4]>(), any::<i32>()).prop_map(|(p, acks, w, d)| {
            OwnedFrame::Fixed(Frame::PathStatus(PathStatus {
                path_id: p,
                acks,
                received: w[0],
                echo_ts_us: w[1],
                echo_delay_us: w[2],
                delivery_rate_kbps: w[3],
                relative_delay_us: d,
            }))
        }),
        Just(OwnedFrame::Fixed(Frame::Keepalive)),
        any::<u8>().prop_map(|reason| OwnedFrame::Fixed(Frame::Close { reason })),
        (
            any::<[u8; 8]>(),
            any::<[u8; 16]>(),
            any::<u16>(),
            any::<u32>()
        )
            .prop_map(
                |(n, r, c, k)| OwnedFrame::Fixed(Frame::NodeHello(NodeHello {
                    node_id: NodeId(n),
                    rotating_id: r,
                    capabilities: c,
                    carrier: k,
                }))
            ),
        (any::<u8>(), bytes()).prop_map(|(s, m)| OwnedFrame::Handshake(s, m)),
        (any::<[u8; 4]>(), any::<[u32; 5]>(), any::<u64>()).prop_map(|(b, w, v)| {
            OwnedFrame::Fixed(Frame::PathProperties(PathProperties {
                path_id: b[0],
                flags: b[1],
                carrier: w[0],
                hops: b[2],
                capacity_kbps: w[1],
                delay_us: w[2],
                loss_ppm: w[3],
                remaining_volume: v,
                remaining_secs: w[4],
                transit_load: b[3],
            }))
        }),
        (
            any::<[u8; 8]>(),
            any::<[u32; 2]>(),
            any::<u64>(),
            any::<u8>(),
            chain()
        )
            .prop_map(|(e, w, v, l, chain)| OwnedFrame::Fixed(Frame::RouteAdvert(
                RouteAdvert {
                    exit: NodeId(e),
                    carrier: w[0],
                    rate_kbps: w[1],
                    remaining_volume: v,
                    transit_load: l,
                    chain,
                }
            ))),
        (any::<[u32; 2]>(), chain()).prop_map(|(w, chain)| OwnedFrame::Fixed(Frame::RouteSetup(
            RouteSetup {
                label: w[0],
                token_id: w[1],
                chain
            }
        ))),
        (any::<u32>(), any::<u8>())
            .prop_map(|(label, reason)| OwnedFrame::Fixed(Frame::RouteTeardown { label, reason })),
        bytes().prop_map(OwnedFrame::Token),
        any::<u32>().prop_map(|token_id| OwnedFrame::Fixed(Frame::Revoke { token_id })),
        (
            any::<[u32; 2]>(),
            any::<u64>(),
            prop::collection::vec(any::<u8>(), 64)
        )
            .prop_map(|(w, b, sig)| {
                let mut signature = [0u8; 64];
                signature.copy_from_slice(&sig);
                OwnedFrame::Fixed(Frame::Receipt(Receipt {
                    token_id: w[0],
                    sequence: w[1],
                    bytes: b,
                    signature,
                }))
            }),
        (any::<u8>(), any::<u16>())
            .prop_map(|(path_id, code)| OwnedFrame::Fixed(Frame::PathAbandon { path_id, code })),
        (any::<u8>(), any::<u8>(), any::<u32>()).prop_map(|(path_id, status, status_seq)| {
            OwnedFrame::Fixed(Frame::PathPreference {
                path_id,
                status,
                status_seq,
            })
        }),
        any::<u8>().prop_map(|paths| OwnedFrame::Fixed(Frame::PathCredit { paths })),
        (any::<u16>(), 0u16..1400)
            .prop_map(|(id, padding)| OwnedFrame::Fixed(Frame::MtuProbe { id, padding })),
        (any::<u16>(), any::<u16>())
            .prop_map(|(id, size)| OwnedFrame::Fixed(Frame::MtuAck { id, size })),
        (0x80u8..=0xFF, bytes()).prop_map(|(t, b)| OwnedFrame::Unknown(t, b)),
    ]
}
