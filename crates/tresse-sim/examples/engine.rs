//! The engine on unstable networks: interactive latency, download, bytes
//! spent (ADR 0034).
//!
//! `cargo run --release -p tresse-sim --example engine [seeds] [first seed] [alone]`
//!
//! The real engines at both ends, not a model. The PoP sends the client a
//! call (duplicable), a video (striped, protected), SSH echoes, and on odd
//! seeds a download over a stream that takes all it can get; with `alone`,
//! only the download.

#![allow(clippy::expect_used)]

use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use tresse_adapt::udp::{Mode, Part};
use tresse_core::{Instant, PathConfig, SessionConfig};
use tresse_relay::Datagram;
use tresse_sim::scenario::{self, gap};
use tresse_sim::{CLIENT, POP, Rng, World, WorldConfig};
use tresse_stream::{Addr, Config, Event, Provider, Side, Streams};

/// An interactive packet not there by then counts as this late, ms.
const GIVE_UP: u64 = 5000;
/// Nothing counts before, ms.
const WARM: u64 = 2000;
const SECS: u64 = 60;
/// Largest stream payload.
const CHUNK: usize = 1400;

#[derive(Debug)]
struct Heap;

impl Provider for Heap {
    type Buf = Vec<u8>;
    fn get(&mut self, len: usize) -> Option<Vec<u8>> {
        Some(vec![0; len])
    }
    fn put(&mut self, _b: Vec<u8>) {}
}

type S = Streams<Heap, 4, 16384>;

/// Outcomes and payloads the engine of `host` holds for its streams, then
/// what the streams have to send.
fn pump(w: &mut World, host: usize, s: &mut S) {
    w.with_engine(host, |e, now| {
        {
            let (session, _, _) = e.parts();
            while let Some(o) = session.poll_outcome() {
                s.on_outcome(o.tag, o.acked);
            }
        }
        let got: Vec<Vec<u8>> = e.take_stream_payloads().0.map(|x| x.1).collect();
        for p in got {
            s.on_payload(&p);
        }
        let (session, tx, _) = e.parts();
        let mut buf = [0u8; CHUNK];
        loop {
            let room = session.payload_limit().min(CHUNK);
            if !s.wants_to_send() || !session.can_send_tagged(now, room) {
                return;
            }
            let Some(t) = s.poll_transmit(&mut buf[..room]) else {
                return;
            };
            let (kind, data) = (tresse_proto::PayloadType::STREAM_CLEAR, &buf[..t.len]);
            let sent = if t.urgent {
                session.send_tagged_urgent(now, 9, kind, data, t.tag, tx)
            } else {
                session.send_tagged(now, 9, kind, data, t.tag, tx)
            };
            if sent.is_err() {
                s.on_outcome(t.tag, false);
                return;
            }
        }
    });
}

#[derive(Default, Clone)]
struct Score {
    /// Audio, video, SSH: delays above the best empty link's, µs.
    over: [Vec<u64>; 3],
    /// Those that never came.
    lost: [u64; 3],
    got: u64,
    /// Bytes of the interactive flows, of everything sent by both ends.
    other: u64,
    /// Those that arrived.
    useful: u64,
    wire: u64,
    capacity: u64,
    download: bool,
}

