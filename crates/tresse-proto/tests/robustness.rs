//! Malformed input is rejected with an error, never a panic.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use proptest::prelude::*;
use tresse_proto::mac::{self, MacKey};
use tresse_proto::{CompactHeader, Error, Frames, Header, HopEnvelope, peek_kind};

fn decode_everything(bytes: &[u8]) {
    let _ = peek_kind(bytes);
    let _ = Header::decode(bytes);
    let _ = CompactHeader::decode(bytes);
    if let Ok((_, inner)) = HopEnvelope::decode(bytes) {
        let _ = Header::decode(inner);
    }
    for frame in Frames::new(bytes) {
        let _ = frame;
    }
    let _ = mac::verify(&MacKey([7; 16]), bytes);
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(4096))]

    #[test]
    fn arbitrary_bytes_never_panic(bytes in prop::collection::vec(any::<u8>(), 0..256)) {
        decode_everything(&bytes);
    }

    #[test]
    fn arbitrary_frame_streams_never_panic(
        ty in any::<u8>(), len in any::<u16>(), body in prop::collection::vec(any::<u8>(), 0..128)
    ) {
        let mut buf = vec![ty];
        buf.extend_from_slice(&len.to_be_bytes());
        buf.extend_from_slice(&body);
        decode_everything(&buf);
    }
}

#[test]
fn wrong_version_is_rejected() {
    let mut buf = [0u8; 32];
    buf[0] = 0x20;
    assert_eq!(Header::decode(&buf), Err(Error::BadVersion(2)));
}

#[test]
fn nested_envelopes_are_rejected() {
    let env = HopEnvelope {
        hops: 1,
        flags: Default::default(),
        route_label: 0,
        token_id: 0,
        hop_seq: 0,
        mac: 0,
    };
    let mut buf = [0u8; 48];
    env.encode(&mut buf).unwrap();
    env.encode(&mut buf[24..]).unwrap();
    assert!(HopEnvelope::decode(&buf).is_err());
}

#[test]
fn too_many_hops_is_rejected() {
    let mut buf = [0u8; 56];
    buf[0] = 0x13;
    buf[1] = 6;
    buf[24] = 0x10;
    assert_eq!(
        HopEnvelope::decode(&buf),
        Err(Error::InvalidField("hop.hops"))
    );
}

#[test]
fn truncated_frame_stops_iteration() {
    // Keepalive, then a challenge whose body is cut short.
    let buf = [0x04, 0, 0, 0x01, 0, 8, 1, 2, 3];
    let mut it = Frames::new(&buf);
    assert!(matches!(it.next(), Some(Ok(_))));
    assert!(matches!(it.next(), Some(Err(Error::Truncated))));
    assert!(it.next().is_none());
}
