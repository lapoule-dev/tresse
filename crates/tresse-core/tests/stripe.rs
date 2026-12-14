//! Aggregation of one flow over several paths (ADR 0009).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod sim;

use sim::*;
use tresse_core::{PathConfig, SessionConfig};
use tresse_proto::Class;

fn capped(delay_ms: u64, kbps: u64, carrier: u32) -> Link {
    let mut l = Link::new(delay_ms, carrier);
    l.rate_kbps = kbps;
    l
}

/// Goodput of flow 9 at the PoP over the last `secs` seconds, kbit/s, and
/// whether its payloads arrived in sending order.
fn goodput(w: &World, from: tresse_core::Instant) -> (u64, bool) {
    let mut bytes = 0u64;
    let mut last = None;
    let mut ordered = true;
    for r in w.pop_received() {
        if r.flow_label != 9 || r.at < from {
            continue;
        }
        bytes += r.payload.len() as u64;
        let n = u32::from_be_bytes(r.payload[..4].try_into().unwrap());
        if last.is_some_and(|l| n <= l) {
            ordered = false;
        }
        last = Some(n);
    }
    let secs = (w.now - from).as_millis() as u64;
    (bytes * 8 / secs.max(1), ordered)
}

fn greedy(w: &mut World, _: u64) {
    for _ in 0..5 {
        w.client_send(Class::Bulk, 9, 1200); // 48 Mbit/s offered
    }
}

#[test]
fn one_flow_uses_both_links_in_order() {
    // 20 Mbit/s at 10 ms and 10 Mbit/s at 30 ms: 30 Mbit/s in all.
    let links = vec![capped(10, 20_000, 1), capped(30, 10_000, 2)];
    let mut w = World::new(links, PathConfig::default());
    w.run(ms(500), |_, _| {});
    w.run(ms(2000), greedy);
    let from = w.now;
    w.run(ms(2000), greedy);
    let (kbps, ordered) = goodput(&w, from);
    let st = w.pop.reorder_stats();
    println!("striped goodput {kbps} kbit/s, in order: {ordered}, reorder {st:?}");
    assert!(ordered, "delivered out of order");
    // Payload goodput (headers excluded) over 30 Mbit/s of link capacity.
    assert!(kbps > 24_000, "one flow got {kbps} kbit/s of 30 000");
}

#[test]
fn without_striping_one_flow_stays_on_one_link() {
    let links = vec![capped(10, 20_000, 1), capped(30, 10_000, 2)];
    let mut w = World::new_with(links, PathConfig::default(), SessionConfig {
        stripe: false,
        ..SessionConfig::default()
    });
    w.run(ms(500), |_, _| {});
    w.run(ms(2000), greedy);
    let from = w.now;
    w.run(ms(2000), greedy);
    let (kbps, _) = goodput(&w, from);
    println!("pinned goodput {kbps} kbit/s");
    assert!(kbps < 21_000, "pinned flow got {kbps} kbit/s");
}

#[test]
fn a_too_slow_path_carries_no_striped_packet() {
    // 300 ms more delay than the fast path: beyond max_skew.
    let links = vec![capped(10, 20_000, 1), capped(310, 10_000, 2)];
    let mut w = World::new(links, PathConfig::default());
    w.run(ms(1500), |_, _| {});
    w.run(ms(2000), greedy);
    let on_slow = w
        .pop_received()
        .iter()
        .filter(|r| r.flow_label == 9 && r.path_id == 1)
        .count();
    assert_eq!(on_slow, 0, "{on_slow} striped packets on the slow path");
}