fn run(path: &PathConfig, session: &SessionConfig, (name, n, seed): Job, alone: bool) -> Score {
    let ms = Duration::from_millis;
    let links = scenario::links(name, n, seed, SECS);
    let mut cfg = WorldConfig::new(links.clone(), seed);
    cfg.echo = false;
    cfg.path = path.clone();
    cfg.session = session.clone();
    let mut w = World::new(cfg).expect("a world");
    let stream = Config {
        window: 4 << 20,
        max_payload: CHUNK,
    };
    let mut client = S::new(Side::Initiator, stream.clone(), Heap).expect("streams");
    let mut pop = S::new(Side::Responder, stream, Heap).expect("streams");
    let download = seed % 2 == 1;
    let mut score = Score {
        download,
        ..Score::default()
    };
    let id = client.open(Addr::v4([192, 0, 2, 1], 443)).expect("open");
    if download {
        client.write(id, b"GET").expect("write");
    }
    let mut peer = None;
    let data = vec![0x5a; 64 * 1024];
    let mut sink = vec![0u8; 256 * 1024];
    let remote: SocketAddr = SocketAddr::from(([192, 0, 2, 1], 3478));
    let mut talk = Rng::new(seed ^ 0x55aa);
    let mut next_key = 100;
    // Sending time of every packet of each interactive flow.
    let mut sent: [Vec<u64>; 3] = Default::default();
    for t in 0..SECS * 1000 {
        let at = w.at(ms(t));
        w.run_until(at);
        let mut new: Vec<(usize, Mode, usize)> = Vec::new();
        if t % 20 == 0 && !alone {
            new.push((0, Mode::Rt, 160));
        }
        if t % 33 == 5 && !alone {
            new.extend([(1, Mode::Stripe, 1100); 8]);
        }
        if t == next_key && !alone {
            new.push((2, Mode::Rt, 100));
            next_key = t + gap(&mut talk, 200);
        }
        for (k, mode, len) in new {
            let mut payload = vec![0u8; len];
            payload[..4].copy_from_slice(&(sent[k].len() as u32).to_be_bytes());
            sent[k].push(t);
            score.other += len as u64 * u64::from(t > WARM);
            w.send(
                POP,
                Datagram {
                    flow: k as u32 + 1,
                    remote,
                    mode,
                    seq: 0,
                    ttl: 64,
                    part: Part::Whole,
                    fec: mode == Mode::Stripe,
                    payload,
                },
            );
        }
        if download {
            if let Some(p) = peer {
                while pop.write(p, &data).unwrap_or(0) == data.len() {}
            }
            pump(&mut w, CLIENT, &mut client);
            pump(&mut w, POP, &mut pop);
            while let Some(e) = pop.poll_event() {
                if let Event::Opened { stream, .. } = e {
                    peer = Some(stream);
                }
            }
            while client.poll_event().is_some() {}
            loop {
                let got = client.read(id, &mut sink).unwrap_or(0);
                if got == 0 {
                    break;
                }
                score.got += got as u64 * u64::from(t > WARM);
            }
        }
        if t > WARM {
            score.capacity += links.iter().map(|l| l.capacity_kbps(ms(t))).sum::<u64>() / 8;
        }
        if t == WARM {
            score.wire = wire(&w, n);
        }
    }
    let end = w.at(ms(SECS * 1000));
    w.run_until(end);
    score.wire = wire(&w, n) - score.wire;
    let zero = w.at(Duration::ZERO);
    let mut arrived: [Vec<Option<Instant>>; 3] = [0, 1, 2].map(|k| vec![None; sent[k].len()]);
    for (at, d) in w.received(CLIENT) {
        let i = u32::from_be_bytes([d.payload[0], d.payload[1], d.payload[2], d.payload[3]]);
        let first = &mut arrived[d.flow as usize - 1][i as usize];
        if first.is_none() && sent[d.flow as usize - 1][i as usize] > WARM {
            score.useful += d.payload.len() as u64;
        }
        first.get_or_insert(*at);
    }
    for k in 0..3 {
        for (&t, at) in sent[k].iter().zip(&arrived[k]) {
            // The end of the run is no fault of the last packets.
            if t <= WARM || t + GIVE_UP > SECS * 1000 {
                continue;
            }
            let Some(best) = links.iter().filter_map(|l| l.empty_delay(ms(t))).min() else {
                continue;
            };
            let took = at.map_or(ms(GIVE_UP), |a| a.saturating_since(zero + ms(t)));
            let over = took.min(ms(GIVE_UP)).saturating_sub(best);
            score.over[k].push(over.as_micros() as u64);
            score.lost[k] += u64::from(at.is_none());
        }
    }
    score
}

/// Bytes both ends put on the links.
fn wire(w: &World, n: usize) -> u64 {
    (0..n)
        .map(|i| w.link_stats(i, CLIENT).bytes + w.link_stats(i, POP).bytes)
        .sum()
}

