//! ADR 0023: the delay floor follows clock drift and route changes, and
//! the queue guard never closes every path at once. Before it, striped
//! traffic stopped for ten minutes out of twenty when the two clocks
//! drifted by 50 ppm, and for as long as a delay step of 30 to 60 ms
//! lasted on the only path.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::net::SocketAddr;
use std::time::Duration;

use tresse_adapt::udp::{Mode, Part};
use tresse_relay::Datagram;
use tresse_sim::{CLIENT, LinkSpec, POP, World, WorldConfig};

const LEN: usize = 1200;

fn datagram(flow: u32, mode: Mode, len: usize) -> Datagram {
    Datagram {
        flow,
        remote: SocketAddr::from(([192, 0, 2, 1], 3478)),
        mode,
        seq: 0,
        ttl: 64,
        part: Part::Whole,
        fec: false,
        payload: vec![0u8; len],
    }
}

/// Send `pps` striped datagrams a second from the client for `secs`
/// seconds (and 50 a second of a duplicated call, flow 2); return what
/// the PoP was handed of each flow in every `bucket_ms`.
fn deliveries(w: &mut World, pps: u64, secs: u64, bucket_ms: u64) -> Vec<(u64, u64)> {
    let count = |w: &World, flow: u32| {
        w.received(POP)
            .iter()
            .filter(|(_, d)| d.flow == flow)
            .count() as u64
    };
    let (mut out, mut last) = (Vec::new(), (0, 0));
    let (mut sent, mut called) = (0u64, 0u64);
    for bucket in 1..=secs * 1000 / bucket_ms {
        let end_us = bucket * bucket_ms * 1000;
        loop {
            let (next, next_call) = (sent * 1_000_000 / pps, called * 20_000);
            let t = next.min(next_call);
            if t >= end_us {
                break;
            }
            let at = w.at(Duration::from_micros(t));
            w.run_until(at);
            if next <= next_call {
                w.send(CLIENT, datagram(1, Mode::Stripe, LEN));
                sent += 1;
            } else {
                w.send(CLIENT, datagram(2, Mode::Rt, 160));
                called += 1;
            }
        }
        let at = w.at(Duration::from_micros(end_us));
        w.run_until(at);
        let now = (count(w, 1), count(w, 2));
        out.push((now.0 - last.0, now.1 - last.1));
        last = now;
    }
    out
}

/// Seconds, after the first two, in which less than 90 % of the striped
/// datagrams offered were delivered; and the call's datagrams delivered.
fn skewed(ppm: i64, secs: u64) -> (usize, u64, i64) {
    let mut cfg = WorldConfig::new(vec![LinkSpec::new(10), LinkSpec::new(20)], 1);
    cfg.skew_ppm = ppm;
    let mut w = World::new(cfg).unwrap();
    let per_second = deliveries(&mut w, 300, secs, 1000);
    let short = per_second.iter().skip(2).filter(|s| s.0 < 270).count();
    // What the client reads of the PoP's clock, parts per billion (ADR 0029).
    let read = w.engine(CLIENT).session().peer_clock().skew_ppb();
    (
        short,
        per_second.iter().map(|s| s.1).sum(),
        i64::from(read.unwrap()),
    )
}

#[test]
fn drifting_clocks_do_not_stop_striped_traffic() {
    // 500 ppm: 30 ms of drift, the guard's budget, every minute.
    for ppm in [500, -500] {
        let (short, call, read) = skewed(ppm, 300);
        println!("{ppm} ppm, 5 min: {short} s under 90 %, call {call} of 15000, read {read} ppb");
        assert!(
            (read - ppm * 1000).abs() < 5_000,
            "{ppm} ppm read {read} ppb"
        );
        assert_eq!(short, 0, "{ppm} ppm");
        assert!(call >= 14_985, "{ppm} ppm: call {call}");
    }
}

#[test]
#[cfg_attr(debug_assertions, ignore = "45 simulated minutes: run with --release")]
fn a_crystal_s_drift_does_not_stop_striped_traffic() {
    for ppm in [50, -100] {
        let (short, call, read) = skewed(ppm, 45 * 60);
        println!("{ppm} ppm, 45 min: {short} s under 90 %, call {call} of 135000, read {read} ppb");
        assert!(
            (read - ppm * 1000).abs() < 2_000,
            "{ppm} ppm read {read} ppb"
        );
        assert_eq!(short, 0, "{ppm} ppm");
        assert!(call >= 134_865, "{ppm} ppm: call {call}");
    }
}

/// Milliseconds, during a one-way delay step of `step_ms` from 10 s to
/// 25 s, in which less than 10 % of the offered datagrams arrived; and
/// the share delivered over the run, per thousand.
fn stepped(step_ms: u64, second_path: bool) -> (u64, u64) {
    let (from, to) = (Duration::from_secs(10), Duration::from_secs(25));
    let stepping = LinkSpec::new(20)
        .rate(10_000, 60)
        .step(from, Some(10_000), 20 + step_ms)
        .step(to, Some(10_000), 20);
    let mut links = vec![stepping];
    if second_path {
        links.push(LinkSpec::new(30).rate(10_000, 60));
    }
    let mut cfg = WorldConfig::new(links, 1);
    cfg.echo = false;
    let mut w = World::new(cfg).unwrap();
    // 2.4 Mbit/s.
    let pps = 250;
    let buckets = deliveries(&mut w, pps, 30, 100);
    let dead = buckets
        .iter()
        .enumerate()
        .filter(|(i, b)| (100..250).contains(i) && b.0 * 10 < pps / 10)
        .count() as u64
        * 100;
    let total: u64 = buckets.iter().map(|b| b.0).sum();
    (dead, total * 1000 / (pps * 30))
}

#[test]
fn a_lasting_delay_step_does_not_stop_striped_traffic() {
    for paths in [false, true] {
        for step in [10, 25, 35, 40, 55, 65, 80, 150] {
            let (dead, delivered) = stepped(step, paths);
            println!(
                "{} path(s), +{step} ms for 15 s: {dead} ms under 10 %, {delivered} per thousand",
                1 + usize::from(paths)
            );
            assert!(dead <= 500, "+{step} ms: {dead} ms without delivery");
            assert!(delivered >= 950, "+{step} ms: {delivered} per thousand");
        }
    }
}
