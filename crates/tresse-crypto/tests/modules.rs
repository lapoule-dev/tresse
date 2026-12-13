#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use tresse_crypto::{CryptoModule, NullModule, Opened, Sealed, StaticKeypair, WgEmbedded};
use tresse_proto::PayloadType;

/// A minimal IPv4 header so boringtun accepts the inner packet.
fn ipv4(payload: &[u8]) -> Vec<u8> {
    let total = 20 + payload.len();
    let mut p = vec![0u8; total];
    p[0] = 0x45;
    p[2..4].copy_from_slice(&(total as u16).to_be_bytes());
    p[8] = 64;
    p[9] = 17;
    p[12..16].copy_from_slice(&[10, 0, 0, 1]);
    p[16..20].copy_from_slice(&[10, 0, 0, 2]);
    p[20..].copy_from_slice(payload);
    p
}

#[test]
fn null_module_is_identity() {
    let mut m = NullModule;
    let mut out = [0u8; 64];
    assert_eq!(m.payload_type(), PayloadType::IP);
    assert_eq!(m.seal(b"hello", &mut out), Ok(Sealed::Payload(5)));
    assert_eq!(&out[..5], b"hello");
    let mut back = [0u8; 64];
    assert_eq!(m.open(&out[..5], &mut back), Ok(Opened::Frame(5)));
    assert_eq!(&back[..5], b"hello");
    assert!(m.seal(&[0; 65], &mut out).is_err());
}

fn wg_pair() -> (WgEmbedded, WgEmbedded) {
    let a = StaticKeypair::generate().unwrap();
    let b = StaticKeypair::generate().unwrap();
    (
        WgEmbedded::new(a.private, b.public, None, None, 1),
        WgEmbedded::new(b.private, a.public, None, None, 2),
    )
}

#[test]
fn wg_handshake_then_frames_flow_both_ways() {
    let (mut dev, mut pop) = wg_pair();
    assert_eq!(dev.payload_type(), PayloadType::WIREGUARD);
    let frame = ipv4(b"first frame");
    let mut buf = [0u8; 2048];
    let mut out = [0u8; 2048];

    // No session yet: the frame is queued, a handshake initiation goes out.
    let Sealed::Handshake(n) = dev.seal(&frame, &mut buf).unwrap() else {
        panic!("expected a handshake initiation");
    };
    // PoP answers.
    let Opened::Reply(n) = pop.open(&buf[..n], &mut out).unwrap() else {
        panic!("expected a handshake response");
    };
    // Device completes; boringtun may send a keepalive or the queued frame.
    let r = dev.open(&out[..n], &mut buf).unwrap();
    let mut wire = Vec::new();
    if let Opened::Reply(n) = r {
        wire.push(buf[..n].to_vec());
    }
    while let Sealed::Payload(n) = dev.drain(&mut buf).unwrap() {
        wire.push(buf[..n].to_vec());
    }
    let mut delivered = Vec::new();
    for w in &wire {
        if let Opened::Frame(n) = pop.open(w, &mut out).unwrap() {
            delivered.push(out[..n].to_vec());
        }
    }
    assert_eq!(delivered, vec![frame.clone()]);

    // Steady state, both directions.
    let back = ipv4(b"reply");
    let Sealed::Payload(n) = pop.seal(&back, &mut buf).unwrap() else {
        panic!()
    };
    assert_eq!(
        dev.open(&buf[..n], &mut out).unwrap(),
        Opened::Frame(back.len())
    );
    assert_eq!(&out[..back.len()], &back[..]);

    let again = ipv4(b"again");
    let Sealed::Payload(n) = dev.seal(&again, &mut buf).unwrap() else {
        panic!()
    };
    let sealed = buf[..n].to_vec();
    assert_eq!(
        pop.open(&sealed, &mut out).unwrap(),
        Opened::Frame(again.len())
    );

    // A duplicate (the same payload on a second path) is dropped by the replay window.
    assert!(pop.open(&sealed, &mut out).is_err());

    // Tampering is rejected.
    let mut bad = sealed.clone();
    let last = bad.len() - 1;
    bad[last] ^= 1;
    assert!(pop.open(&bad, &mut out).is_err());
}

#[test]
fn wg_rejects_garbage_without_panic() {
    let (_, mut pop) = wg_pair();
    let mut out = [0u8; 2048];
    for len in [1usize, 4, 16, 32, 148, 300] {
        assert!(!matches!(
            pop.open(&vec![0x01; len], &mut out),
            Ok(Opened::Frame(_))
        ));
    }
    assert_eq!(pop.open(&[], &mut out), Ok(Opened::Nothing));
}
