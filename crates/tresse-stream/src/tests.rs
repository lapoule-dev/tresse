//! Two stream endpoints over a lossy, reordering in-memory link standing in
//! for the session: every payload is acknowledged or reported lost.

use std::collections::VecDeque;
use std::vec;
use std::vec::Vec;

use super::*;

#[derive(Debug, Default)]
struct Heap;

impl Provider for Heap {
    type Buf = Vec<u8>;
    fn get(&mut self, len: usize) -> Option<Vec<u8>> {
        Some(vec![0; len])
    }
    fn put(&mut self, _buf: Vec<u8>) {}
}

type S = Streams<Heap, 8, 1024>;

fn cfg() -> Config {
    Config {
        window: 128 * 1024,
        max_payload: 1200,
    }
}

/// A link: payloads in flight with their delivery step; a deterministic
/// pseudo-random drop and delay per payload.
struct Link {
    x: u64,
    drop_permille: u64,
    max_delay: u64,
    q: VecDeque<(u64, bool, u32, Vec<u8>)>, // (due, to_b, tag, payload)
}

impl Link {
    fn rand(&mut self) -> u64 {
        self.x ^= self.x << 13;
        self.x ^= self.x >> 7;
        self.x ^= self.x << 17;
        self.x
    }
}

fn pump(a: &mut S, b: &mut S, link: &mut Link, step: u64) {
    let mut buf = [0u8; 1500];
    for (from, to_b) in [(&mut *a, true), (&mut *b, false)] {
        for _ in 0..64 {
            let Some(t) = from.poll_transmit(&mut buf) else {
                break;
            };
            let delay = 1 + link.rand() % link.max_delay.max(1);
            let payload = buf[..t.len].to_vec();
            link.q.push_back((step + delay, to_b, t.tag, payload));
        }
    }
    let due: Vec<_> = {
        let (now, later): (Vec<_>, Vec<_>) = link.q.drain(..).partition(|x| x.0 <= step);
        link.q = later.into();
        now
    };
    for (_, to_b, tag, payload) in due {
        let dropped = link.rand() % 1000 < link.drop_permille;
        let (sender, receiver) = if to_b {
            (&mut *a, &mut *b)
        } else {
            (&mut *b, &mut *a)
        };
        if !dropped {
            receiver.on_payload(&payload);
        }
        sender.on_outcome(tag, !dropped);
    }
}

fn transfer(drop_permille: u64, max_delay: u64, size: usize) {
    let mut a = S::new(Side::Initiator, cfg(), Heap).unwrap();
    let mut b = S::new(Side::Responder, cfg(), Heap).unwrap();
    let mut link = Link {
        x: 0x9E37_79B9_7F4A_7C15,
        drop_permille,
        max_delay,
        q: VecDeque::new(),
    };
    let data: Vec<u8> = (0..size).map(|i| (i * 7 + i / 251) as u8).collect();
    let id = a.open(Addr::v4([192, 0, 2, 1], 443)).unwrap();
    let mut written = 0;
    let mut got = Vec::new();
    let mut back = Vec::new();
    let mut peer = None;
    let mut finished = false;
    let mut closed = [false; 2];
    for step in 0..200_000u64 {
        if written < size {
            written += a.write(id, &data[written..]).unwrap();
            if written == size {
                a.finish(id).unwrap();
            }
        }
        pump(&mut a, &mut b, &mut link, step);
        while let Some(e) = b.poll_event() {
            match e {
                Event::Opened { stream, dst } => {
                    assert_eq!(dst.port, 443);
                    peer = Some(stream);
                    // Echo a short answer, then close our side.
                    b.write(stream, b"ok").unwrap();
                    b.finish(stream).unwrap();
                }
                Event::Readable(s) | Event::Finished(s) => {
                    let mut out = [0u8; 4096];
                    loop {
                        let n = b.read(s, &mut out).unwrap();
                        if n == 0 {
                            break;
                        }
                        got.extend_from_slice(&out[..n]);
                    }
                }
                Event::Closed(_) => closed[1] = true,
                _ => {}
            }
        }
        while let Some(e) = a.poll_event() {
            match e {
                Event::Readable(s) => {
                    let mut out = [0u8; 64];
                    let n = a.read(s, &mut out).unwrap();
                    back.extend_from_slice(&out[..n]);
                }
                Event::Finished(_) => finished = true,
                Event::Closed(_) => closed[0] = true,
                _ => {}
            }
        }
        if closed == [true, true] {
            break;
        }
    }
    assert_eq!(peer, Some(id));
    assert_eq!(got.len(), size, "bytes received");
    assert!(got == data, "bytes intact and in order");
    assert_eq!(back, b"ok");
    assert!(finished);
    assert_eq!(closed, [true, true], "both sides closed");
}

#[test]
fn clean_link() {
    transfer(0, 1, 1_000_000);
}

#[test]
fn loss_and_reordering() {
    transfer(50, 20, 1_000_000);
}

#[test]
fn heavy_loss() {
    transfer(300, 40, 300_000);
}

#[test]
fn refuses_beyond_its_slots() {
    #[derive(Debug)]
    struct Empty;
    impl Provider for Empty {
        type Buf = Vec<u8>;
        fn get(&mut self, _len: usize) -> Option<Vec<u8>> {
            None
        }
        fn put(&mut self, _b: Vec<u8>) {}
    }
    let mut a = S::new(Side::Initiator, cfg(), Heap).unwrap();
    let mut b: Streams<Empty, 8, 1024> = Streams::new(Side::Responder, cfg(), Empty).unwrap();
    let id = a.open(Addr::v4([10, 0, 0, 1], 80)).unwrap();
    a.write(id, b"hello").unwrap();
    let mut buf = [0u8; 1500];
    let t = a.poll_transmit(&mut buf).unwrap();
    b.on_payload(&buf[..t.len]);
    a.on_outcome(t.tag, true);
    let r = b.poll_transmit(&mut buf).unwrap();
    a.on_payload(&buf[..r.len]);
    assert_eq!(
        a.poll_event(),
        Some(Event::Reset {
            stream: id,
            code: REFUSED
        })
    );
}

#[test]
fn only_a_resent_head_is_urgent() {
    let mut a = S::new(Side::Initiator, cfg(), Heap).unwrap();
    let id = a.open(Addr::v4([192, 0, 2, 1], 80)).unwrap();
    a.write(id, &[7u8; 5000]).unwrap();
    let mut buf = [0u8; 1500];
    let mut sent = Vec::new();
    while let Some(t) = a.poll_transmit(&mut buf) {
        assert!(!t.urgent, "a first transmission is never urgent");
        sent.push(t.tag);
    }
    // The second payload is lost: not the head, not urgent.
    a.on_outcome(sent[1], false);
    let t = a.poll_transmit(&mut buf).unwrap();
    assert!(!t.urgent);
    // The first payload, the head, is lost: its resend is urgent.
    a.on_outcome(sent[0], false);
    let t = a.poll_transmit(&mut buf).unwrap();
    assert!(t.urgent);
}
