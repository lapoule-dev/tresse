//! Striped unreliable payloads (ADR 0016): one flow spread over every path,
//! each payload where it arrives first.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod sim;

use std::time::Duration;

use sim::{Link, World, ms};
use tresse_core::PathConfig;
use tresse_proto::Class;

const LEN: usize = 1200;

fn capped(delay: u64, kbps: u64, carrier: u32) -> Link {
    let mut l = Link::new(delay, carrier);
    l.rate_kbps = kbps;
    l.buffer = ms(60);
    l
}

struct Outcome {
    kbps: u64,
    per_path: [usize; 2],
    /// Payloads that arrived after one sent later.
    reordered: usize,
    /// Longest an out-of-order payload arrived after its successor.
    late: Duration,
}

/// A constant offered load of `per_ms` payloads each millisecond, in
/// `class`, over links of 30 and 15 Mbit/s; measured after a second.
fn offered(class: Class, per_ms: usize) -> Outcome {
    let mut w = World::new(
        vec![capped(15, 30_000, 1), capped(25, 15_000, 2)],
        PathConfig::default(),
    );
    let send = |w: &mut World, _| {
        for _ in 0..per_ms {
            w.client_send(class, 7, LEN);
        }
    };
    w.run(Duration::from_secs(1), send);
    let from = w.now;
    w.run(Duration::from_secs(3), send);
    let got: Vec<_> = w
        .pop_received()
        .iter()
        .filter(|r| r.at >= from && r.class == class)
        .collect();
    let kbps = got.len() as u64 * LEN as u64 * 8 / 3 / 1000;
    let mut per_path = [0; 2];
    for r in &got {
        per_path[usize::from(r.path_id)] += 1;
    }
    // Reordering as the relay's receiver sees it: by payload number.
    let mut reordered = 0;
    let mut late = Duration::ZERO;
    let mut highest: Option<(u32, tresse_core::Instant)> = None;
    for r in &got {
        let n = u32::from_be_bytes(r.payload[..4].try_into().unwrap());
        match highest {
            Some((h, at)) if n < h => {
                reordered += 1;
                late = late.max(r.at.saturating_since(at));
            }
            _ => highest = Some((n, r.at)),
        }
    }
    Outcome {
        kbps,
        per_path,
        reordered,
        late,
    }
}

#[test]
fn a_striped_flow_goes_beyond_its_best_link() {
    // 38.4 Mbit/s offered: more than the 30 Mbit/s link carries.
    let stripe = offered(Class::Stripe, 4);
    let bulk = offered(Class::Bulk, 4);
    println!(
        "stripe {} kbit/s per path {:?}, reordered {} (late up to {:?}); \
         bulk {} kbit/s per path {:?}",
        stripe.kbps, stripe.per_path, stripe.reordered, stripe.late, bulk.kbps, bulk.per_path
    );
    assert!(stripe.kbps > 34_000, "striped: {} kbit/s", stripe.kbps);
    assert!(stripe.per_path[0] > 0 && stripe.per_path[1] > 0);
    // A bulk flow keeps to one path: it cannot pass the best link.
    assert!(bulk.kbps < 30_500, "bulk: {} kbit/s", bulk.kbps);
    // Earliest-arrival choice keeps reordering to about the delay gap of
    // the paths (10 ms one way), plus queueing.
    assert!(stripe.late < ms(80), "late by {:?}", stripe.late);
}

/// Two equal links and a load neither carries alone: the second path,
/// which got next to nothing while idle, must not be judged on what it was
/// given (a delivery rate limited by the sender, not by the link).
#[test]
fn an_idle_path_is_not_judged_on_what_it_was_given() {
    let mut w = World::new(
        vec![capped(5, 4_000, 1), capped(25, 4_000, 2)],
        PathConfig::default(),
    );
    // 6 Mbit/s: 1200 bytes five times every 8 ms, held in a sender queue
    // while the paths' windows and pacing refuse them, as the relay's
    // ingress queue does.
    let backlog = core::cell::Cell::new(0u64);
    let send = |w: &mut World, i: u64| {
        if i % 8 < 5 {
            backlog.set(backlog.get() + 1);
        }
        while backlog.get() > 0 {
            let now = w.now;
            w.client.set_stripe_backlog(backlog.get() * LEN as u64);
            if !w.client.stripe_ready(now, LEN) {
                break;
            }
            w.client_send(Class::Stripe, 7, LEN);
            backlog.set(backlog.get() - 1);
        }
    };
    w.run(Duration::from_secs(1), send);
    let lost_start: u64 = w.client.paths().map(|p| p.counters().1).sum();
    let n0 = w.pop_received().len();
    w.run(Duration::from_secs(4), send);
    let got = w.pop_received().len() - n0;
    let lost: u64 = w.client.paths().map(|p| p.counters().1).sum::<u64>() - lost_start;
    let per_path: Vec<u64> = w.client.paths().map(|p| p.counters().0).collect();
    println!(
        "first second lost {lost_start}; then delivered {got} of 2500, lost {lost}, acked per path {per_path:?}"
    );
    assert!(got >= 2450, "delivered {got} of 2500");
    assert!(lost < 10, "{lost} lost after the first second");
    assert!(lost_start < 100, "{lost_start} lost in the first second");
}
