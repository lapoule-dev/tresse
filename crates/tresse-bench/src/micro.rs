//! Micro-benchmarks of the per-packet work (roadmap 10a): the I/O-free core,
//! classification and crypto, without sockets or a runtime.
//!
//! Each case runs for a fixed wall time and reports nanoseconds per packet,
//! packets per second and the equivalent throughput at the case's packet
//! size. Session cases pair two sessions in memory under a virtual clock:
//! data goes one way, feedback the other, as on a real link, so the cost of
//! acknowledgements and timers is included and amortised per data packet.
//!
//! Wall time depends on the machine; for regression tracking, run a case
//! under `valgrind --tool=callgrind` and compare instruction counts
//! (`bench/profile.sh`).

use std::hint::black_box;
use std::time::{Duration as StdDuration, Instant as StdInstant};

use serde::Serialize;
use tresse_adapt::{Classifier, Policy};
use tresse_core::{
    Deliver, Delivery, Instant, PathConfig, PathMeta, PathState, Role, Session, SessionConfig,
    SessionKeys, Transmit,
};
use tresse_crypto::{
    CryptoModule, NullModule, Opened, Sealed, StaticKeypair, StreamCipher, StreamKeys, WgEmbedded,
};
use tresse_proto::mac::MacKey;
use tresse_proto::{Class, PayloadType};

/// One measured case.
#[derive(Debug, Clone, Serialize)]
pub struct CaseResult {
    pub name: String,
    pub bytes: usize,
    pub packets: u64,
    pub ns_per_packet: f64,
    pub mpps: f64,
    pub gbps: f64,
}

/// Datagrams one session call produced, in a reused arena.
#[derive(Default)]
struct Wire {
    buf: Vec<u8>,
    items: Vec<(u8, usize, usize)>,
}

impl Transmit for Wire {
    fn transmit(&mut self, path_id: u8, datagram: &[u8]) {
        let start = self.buf.len();
        self.buf.extend_from_slice(datagram);
        self.items.push((path_id, start, datagram.len()));
    }
}

impl Wire {
    fn clear(&mut self) {
        self.buf.clear();
        self.items.clear();
    }
}

#[derive(Default)]
struct Sink {
    packets: u64,
    bytes: u64,
}

impl Deliver for Sink {
    fn deliver(&mut self, d: Delivery<'_>) {
        self.packets += 1;
        self.bytes += d.payload.len() as u64;
    }
}

/// As the hosts run it, with a stash for reinjection (ADR 0013).
type Host = Session<8, 1024, 32, Box<[u8]>>;

fn stash() -> Box<[u8]> {
    vec![0u8; tresse_core::HOST_STASH].into_boxed_slice()
}

/// Two sessions joined in memory: client sends, PoP receives and answers.
struct Pair {
    client: Box<Host>,
    pop: Box<Host>,
    now: Instant,
    to_pop: Wire,
    to_client: Wire,
    pop_sink: Sink,
    client_sink: Sink,
}

impl Pair {
    fn new(paths: u8, session: SessionConfig) -> Self {
        let k1 = MacKey([1; 16]);
        let k2 = MacKey([2; 16]);
        let now = Instant::from_micros(10_000_000);
        let mut client = Box::new(
            Session::new(
                Role::Initiator,
                7,
                SessionKeys {
                    tx: k1.clone(),
                    rx: k2.clone(),
                },
                [3; 16],
                PathConfig::default(),
                session.clone(),
            )
            .with_stash(stash()),
        );
        let pop = Box::new(
            Session::new(
                Role::Responder,
                7,
                SessionKeys { tx: k2, rx: k1 },
                [4; 16],
                PathConfig::default(),
                session,
            )
            .with_stash(stash()),
        );
        for id in 0..paths {
            let _ = client.add_path(
                now,
                id,
                PathMeta {
                    carrier: 208_000 + u32::from(id),
                    backup: false,
                },
            );
        }
        let mut p = Self {
            client,
            pop,
            now,
            to_pop: Wire::default(),
            to_client: Wire::default(),
            pop_sink: Sink::default(),
            client_sink: Sink::default(),
        };
        // Validate and warm the paths up.
        for _ in 0..2_000 {
            p.tick(StdDuration::from_millis(1));
            let active = p
                .client
                .paths()
                .filter(|x| x.state() == PathState::Active)
                .count();
            if active == usize::from(paths) && p.client.paths().all(|x| x.usable_for(Class::Rt)) {
                break;
            }
        }
        p
    }

