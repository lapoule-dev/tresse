#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use common::*;
use proptest::prelude::*;
use tresse_proto::mac::{MacKey, seal, verify};
use tresse_proto::{COMPACT_HEADER_LEN, HEADER_LEN, HOP_ENVELOPE_LEN};

const KEY: MacKey = MacKey([0x42; 16]);

proptest! {
    #[test]
    fn header_mac_covers_header_not_payload(
        h in header(), payload in prop::collection::vec(any::<u8>(), 1..64), bit in 0usize..(24 * 8)
    ) {
        let mut buf = vec![0u8; HEADER_LEN + payload.len()];
        h.encode(&mut buf).unwrap();
        buf[HEADER_LEN..].copy_from_slice(&payload);
        seal(&KEY, &mut buf).unwrap();
        prop_assert!(verify(&KEY, &buf).unwrap());
        prop_assert!(!verify(&MacKey([0x43; 16]), &buf).unwrap());

        // The payload is not covered: the crypto module protects it.
        let mut changed_payload = buf.clone();
        changed_payload[HEADER_LEN] ^= 1;
        prop_assert!(verify(&KEY, &changed_payload).unwrap());

        // Any header bit is covered (the version/kind byte may stop parsing first).
        let mut tampered = buf.clone();
        tampered[bit / 8] ^= 1 << (bit % 8);
        prop_assert!(!matches!(verify(&KEY, &tampered), Ok(true)));
    }

    #[test]
    fn compact_mac_covers_header(h in compact(), bit in 8usize..(16 * 8)) {
        let mut buf = [0u8; COMPACT_HEADER_LEN];
        h.encode(&mut buf).unwrap();
        seal(&KEY, &mut buf).unwrap();
        prop_assert!(verify(&KEY, &buf).unwrap());
        let mut tampered = buf;
        tampered[bit / 8] ^= 1 << (bit % 8);
        prop_assert!(!matches!(verify(&KEY, &tampered), Ok(true)));
    }

    #[test]
    fn hop_mac_covers_inner_packet(env in hop(), inner in header(), at in 0usize..HEADER_LEN) {
        let mut buf = vec![0u8; HOP_ENVELOPE_LEN + HEADER_LEN];
        env.encode(&mut buf).unwrap();
        inner.encode(&mut buf[HOP_ENVELOPE_LEN..]).unwrap();
        seal(&KEY, &mut buf).unwrap();
        prop_assert!(verify(&KEY, &buf).unwrap());
        let mut tampered = buf.clone();
        tampered[HOP_ENVELOPE_LEN + at] ^= 0x80;
        prop_assert!(!verify(&KEY, &tampered).unwrap());
    }
}

/// A MAC computed for one layout never validates another: the domain byte differs.
#[test]
fn kinds_are_domain_separated() {
    let mut data = [0u8; HEADER_LEN];
    data[0] = 0x10; // version 1, data
    data[3] = 1;
    seal(&KEY, &mut data).unwrap();
    let mut control = data;
    control[0] = 0x11; // version 1, control; same remaining bytes and MAC
    assert!(verify(&KEY, &data).unwrap());
    assert!(!verify(&KEY, &control).unwrap());
}

#[test]
fn path_keys_differ_by_path_and_generation() {
    use tresse_proto::mac::path_key;
    let k = MacKey([9; 16]);
    let a = path_key(&k, 1, 0);
    assert_ne!(a, path_key(&k, 2, 0));
    assert_ne!(a, path_key(&k, 1, 1));
    assert_ne!(a, path_key(&MacKey([8; 16]), 1, 0));
    assert_eq!(a, path_key(&k, 1, 0));
}
