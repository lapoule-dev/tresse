//! One stream over three unstable mobile links (ADR 0009): the session
//! spreads its payloads over whatever paths work, the streams repair
//! losses and restore order. Measures goodput against the capacity the
//! links offered, and stalls outside common blackouts.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "../../tresse-core/tests/sim/mod.rs"]
mod sim;

use std::time::Duration;

use sim::{Link, Mobile, World};
use tresse_core::PathConfig;
use tresse_proto::Class;
use tresse_stream::{Addr, Config, Event, Provider, Side, Streams};

#[derive(Debug)]
struct Heap;

impl Provider for Heap {
    type Buf = Vec<u8>;
    fn get(&mut self, len: usize) -> Option<Vec<u8>> {
        Some(vec![0; len])
    }
    fn put(&mut self, _b: Vec<u8>) {}
}

type S = Streams<Heap, 16, 16384>;

const MAX_PAYLOAD: usize = 1400;

fn cfg() -> Config {
    Config {
        window: 4 * 1024 * 1024,
        max_payload: MAX_PAYLOAD,
    }
}

/// Hand payloads to the session while it accepts them.
fn transmit(w: &mut World, s: &mut S, to_pop: bool) {
    let mut buf = vec![0u8; MAX_PAYLOAD];
    loop {
        let now = w.now;
        let session = if to_pop { &mut w.client } else { &mut w.pop };
        // No larger than every open path carries whole (ADR 0032), and
        // room is asked for that size: asking for more would leave out a
        // path that carries less.
        let room = session.payload_limit().min(MAX_PAYLOAD);
        if !session.can_send_tagged(now, room) || !s.wants_to_send() {
            return;
        }
        let Some(t) = s.poll_transmit(&mut buf[..room]) else {
            return;
        };
        let urgent = t.urgent && std::env::var("NO_URGENT").is_err();
        if w.send_tagged_with(to_pop, &buf[..t.len], t.tag, urgent)
            .is_err()
        {
            s.on_outcome(t.tag, false);
            return;
        }
    }
}

fn collect(w: &mut World, client: &mut S, pop: &mut S) {
    while let Some(o) = w.client.poll_outcome() {
        client.on_outcome(o.tag, o.acked);
    }
    while let Some(o) = w.pop.poll_outcome() {
        pop.on_outcome(o.tag, o.acked);
    }
    for r in w.take_received(true) {
        if r.class == Class::Stripe {
            pop.on_payload(&r.payload);
        }
    }
    for r in w.take_received(false) {
        if r.class == Class::Stripe {
            client.on_payload(&r.payload);
        }
    }
}

#[derive(Debug)]
struct Report {
    goodput_kbps: u64,
    capacity_kbps: u64,
    /// Mean capacity of the best single link: what one path could offer.
    best_link_kbps: u64,
    longest_stall_ms: u64,
    stall_end_ms: u64,
    /// Time spent in stalls of more than 200 ms, and their number.
    stalled_ms: u64,
    stalls: u64,
    per_second: Vec<(u64, u64)>, // (goodput, capacity) kbit/s
}

/// Bulk transfer for `secs`, upload (`upload`) or download, on `links`.
fn run(links: Vec<(Link, Mobile)>, blackouts: &[(u64, u64)], secs: u64, upload: bool) -> Report {
    run_with(links, blackouts, secs, upload, PathConfig::default())
}

