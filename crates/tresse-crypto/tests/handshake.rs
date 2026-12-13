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
    let (init, n1) = Initiator::start(&device, &pop.public, &mut m1).unwrap();
    let mut m2 = [0u8; HANDSHAKE_MAX];
    let (pop_side, n2) = Responder::respond(&pop, &m1[..n1], |_| 0xdead_beef, &mut m2).unwrap();
    let dev_side = init.finish(&m2[..n2]).unwrap();

    assert_eq!(dev_side.session_id, 0xdead_beef);
    assert_eq!(pop_side.session_id, 0xdead_beef);
    assert_eq!(dev_side.keys.tx, pop_side.keys.rx);
    assert_eq!(dev_side.keys.rx, pop_side.keys.tx);
    assert_ne!(dev_side.keys.tx, dev_side.keys.rx);
    assert_eq!(pop_side.peer_static, device.public);
    assert_eq!(dev_side.peer_static, pop.public);
}

#[test]
fn session_id_is_assigned_from_the_device_key() {
    let (device, pop) = pair();
    let mut m1 = [0u8; HANDSHAKE_MAX];
    let (_init, n1) = Initiator::start(&device, &pop.public, &mut m1).unwrap();
    let mut seen = [0u8; 32];
    let mut m2 = [0u8; HANDSHAKE_MAX];
    Responder::respond(
        &pop,
        &m1[..n1],
        |k| {
            seen = *k;
            7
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
    let (_init, n1) = Initiator::start(&device, &other.public, &mut m1).unwrap();
    let mut m2 = [0u8; HANDSHAKE_MAX];
    let r = Responder::respond(&pop, &m1[..n1], |_| 1, &mut m2);
    assert!(matches!(r, Err(HandshakeError::Rejected)));
}

#[test]
fn tampered_answer_is_rejected() {
    let (device, pop) = pair();
    let mut m1 = [0u8; HANDSHAKE_MAX];
    let (init, n1) = Initiator::start(&device, &pop.public, &mut m1).unwrap();
    let mut m2 = [0u8; HANDSHAKE_MAX];
    let (_, n2) = Responder::respond(&pop, &m1[..n1], |_| 1, &mut m2).unwrap();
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
        assert!(Responder::respond(&pop, &junk, |_| 1, &mut m2).is_err());
    }
}

#[test]
fn sessions_get_distinct_keys() {
    let (device, pop) = pair();
    let run = || {
        let mut m1 = [0u8; HANDSHAKE_MAX];
        let (init, n1) = Initiator::start(&device, &pop.public, &mut m1).unwrap();
        let mut m2 = [0u8; HANDSHAKE_MAX];
        let (_, n2) = Responder::respond(&pop, &m1[..n1], |_| 1, &mut m2).unwrap();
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