type Job = (&'static str, usize, u64);

fn all(path: &PathConfig, session: &SessionConfig, jobs: &[Job], alone: bool) -> Vec<Score> {
    let next = AtomicUsize::new(0);
    let cores = std::thread::available_parallelism().map_or(4, |c| c.get());
    let mut out = vec![Score::default(); jobs.len()];
    let parts: Vec<Vec<(usize, Score)>> = std::thread::scope(|sc| {
        let hs: Vec<_> = (0..cores)
            .map(|_| {
                // Engines are built on the stack before they are boxed.
                let thread = std::thread::Builder::new().stack_size(64 << 20);
                let work = || {
                    let mut mine = Vec::new();
                    loop {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        let Some(&job) = jobs.get(i) else {
                            return mine;
                        };
                        mine.push((i, run(path, session, job, alone)));
                    }
                };
                thread.spawn_scoped(sc, work).expect("a thread")
            })
            .collect();
        hs.into_iter()
            .map(|h| h.join().expect("a run failed"))
            .collect()
    });
    for (i, s) in parts.into_iter().flatten() {
        out[i] = s;
    }
    out
}

const HEAD: &str = "| mean over the best link, ms: audio / video / ssh | p99 | over 150 ms, per 10 000 | never came, per 10 000 | download, % of capacity | with what else arrived | sent beyond what arrived, kB/s |\n|---|---|---|---|---|---|---|---|";

fn row(label: &str, scores: &[Score]) {
    let runs = scores.len().max(1) as f64;
    let three = |f: &dyn Fn(usize) -> f64| [0, 1, 2].map(|k| format!("{:.0}", f(k))).join(" / ");
    // Every run weighs the same in the means; the tails pool all packets.
    let mean = three(&|k| {
        let of = |s: &Score| {
            s.over[k].iter().sum::<u64>() as f64 / 1000.0 / s.over[k].len().max(1) as f64
        };
        scores.iter().map(of).sum::<f64>() / runs
    });
    let pooled = [0, 1, 2].map(|k| {
        let mut v: Vec<u64> = scores.iter().flat_map(|s| s.over[k].clone()).collect();
        v.sort_unstable();
        v
    });
    let p99 = three(&|k| {
        let v = &pooled[k];
        v.get(v.len() * 99 / 100).copied().unwrap_or(0) as f64 / 1000.0
    });
    let late = three(&|k| {
        let v = &pooled[k];
        v.iter().filter(|&&x| x > 150_000).count() as f64 * 1e4 / v.len().max(1) as f64
    });
    let lost = three(&|k| {
        let n = pooled[k].len().max(1) as f64;
        scores.iter().map(|s| s.lost[k]).sum::<u64>() as f64 * 1e4 / n
    });
    let share = |f: &dyn Fn(&Score) -> u64| {
        let of = |s: &Score| f(s) as f64 * 100.0 / s.capacity.max(1) as f64;
        let v: Vec<f64> = scores.iter().filter(|s| s.download).map(of).collect();
        v.iter().sum::<f64>() / v.len().max(1) as f64
    };
    let extra = scores
        .iter()
        .map(|s| s.wire.saturating_sub(s.got + s.other) as f64 / 1000.0 / (SECS - 2) as f64)
        .sum::<f64>();
    println!(
        "| {label} | {mean} | {p99} | {late} | {lost} | {:.1} | {:.1} | {:.1} |",
        share(&|s| s.got),
        share(&|s| s.got + s.useful),
        extra / runs
    );
}

fn main() {
    let arg = |i: usize| std::env::args().nth(i).and_then(|a| a.parse::<u64>().ok());
    let (seeds, first) = (arg(1).unwrap_or(4), arg(2).unwrap_or(1));
    let alone = std::env::args().nth(3).is_some_and(|a| a == "alone");
    let mut base = (PathConfig::default(), SessionConfig::default());
    // Settings of the silence law, to sweep them (ADR 0034).
    let knob = |n: &str, d: u32| {
        std::env::var(n)
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(d)
    };
    let c = &mut base.0;
    c.suspect_pct = knob("SUSPECT", c.suspect_pct);
    c.silence_prior_pct = knob("PRIOR", c.silence_prior_pct);
    c.probe_share = knob("PROBE", c.probe_share);
    let jobs: Vec<Job> = scenario::NAMES
        .iter()
        .flat_map(|&name| {
            [1, 2, 4, 8]
                .into_iter()
                .flat_map(move |n| (first..first + seeds).map(move |s| (name, n, s)))
        })
        .filter(|j| !alone || j.2 % 2 == 1)
        .collect();
    let result = all(&base.0, &base.1, &jobs, alone);
    let pick = |f: &dyn Fn(&Job) -> bool| -> Vec<Score> {
        let kept = jobs.iter().zip(&result).filter(|(j, _)| f(j));
        kept.map(|(_, s)| s.clone()).collect()
    };
    println!(
        "{} runs of {SECS} s per row\n\n| all, 2 links and more {HEAD}",
        jobs.len()
    );
    row("engine", &pick(&|j| j.1 > 1));
    for n in [1, 2, 4, 8] {
        println!("\n| {n} link(s) {HEAD}");
        row("engine", &pick(&|j| j.1 == n));
    }
    for name in scenario::NAMES {
        println!("\n| {name}, 2 links and more {HEAD}");
        row("engine", &pick(&|j| j.0 == name && j.1 > 1));
    }
}