fn run_with(
    links: Vec<(Link, Mobile)>,
    blackouts: &[(u64, u64)],
    secs: u64,
    upload: bool,
    path_cfg: PathConfig,
) -> Report {
    let (links, mobile): (Vec<_>, Vec<_>) = links.into_iter().unzip();
    let mut w = World::new(links, path_cfg);
    w.mobile = mobile.into_iter().map(Some).collect();
    let start = w.now;
    w.blackouts = blackouts
        .iter()
        .map(|&(at, len)| {
            (
                start + Duration::from_millis(at),
                Duration::from_millis(len),
            )
        })
        .collect();
    let mut client = S::new(Side::Initiator, cfg(), Heap).unwrap();
    let mut pop = S::new(Side::Responder, cfg(), Heap).unwrap();
    let id = client.open(Addr::v4([192, 0, 2, 1], 443)).unwrap();
    let chunk = vec![0x5Au8; 64 * 1024];
    let mut peer = None;
    let mut received_ms = vec![0u64; secs as usize * 1000 + 1];
    let mut buf = vec![0u8; 256 * 1024];
    // TRACE=from,to,step (ms) prints the paths and the stream; TRACE alone
    // traces the whole run every 250 ms.
    let trace = std::env::var("TRACE").ok().map(|t| {
        let v: Vec<u64> = t.split(',').filter_map(|x| x.parse().ok()).collect();
        match v[..] {
            [from, to, step] => (from, to, step.max(1)),
            _ => (0, u64::MAX, 250),
        }
    });
    // The PoP answers the open with a byte so the stream exists both ways.
    for ms in 0..secs * 1000 {
        let (writer, wid) = if upload {
            (&mut client, Some(id))
        } else {
            (&mut pop, peer)
        };
        if let Some(wid) = wid {
            while writer.write(wid, &chunk).unwrap_or(0) == chunk.len() {}
        }
        if !upload && peer.is_none() {
            // Open needs one payload to reach the PoP.
            client.write(id, b"GET").unwrap();
        }
        transmit(&mut w, &mut client, true);
        transmit(&mut w, &mut pop, false);
        w.step(Duration::from_millis(1));
        collect(&mut w, &mut client, &mut pop);
        while let Some(e) = pop.poll_event() {
            if let Event::Opened { stream, .. } = e {
                peer = Some(stream);
            }
        }
        while client.poll_event().is_some() {}
        if trace.is_some_and(|(from, to, step)| ms >= from && ms <= to && ms % step == 0) {
            let side = if upload { &w.client } else { &w.pop };
            let paths: Vec<String> = side
                .paths()
                .map(|p| {
                    format!(
                        "{}:{:?} bw{} pace{} cw{}k fl{}k loss{} rtt{}",
                        p.id(),
                        p.state(),
                        p.bandwidth_kbps() / 1000,
                        p.pacing_rate_kbps() / 1000,
                        p.cwnd() / 1024,
                        p.bytes_in_flight() / 1024,
                        p.loss_q16() * 100 / 65536,
                        p.rtt().srtt().as_millis()
                    )
                })
                .collect();
            let links: Vec<String> = w
                .links
                .iter()
                .map(|l| format!("{}{}", if l.up { "U" } else { "D" }, l.rate_kbps / 1000))
                .collect();
            let (wr, wid) = if upload {
                (&mut client, Some(id))
            } else {
                (&mut pop, peer)
            };
            let unacked = wid.and_then(|i| wr.unacked(i).ok()).unwrap_or(0) / 1024;
            println!(
                "{ms} links {links:?} unacked {unacked}k | {}",
                paths.join(" | ")
            );
            if let Some(i) = wid {
                println!("   tx {:?}", wr.state(i));
            }
            let (rd, rid) = if upload {
                (&pop, peer)
            } else {
                (&client, Some(id))
            };
            if let Some(i) = rid {
                println!("   rx {:?}", rd.state(i));
            }
        }
        let (reader, rid) = if upload {
            (&mut pop, peer)
        } else {
            (&mut client, Some(id))
        };
        if let Some(rid) = rid {
            loop {
                let got = reader.read(rid, &mut buf).unwrap_or(0);
                if got == 0 {
                    break;
                }
                received_ms[ms as usize] += got as u64;
            }
        }
    }
    let total: u64 = received_ms.iter().sum();
    let cap = &w.capacity_log;
    let capacity_kbps = cap.iter().sum::<u64>() / cap.len().max(1) as u64;
    // Longest stall: no byte delivered for that long while some link was
    // up (common blackouts excluded), after the first second.
    let mut longest = 0u64;
    let mut run_len = 0u64;
    let mut stall_end = 0u64;
    let (mut stalled_ms, mut stalls) = (0u64, 0u64);
    for (ms, &b) in received_ms.iter().enumerate().skip(1000) {
        let up = cap.get(ms).copied().unwrap_or(0) > 0;
        if b > 0 || !up {
            if run_len > 200 {
                stalled_ms += run_len;
                stalls += 1;
                if std::env::var("STALLS").is_ok() {
                    println!("stall {} ms ending at {ms}", run_len);
                }
            }
            run_len = 0;
        } else {
            run_len += 1;
            if run_len > longest {
                longest = run_len;
                stall_end = ms as u64;
            }
        }
    }
    let per_second = (0..secs as usize)
        .map(|s| {
            let bytes: u64 = received_ms[s * 1000..(s + 1) * 1000].iter().sum();
            let c: u64 = cap[s * 1000..((s + 1) * 1000).min(cap.len())]
                .iter()
                .sum::<u64>()
                / 1000;
            (bytes * 8 / 1000, c)
        })
        .collect();
    let steps = cap.len().max(1) as u64;
    let best_link_kbps = w.link_capacity_sum.iter().max().copied().unwrap_or(0) / steps;
    Report {
        goodput_kbps: total * 8 / secs / 1000,
        capacity_kbps,
        best_link_kbps,
        longest_stall_ms: longest,
        stall_end_ms: stall_end,
        stalled_ms,
        stalls,
        per_second,
    }
}