    /// Deliver everything in flight both ways (zero-delay links).
    fn exchange(&mut self) {
        for _ in 0..4 {
            if self.to_pop.items.is_empty() && self.to_client.items.is_empty() {
                return;
            }
            let wire = std::mem::take(&mut self.to_pop);
            for &(_, s, l) in &wire.items {
                if let Some(d) = wire.buf.get(s..s + l) {
                    let _ =
                        self.pop
                            .on_datagram(self.now, d, &mut self.to_client, &mut self.pop_sink);
                }
            }
            self.to_pop = wire;
            self.to_pop.clear();
            let wire = std::mem::take(&mut self.to_client);
            for &(_, s, l) in &wire.items {
                if let Some(d) = wire.buf.get(s..s + l) {
                    let _ = self.client.on_datagram(
                        self.now,
                        d,
                        &mut self.to_pop,
                        &mut self.client_sink,
                    );
                }
            }
            self.to_client = wire;
            self.to_client.clear();
        }
    }

    /// Advance the virtual clock and run both sides' timers.
    fn tick(&mut self, by: StdDuration) {
        self.now = self.now + by;
        self.client.on_timeout(self.now, &mut self.to_pop);
        self.pop.on_timeout(self.now, &mut self.to_client);
        self.exchange();
    }
}

/// Run `step` (which processes `per_step` packets) for about `budget`.
fn timed(budget: StdDuration, per_step: u64, mut step: impl FnMut()) -> (u64, StdDuration) {
    // Warm-up.
    for _ in 0..64 {
        step();
    }
    let start = StdInstant::now();
    let mut packets = 0u64;
    while start.elapsed() < budget {
        for _ in 0..64 {
            step();
        }
        packets += 64 * per_step;
    }
    (packets, start.elapsed())
}

fn result(name: &str, bytes: usize, packets: u64, took: StdDuration) -> CaseResult {
    let secs = took.as_secs_f64().max(1e-9);
    let pps = packets as f64 / secs;
    CaseResult {
        name: name.to_owned(),
        bytes,
        packets,
        ns_per_packet: 1e9 / pps,
        mpps: pps / 1e6,
        gbps: pps * bytes as f64 * 8.0 / 1e9,
    }
}

/// Bulk through a session pair: `batch` packets every virtual millisecond.
fn session_bulk(
    budget: StdDuration,
    paths: u8,
    bytes: usize,
    cfg: SessionConfig,
) -> (u64, StdDuration) {
    let mut p = Pair::new(paths, cfg);
    let payload = vec![0x45u8; bytes];
    let batch = 16u64;
    let mut flow = 0u16;
    timed(budget, batch, || {
        for _ in 0..batch {
            flow = flow.wrapping_add(1) & 0x3f;
            let _ = p.client.send(
                p.now,
                Class::Bulk,
                flow,
                PayloadType::IP,
                black_box(&payload),
                &mut p.to_pop,
            );
        }
        p.exchange();
        p.tick(StdDuration::from_micros(250));
    })
}

/// Interactive packets (duplicated on two paths).
fn session_rt(budget: StdDuration, bytes: usize) -> (u64, StdDuration) {
    let mut p = Pair::new(2, SessionConfig::default());
    let payload = vec![0x45u8; bytes];
    timed(budget, 4, || {
        for _ in 0..4 {
            let _ = p.client.send(
                p.now,
                Class::Rt,
                1,
                PayloadType::IP,
                black_box(&payload),
                &mut p.to_pop,
            );
        }
        p.exchange();
        p.tick(StdDuration::from_micros(250));
    })
}

/// An IPv4/TCP packet of `len` bytes.
fn tcp_packet(len: usize) -> Vec<u8> {
    let mut p = vec![0u8; len.max(40)];
    p[0] = 0x45;
    let total = u16::try_from(p.len()).unwrap_or(u16::MAX).to_be_bytes();
    p[2..4].copy_from_slice(&total);
    p[8] = 64;
    p[9] = 6;
    p[12..16].copy_from_slice(&[10, 77, 0, 2]);
    p[16..20].copy_from_slice(&[192, 0, 2, 2]);
    p[20..22].copy_from_slice(&40_000u16.to_be_bytes());
    p[22..24].copy_from_slice(&5201u16.to_be_bytes());
    p
}

fn classify(budget: StdDuration, bytes: usize) -> (u64, StdDuration) {
    let c = Classifier::new([9; 16], Policy::Rules);
    let pkt = tcp_packet(bytes);
    timed(budget, 1, || {
        black_box(c.classify(black_box(&pkt)));
    })
}

