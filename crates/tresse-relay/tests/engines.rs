//! Two engines wired in memory, in simulated time: a client relays one
//! protected interactive flow to a PoP over two lossy paths (ADR 0020).
//! No thread, socket or clock: every run gives the same packets, so the
//! thresholds are exact and a failure replays.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::net::SocketAddr;
use std::time::Duration;

use tresse_adapt::Policy;
use tresse_adapt::udp::{Mode, Part};
use tresse_core::{Instant, PathConfig, PathMeta, Role, SessionConfig, SessionKeys};
use tresse_crypto::{NullModule, StreamCipher, StreamKeys};
use tresse_proto::mac::MacKey;
use tresse_relay::{Datagram, Engine, EngineConfig};

const CLIENT: usize = 0;
const POP: usize = 1;

fn engine(role: Role) -> Engine<NullModule> {
    let (a, b) = (MacKey([1; 16]), MacKey([2; 16]));
    let keys = if role == Role::Initiator {
        SessionKeys { tx: a, rx: b }
    } else {
        SessionKeys { tx: b, rx: a }
    };
    let mut e = Engine::new(
        EngineConfig {
            role,
            session_id: 12,
            keys,
            seed: [role as u8 + 5; 16],
            label_key: [5; 16],
            policy: Policy::Rules,
            path: PathConfig::default(),
            session: SessionConfig::default(),
        },
        NullModule,
    );
    let (x, y) = ([7u8; 32], [8u8; 32]);
    let sk = if role == Role::Initiator {
        StreamKeys { seal: x, open: y }
    } else {
        StreamKeys { seal: y, open: x }
    };
    e.set_stream_cipher(StreamCipher::new(&sk));
    assert!(e.enable_datagrams());
    e
}

/// A link: fixed one-way delay, and a seeded loss of `loss` per thousand
/// packets each way.
struct Link {
    delay: Duration,
    loss: u64,
    rng: u64,
}

impl Link {
    fn lost(&mut self) -> bool {
        self.rng ^= self.rng << 13;
        self.rng ^= self.rng >> 7;
        self.rng ^= self.rng << 17;
        self.rng % 1000 < self.loss
    }
}

/// A datagram on its way: arrival time, a sequence number that keeps
/// arrivals at the same time in sending order, the host it goes to, bytes.
type Arrival = Reverse<(Instant, u64, usize, Vec<u8>)>;

struct World {
    now: Instant,
    hosts: [Engine<NullModule>; 2],
    links: Vec<Link>,
    queue: BinaryHeap<Arrival>,
    sent: u64,
    delivered: Vec<Datagram>,
}

impl World {
    /// Put what `host` produced on its links.
    fn carry(&mut self, host: usize) {
        let out: Vec<(u8, Vec<u8>)> = self.hosts[host]
            .transmits()
            .iter()
            .map(|(p, b)| (p, b.to_vec()))
            .collect();
        self.hosts[host].clear_transmits();
        for (path, bytes) in out {
            let Some(link) = self.links.get_mut(usize::from(path)) else {
                continue;
            };
            if link.lost() {
                continue;
            }
            self.sent += 1;
            let at = self.now + link.delay;
            self.queue.push(Reverse((at, self.sent, 1 - host, bytes)));
        }
        self.delivered.extend(self.hosts[POP].take_datagrams());
        let _ = self.hosts[CLIENT].take_datagrams().count();
    }

    /// Run every event up to `until`: arrivals and timers, in time order.
    fn run_until(&mut self, until: Instant) {
        loop {
            let next_arrival = self.queue.peek().map(|Reverse((t, ..))| *t);
            let next_timer = [CLIENT, POP]
                .into_iter()
                .filter_map(|h| self.hosts[h].poll_timeout(self.now).map(|t| (t, h)))
                .min();
            let next = [next_arrival, next_timer.map(|(t, _)| t)]
                .into_iter()
                .flatten()
                .min();
            let Some(t) = next.filter(|&t| t <= until) else {
                self.now = until;
                return;
            };
            self.now = self.now.max(t);
            if next_arrival == Some(t) {
                let Reverse((_, _, host, bytes)) = self.queue.pop().unwrap();
                let _ = self.hosts[host].on_datagram(self.now, &bytes);
                self.carry(host);
            } else if let Some((_, h)) = next_timer {
                self.hosts[h].on_timer(self.now);
                self.carry(h);
            }
        }
    }
}

fn world(loss: u64) -> World {
    let links = [(10, 0x9e37_79b9u64), (20, 0x3c6e_f372)]
        .into_iter()
        .map(|(ms, seed)| Link {
            delay: Duration::from_millis(ms),
            loss,
            rng: seed | 1,
        })
        .collect();
    let mut w = World {
        now: Instant::from_micros(0),
        hosts: [engine(Role::Initiator), engine(Role::Responder)],
        links,
        queue: BinaryHeap::new(),
        sent: 0,
        delivered: Vec::new(),
    };
    for id in 0..2u8 {
        let meta = PathMeta {
            carrier: 208_001 + u32::from(id),
            backup: false,
        };
        let now = w.now;
        w.hosts[CLIENT].add_path(now, id, meta).unwrap();
        w.carry(CLIENT);
    }
    w.run_until(Instant::from_micros(500_000));
    w
}

/// A call's media: 50 datagrams a second of 1000 bytes for 10 s, sent
/// striped and protected. Returns how many of the 500 reached the PoP.
fn call(loss: u64, fec: bool) -> usize {
    let mut w = world(loss);
    let start = w.now;
    let remote: SocketAddr = "192.0.2.1:3478".parse().unwrap();
    for i in 0..500u16 {
        let at = start + Duration::from_millis(20 * u64::from(i));
        w.run_until(at);
        let d = Datagram {
            flow: 1,
            remote,
            mode: Mode::Stripe,
            seq: i,
            ttl: 64,
            part: Part::Whole,
            fec,
            payload: vec![i as u8; 1000],
        };
        let now = w.now;
        w.hosts[CLIENT].send_datagram(now, &d);
        w.carry(CLIENT);
    }
    w.run_until(start + Duration::from_secs(11));
    let mut seqs: Vec<u16> = w.delivered.iter().map(|d| d.seq).collect();
    seqs.sort_unstable();
    seqs.dedup();
    assert_eq!(seqs.len(), w.delivered.len(), "a datagram came twice");
    for d in &w.delivered {
        assert_eq!(d.payload, vec![d.seq as u8; 1000]);
    }
    seqs.len()
}

#[test]
fn a_clean_call_arrives_whole() {
    assert_eq!(call(0, false), 500);
    assert_eq!(call(0, true), 500);
}

#[test]
fn repairs_give_back_what_the_paths_lose() {
    let plain = call(30, false);
    let fec = call(30, true);
    // Same seed, same run: these are exact.
    assert_eq!(plain, call(30, false));
    assert_eq!(fec, call(30, true));
    println!("3 % loss: {plain}/500 without FEC, {fec}/500 with");
    assert!(plain < 495, "the paths lost little: {plain}");
    assert!(fec >= 498, "FEC gave back too little: {fec}/500");
}
