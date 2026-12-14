#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use common::*;
use proptest::prelude::*;
use tresse_proto::frame::encode_all;
use tresse_proto::{
    COMPACT_HEADER_LEN, CompactHeader, Frames, HEADER_LEN, HOP_ENVELOPE_LEN, Header, HopEnvelope,
    PacketKind, peek_kind, seq,
};

proptest! {
    #[test]
    fn header_round_trip(h in header(), payload in prop::collection::vec(any::<u8>(), 0..64)) {
        let mut buf = vec![0u8; HEADER_LEN + payload.len()];
        prop_assert_eq!(h.encode(&mut buf).unwrap(), HEADER_LEN);
        buf[HEADER_LEN..].copy_from_slice(&payload);
        prop_assert_eq!(peek_kind(&buf).unwrap(), h.kind);
        let (decoded, rest) = Header::decode(&buf).unwrap();
        prop_assert_eq!(decoded, h);
        prop_assert_eq!(rest, &payload[..]);
    }

    #[test]
    fn compact_round_trip(h in compact()) {
        let mut buf = [0u8; COMPACT_HEADER_LEN];
        h.encode(&mut buf).unwrap();
        prop_assert_eq!(peek_kind(&buf).unwrap(), PacketKind::Compact);
        let (decoded, rest) = CompactHeader::decode(&buf).unwrap();
        prop_assert_eq!(decoded, h);
        prop_assert!(rest.is_empty());
    }

    #[test]
    fn hop_round_trip(env in hop(), inner in header()) {
        let mut buf = vec![0u8; HOP_ENVELOPE_LEN + HEADER_LEN];
        env.encode(&mut buf).unwrap();
        inner.encode(&mut buf[HOP_ENVELOPE_LEN..]).unwrap();
        let (decoded, rest) = HopEnvelope::decode(&buf).unwrap();
        prop_assert_eq!(decoded, env);
        prop_assert_eq!(Header::decode(rest).unwrap().0, inner);
    }

    #[test]
    fn frames_round_trip(frames in prop::collection::vec(frame(), 0..8)) {
        let borrowed: Vec<_> = frames.iter().map(OwnedFrame::as_frame).collect();
        let total: usize = borrowed.iter().map(|f| f.encoded_len()).sum();
        let mut buf = vec![0u8; total];
        prop_assert_eq!(encode_all(&borrowed, &mut buf).unwrap(), total);
        let decoded: Vec<_> = Frames::new(&buf).collect::<Result<_, _>>().unwrap();
        prop_assert_eq!(decoded, borrowed);
    }

    /// Expanding the compact form against references within half a window
    /// gives back the full values (timestamp to 128 µs).
    #[test]
    fn compact_expansion(h in header(), dp in -30_000i32..30_000, dg in -30_000i32..30_000, dt in -4_000_000i32..4_000_000) {
        let mut h = h;
        h.kind = PacketKind::Data;
        h.frag = tresse_proto::Frag::NONE;
        h.payload_type = tresse_proto::PayloadType(h.payload_type.0 & 0x0F);
        let c = CompactHeader::from_header(&h).unwrap();
        let e = c.expand(
            h.path_seq.wrapping_add_signed(dp),
            h.global_seq.wrapping_add_signed(dg),
            h.ts_tx_us.wrapping_add_signed(dt),
        );
        prop_assert_eq!(e.path_seq, h.path_seq);
        prop_assert_eq!(e.global_seq, h.global_seq);
        prop_assert_eq!(e.ts_tx_us, h.ts_tx_us & !0x7F);
    }

    #[test]
    fn expand_is_inverse_of_truncation(value: u32, offset in -32_767i32..=32_767) {
        // `value - reference` must lie in [-32768, 32767]: an offset of
        // -32768 puts it at +32768, the ambiguous half-window point.
        let reference = value.wrapping_add_signed(offset);
        prop_assert_eq!(seq::expand(reference, value & 0xFFFF, 16), value);
    }
}

#[test]
fn encode_refuses_short_buffers() {
    let h = Header::decode(&{
        let mut b = [0u8; HEADER_LEN];
        b[0] = 0x10;
        b
    })
    .unwrap()
    .0;
    let mut small = [0u8; HEADER_LEN - 1];
    assert!(h.encode(&mut small).is_err());
}

#[test]
fn ack_ranges_follow_quic_encoding() {
    use tresse_proto::frame::{AckRange, AckRanges};
    // Received: 95..=100, 90..=92, 80..=80.
    let mut acks = AckRanges::new(100, 5);
    acks.push(AckRange { gap: 1, len: 2 }).unwrap(); // hi = 95 - 1 - 2 = 92, lo = 90
    acks.push(AckRange { gap: 8, len: 0 }).unwrap(); // hi = 90 - 8 - 2 = 80
    let ranges: Vec<_> = acks.iter().collect();
    assert_eq!(ranges, vec![(95, 100), (90, 92), (80, 80)]);
    assert!(acks.contains(91) && acks.contains(80) && !acks.contains(93) && !acks.contains(79));
    assert_eq!(acks.smallest(), 80);
    // Across the wrap.
    let acks = AckRanges::new(2, 4);
    assert!(acks.contains(u32::MAX - 1) && acks.contains(2) && !acks.contains(3));
}

#[test]
fn peek_session_id_reads_full_and_compact_headers() {
    use tresse_proto::{Error, peek_session_id};
    let mut full = [0u8; 32];
    full[0] = 0x10; // version 1, data
    full[4..8].copy_from_slice(&0x0102_0304u32.to_be_bytes());
    assert_eq!(peek_session_id(&full), Ok(0x0102_0304));
    let mut compact = [0u8; 24];
    compact[0] = 0x12;
    compact[4..8].copy_from_slice(&9u32.to_be_bytes());
    assert_eq!(peek_session_id(&compact), Ok(9));
    let mut hop = [0u8; 24];
    hop[0] = 0x13;
    assert!(matches!(peek_session_id(&hop), Err(Error::BadKind(_))));
    assert!(peek_session_id(&[0x10, 0, 0]).is_err());
}