fn three_links(seed: u64) -> Vec<(Link, Mobile)> {
    [(20_000, 30, 1), (10_000, 45, 2), (6_000, 60, 3)]
        .into_iter()
        .enumerate()
        .map(|(i, (kbps, delay, carrier))| {
            let mut l = Link::new(delay, carrier);
            l.buffer = Duration::from_millis(80);
            let m = Mobile::new(
                kbps,
                delay,
                seed.wrapping_mul(31).wrapping_add(i as u64 * 7919),
            );
            (l, m)
        })
        .collect()
}

fn show(name: &str, r: &Report) {
    println!(
        "{name}: goodput {} kbit/s, mean capacity {} kbit/s ({} %), best single link {} kbit/s, \
         longest stall {} ms (ending at {} ms)",
        r.goodput_kbps,
        r.capacity_kbps,
        r.goodput_kbps * 100 / r.capacity_kbps.max(1),
        r.best_link_kbps,
        r.longest_stall_ms,
        r.stall_end_ms
    );
    let line: Vec<String> = r
        .per_second
        .iter()
        .map(|(g, c)| format!("{}/{}", g / 1000, c / 1000))
        .collect();
    println!("  per second (Mbit/s got/offered): {}", line.join(" "));
}

#[test]
fn upload_over_three_mobile_links() {
    let r = run(three_links(1), &[(20_000, 3_000)], 40, true);
    show("upload", &r);
    check(&r);
}

/// Aggregation must beat the best single link even if that link were used
/// perfectly; most of the offered capacity must be used; and no stall
/// beyond a second and a half while some link works.
fn check(r: &Report) {
    assert!(
        r.goodput_kbps > r.best_link_kbps,
        "goodput {} not above the best single link {}",
        r.goodput_kbps,
        r.best_link_kbps
    );
    assert!(
        r.goodput_kbps * 100 >= r.capacity_kbps * 60,
        "efficiency below 60 %"
    );
    assert!(
        r.longest_stall_ms <= 1500,
        "stall {} ms",
        r.longest_stall_ms
    );
}

#[test]
fn download_over_three_mobile_links() {
    let r = run(three_links(2), &[(25_000, 2_000)], 40, false);
    show("download", &r);
    check(&r);
}

/// Variants of the re-evaluation over several seeds (run with --ignored;
/// NO_URGENT=1 sends head resends without their copy on a second path).
#[test]
#[ignore]
fn reevaluation_matrix() {
    let only_default = std::env::var("ONLY_DEFAULT").is_ok();
    let variants: Vec<(&str, PathConfig)> = vec![
        ("all on", PathConfig::default()),
        (
            "no drop following",
            PathConfig {
                follow_drops: false,
                ..PathConfig::default()
            },
        ),
        (
            "bandwidth window 2 s",
            PathConfig {
                bandwidth_window: Duration::from_secs(2),
                ..PathConfig::default()
            },
        ),
        (
            "bandwidth window 500 ms",
            PathConfig {
                bandwidth_window: Duration::from_millis(500),
                ..PathConfig::default()
            },
        ),
        (
            "no probing",
            PathConfig {
                probe_bytes: 0,
                ..PathConfig::default()
            },
        ),
    ];
    for (name, cfg) in variants
        .into_iter()
        .take(if only_default { 1 } else { usize::MAX })
    {
        let mut eff = Vec::new();
        let (mut stall, mut stalled, mut stalls) = (0, 0, 0);
        for seed in 1..=8u64 {
            for upload in [true, false] {
                // SEED=n and UPLOAD=0|1 run one case of the matrix.
                let pick = |k: &str| std::env::var(k).ok().and_then(|v| v.parse::<u64>().ok());
                if pick("SEED").is_some_and(|n| n != seed)
                    || pick("UPLOAD").is_some_and(|u| (u == 1) != upload)
                {
                    continue;
                }
                let r = run_with(
                    three_links(seed * 10 + u64::from(upload)),
                    &[(20_000, 3_000)],
                    40,
                    upload,
                    cfg.clone(),
                );
                if std::env::var("PER_RUN").is_ok() {
                    println!(
                        "  seed {seed} upload {upload}: longest stall {} ms, {} stalls, {} ms",
                        r.longest_stall_ms, r.stalls, r.stalled_ms
                    );
                }
                eff.push(r.goodput_kbps * 100 / r.capacity_kbps.max(1));
                stall = stall.max(r.longest_stall_ms);
                stalled += r.stalled_ms;
                stalls += r.stalls;
            }
        }
        let mean = eff.iter().sum::<u64>() / eff.len() as u64;
        let runs = eff.len() as u64;
        println!(
            "{name}: efficiency mean {mean} %, min {} %, longest stall {stall} ms, \
             stalls > 200 ms per run {}.{} totalling {} ms",
            eff.iter().min().unwrap(),
            stalls / runs,
            stalls * 10 / runs % 10,
            stalled / runs
        );
    }
}