fn null_crypto(budget: StdDuration, bytes: usize) -> (u64, StdDuration) {
    let mut m = NullModule;
    let pkt = tcp_packet(bytes);
    let (mut a, mut b) = (vec![0u8; 2048], vec![0u8; 2048]);
    timed(budget, 1, || {
        if let Ok(Sealed::Payload(n)) = m.seal(black_box(&pkt), &mut a) {
            let _ = black_box(m.open(&a[..n], &mut b));
        }
    })
}

/// WireGuard seal on one side and open on the other, after a handshake.
fn wg_crypto(budget: StdDuration, bytes: usize) -> Option<(u64, StdDuration)> {
    let a = StaticKeypair::generate().ok()?;
    let b = StaticKeypair::generate().ok()?;
    let mut dev = WgEmbedded::new(a.private, b.public, None, None, 1);
    let mut pop = WgEmbedded::new(b.private, a.public, None, None, 2);
    let pkt = tcp_packet(bytes);
    let (mut x, mut y) = (vec![0u8; 2048], vec![0u8; 2048]);
    // Handshake: initiation, response, then the queued frame.
    let Ok(Sealed::Handshake(n)) = dev.seal(&pkt, &mut x) else {
        return None;
    };
    let Ok(Opened::Reply(n)) = pop.open(&x[..n], &mut y) else {
        return None;
    };
    let _ = dev.open(&y[..n], &mut x);
    while let Ok(Sealed::Payload(n)) | Ok(Sealed::Handshake(n)) = dev.drain(&mut x) {
        let _ = pop.open(&x[..n], &mut y);
    }
    Some(timed(budget, 1, || {
        if let Ok(Sealed::Payload(n)) = dev.seal(black_box(&pkt), &mut x) {
            let _ = black_box(pop.open(&x[..n], &mut y));
        }
    }))
}

/// The streams' and relayed datagrams' AEAD (ADR 0010): seal on one side,
/// open on the other.
fn stream_crypto(budget: StdDuration, bytes: usize) -> (u64, StdDuration) {
    let mut a = StreamCipher::new(&StreamKeys {
        seal: [1; 32],
        open: [2; 32],
    });
    let b = StreamCipher::new(&StreamKeys {
        seal: [2; 32],
        open: [1; 32],
    });
    let pkt = tcp_packet(bytes);
    let (mut x, mut y) = (vec![0u8; 2048], vec![0u8; 2048]);
    timed(budget, 1, || {
        if let Ok(n) = a.seal_datagram(black_box(&pkt), &mut x) {
            let _ = black_box(b.open_datagram(PayloadType::DATAGRAM, &x[..n], &mut y));
        }
    })
}

/// Every case, or those whose name contains `only`.
pub fn run(budget_ms: u64, only: Option<&str>) -> Vec<CaseResult> {
    let budget = StdDuration::from_millis(budget_ms);
    let want = |n: &str| only.is_none_or(|o| n.contains(o));
    let mut out = Vec::new();
    let no_stripe = SessionConfig::default();
    let cases: [(&str, usize); 8] = [
        ("core/bulk-1400-1path", 1400),
        ("core/bulk-1400-2paths", 1400),
        ("core/rt-160-dup", 160),
        ("adapt/classify-1400", 1400),
        ("crypto/null-1400", 1400),
        ("crypto/wireguard-1400", 1400),
        ("crypto/stream-1400", 1400),
        ("crypto/stream-160", 160),
    ];
    for (name, bytes) in cases {
        if !want(name) {
            continue;
        }
        let r = match name {
            "core/bulk-1400-1path" => Some(session_bulk(budget, 1, bytes, no_stripe.clone())),
            "core/bulk-1400-2paths" => Some(session_bulk(budget, 2, bytes, no_stripe.clone())),
            "core/rt-160-dup" => Some(session_rt(budget, bytes)),
            "adapt/classify-1400" => Some(classify(budget, bytes)),
            "crypto/null-1400" => Some(null_crypto(budget, bytes)),
            "crypto/wireguard-1400" => wg_crypto(budget, bytes),
            "crypto/stream-1400" | "crypto/stream-160" => Some(stream_crypto(budget, bytes)),
            _ => None,
        };
        if let Some((packets, took)) = r {
            out.push(result(name, bytes, packets, took));
        }
    }
    out
}

/// Markdown table of results.
pub fn render(rs: &[CaseResult]) -> String {
    let mut s =
        String::from("| Case | Bytes | ns / packet | Mpps | Gbit/s |\n|---|---|---|---|---|\n");
    for r in rs {
        s.push_str(&format!(
            "| {} | {} | {:.0} | {:.2} | {:.2} |\n",
            r.name, r.bytes, r.ns_per_packet, r.mpps, r.gbps
        ));
    }
    s
}
