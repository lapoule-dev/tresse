#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use tresse_crypto::{
    HANDSHAKE_MAX, HandshakeError, Initiator, Responder, StaticKeypair, handshake_mac_key,
};

fn pair() -> (StaticKeypair, StaticKeypair) {
    (
        StaticKeypair::generate().unwrap(),
        StaticKeypair::generate().unwrap(),
    )
}

#[test]
fn both_sides_derive_matching_keys_and_session_id() {
    let (device, pop) = pair();
    let mut m1 = [0u8; HANDSHAKE_MAX];
    let (init, n1) = Initiator::start(&device, &pop.public, 1, &mut m1).unwrap();
    let mut m2 = [0u8; HANDSHAKE_MAX];
    let (pop_side, n2) =
        Responder::respond(&pop, &m1[..n1], |_, _| Some(0xdead_beef), &mut m2).unwrap();
    let dev_side = init.finish(&m2[..n2]).unwrap();

    assert_eq!(dev_side.session_id, 0xdead_beef);
    assert_eq!(pop_side.session_id, 0xdead_beef);
    assert_eq!(dev_side.keys.tx, pop_side.keys.rx);
    assert_eq!(dev_side.keys.rx, pop_side.keys.tx);
    assert_ne!(dev_side.keys.tx, dev_side.keys.rx);
    assert_eq!(dev_side.stream_keys.seal, pop_side.stream_keys.open);
    assert_eq!(dev_side.stream_keys.open, pop_side.stream_keys.seal);
    assert_ne!(dev_side.stream_keys.seal, dev_side.stream_keys.open);
    // Keys never show in logs.
    assert!(!format!("{dev_side:?}").contains(&format!("{:?}", dev_side.stream_keys.seal)));
    assert_eq!(pop_side.peer_static, device.public);
    assert_eq!(dev_side.peer_static, pop.public);
}

#[test]
fn session_id_is_assigned_from_the_device_key() {
    let (device, pop) = pair();
    let mut m1 = [0u8; HANDSHAKE_MAX];
    let (_init, n1) = Initiator::start(&device, &pop.public, 1, &mut m1).unwrap();
    let mut seen = [0u8; 32];
    let mut m2 = [0u8; HANDSHAKE_MAX];
    Responder::respond(
        &pop,
        &m1[..n1],
        |k, _| {
            seen = *k;
            Some(7)
        },
        &mut m2,
    )
    .unwrap();
    assert_eq!(seen, device.public);
}

#[test]
fn wrong_pop_key_is_rejected() {
    let (device, pop) = pair();
    let other = StaticKeypair::generate().unwrap();
    let mut m1 = [0u8; HANDSHAKE_MAX];
    let (_init, n1) = Initiator::start(&device, &other.public, 1, &mut m1).unwrap();
    let mut m2 = [0u8; HANDSHAKE_MAX];
    let r = Responder::respond(&pop, &m1[..n1], |_, _| Some(1), &mut m2);
    assert!(matches!(r, Err(HandshakeError::Rejected)));
}

#[test]
fn tampered_answer_is_rejected() {
    let (device, pop) = pair();
    let mut m1 = [0u8; HANDSHAKE_MAX];
    let (init, n1) = Initiator::start(&device, &pop.public, 1, &mut m1).unwrap();
    let mut m2 = [0u8; HANDSHAKE_MAX];
    let (_, n2) = Responder::respond(&pop, &m1[..n1], |_, _| Some(1), &mut m2).unwrap();
    m2[n2 - 1] ^= 1;
    assert!(matches!(
        init.finish(&m2[..n2]),
        Err(HandshakeError::Rejected)
    ));
}

#[test]
fn garbage_is_rejected_without_panic() {
    let (_, pop) = pair();
    let mut m2 = [0u8; HANDSHAKE_MAX];
    for len in [0usize, 1, 31, 32, 95, 96, 200] {
        let junk = vec![0x5a; len];
        assert!(Responder::respond(&pop, &junk, |_, _| Some(1), &mut m2).is_err());
    }
}

#[test]
fn sessions_get_distinct_keys() {
    let (device, pop) = pair();
    let run = || {
        let mut m1 = [0u8; HANDSHAKE_MAX];
        let (init, n1) = Initiator::start(&device, &pop.public, 1, &mut m1).unwrap();
        let mut m2 = [0u8; HANDSHAKE_MAX];
        let (_, n2) = Responder::respond(&pop, &m1[..n1], |_, _| Some(1), &mut m2).unwrap();
        init.finish(&m2[..n2]).unwrap().keys.tx
    };
    assert_ne!(run(), run());
}

#[test]
fn handshake_mac_key_depends_on_pop_key() {
    let (a, b) = pair();
    assert_ne!(handshake_mac_key(&a.public), handshake_mac_key(&b.public));
    assert_eq!(handshake_mac_key(&a.public), handshake_mac_key(&a.public));
}

#[test]
fn refused_device_gets_no_answer() {
    let (device, pop) = pair();
    let mut m1 = [0u8; HANDSHAKE_MAX];
    let (_init, n1) = Initiator::start(&device, &pop.public, 99, &mut m1).unwrap();
    let mut m2 = [0u8; HANDSHAKE_MAX];
    let mut ts = 0;
    let r = Responder::respond(
        &pop,
        &m1[..n1],
        |_, t| {
            ts = t;
            None
        },
        &mut m2,
    );
    assert!(matches!(r, Err(HandshakeError::Rejected)));
    assert_eq!(ts, 99);
}

#[test]
fn handshake_packets_roundtrip_and_check_the_mac() {
    use tresse_crypto::{HandshakePacket, STAGE_INIT, decode_handshake, encode_handshake};
    let (_, pop) = pair();
    let key = handshake_mac_key(&pop.public);
    let p = HandshakePacket {
        temp_id: 77,
        path_id: 1,
        stage: STAGE_INIT,
        message: b"noise",
    };
    let mut buf = [0u8; 128];
    let n = encode_handshake(&key, &p, &mut buf).unwrap();
    assert_eq!(decode_handshake(&key, &buf[..n]), Some(p));
    let other = handshake_mac_key(&StaticKeypair::generate().unwrap().public);
    assert_eq!(decode_handshake(&other, &buf[..n]), None);
    // The header MAC covers the header; the Noise message authenticates
    // itself (a tampered message fails `respond`/`finish`).
    buf[4] ^= 1;
    assert_eq!(decode_handshake(&key, &buf[..n]), None);
}

#[test]
fn keys_rebuild_and_hex_roundtrip() {
    let k = StaticKeypair::generate().unwrap();
    assert_eq!(StaticKeypair::from_private(k.private).public, k.public);
    let hex = tresse_crypto::to_hex(&k.public);
    assert_eq!(tresse_crypto::from_hex(&hex), Some(k.public));
    assert_eq!(tresse_crypto::from_hex("zz"), None);
    let a: [u8; 16] = tresse_crypto::random().unwrap();
    let b: [u8; 16] = tresse_crypto::random().unwrap();
    assert_ne!(a, b);
}
