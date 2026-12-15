//! Path judgement under the session's own load: properties of the whole
//! set of paths, over a grid of conditions and several draws.
//!
//! A queue the session fills itself is not a failing path: near capacity,
//! with jitter, with small or deep buffers, a healthy path must stay in
//! service. Moving its load to the others would fill them in turn, and the
//! paths would be declared suspect one after the other (a ping-pong seen
//! in `tresse-sim`, `known_striped_flow_collapses_with_jitter`). A path
//! that really fails must still be found as fast.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod sim;

use sim::{Link, World, ms};
use tresse_core::{Event, PathConfig, PathState};
use tresse_proto::Class;

const LEN: usize = 1200;

#[derive(Debug, Clone, Copy)]
struct Case {
    /// Rate of each path, kbit/s, and one-way delay, ms.
    paths: [(u64, u64); 2],
    /// Offered load, per cent of the paths' total rate.
    load_pct: u64,
    jitter_ms: u64,
    buffer_ms: u64,
    /// The PoP sends the same load back (an echo).
    two_way: bool,
    /// Payloads go in groups of this many at once.
    burst: u64,
    /// A small duplicated flow beside it (160 bytes, 50 a second each
    /// way), as a call or FEC reports.
    rt: bool,
    seed: u64,
}

#[derive(Debug)]
struct Outcome {
    /// Paths taken out of service (Active to Suspect) after the first
    /// second, at either end.
    exits: usize,
    /// Payloads delivered of those offered after the first second, to
    /// the PoP and (two-way) to the client.
    delivered_pct: [u64; 2],
    /// Tail drops to the PoP and to the client.
    tail_drops: [u64; 2],
    /// Of which packets under 300 bytes (feedback, control, calls).
    small_drops: [u64; 2],
}

fn world(c: &Case) -> World {
    let links = c
        .paths
        .iter()
        .enumerate()
        .map(|(i, &(kbps, delay))| {
            let mut l = Link::new(delay, 1 + i as u32);
            l.rate_kbps = kbps;
            l.buffer = ms(c.buffer_ms);
            l.jitter = ms(c.jitter_ms);
            l
        })
        .collect();
    let mut w = World::new(links, PathConfig::default());
    w.seed(c.seed);
    w
}

/// Payloads of `LEN` bytes at `load_pct` of the total rate, striped, for
/// 5 s.
fn run(c: &Case) -> Outcome {
    let mut w = world(c);
    let total: u64 = c.paths.iter().map(|p| p.0).sum();
    // Payloads per second, sent on a credit counted in µs.
    let per_s = total * 1000 * c.load_pct / 100 / (LEN as u64 * 8);
    let per_s = per_s / c.burst.max(1);
    let mut credit = 0u64;
    let mut sent = 0u64;
    let mut exits = 0usize;
    let mut base = [0usize; 2];
    for i in 0..5_000u64 {
        credit += per_s;
        while credit >= 1000 {
            credit -= 1000;
            for _ in 0..c.burst.max(1) {
                w.client_send(Class::Stripe, 7, LEN);
                if c.two_way {
                    w.pop_send(Class::Stripe, 7, LEN);
                }
                if i >= 1000 {
                    sent += 1;
                }
            }
        }
        if c.rt && i % 20 == 0 {
            w.client_send(Class::Rt, 9, 160);
            w.pop_send(Class::Rt, 9, 160);
        }
        if i == 1000 {
            base = [w.pop_received().len(), w.client_received().len()];
        }
        w.step(ms(1));
        for s in [&mut w.client, &mut w.pop] {
            while let Some(e) = s.poll_event() {
                if let Event::Path(t) = e
                    && t.from == PathState::Active
                    && t.to == PathState::Suspect
                    && i >= 1000
                {
                    exits += 1;
                }
            }
        }
    }
    w.run(ms(500), |_, _| {});
    // Distinct payloads: a copy sent again on another path counts once.
    let count = |got: &[sim::Rx], from: usize| {
        got.iter()
            .skip(from)
            .filter(|r| r.class == Class::Stripe)
            .map(|r| r.global_seq)
            .collect::<std::collections::BTreeSet<_>>()
            .len() as u64
    };
    let up = count(w.pop_received(), base[0]);
    let down = if c.two_way {
        count(w.client_received(), base[1])
    } else {
        sent
    };
    Outcome {
        exits,
        delivered_pct: [up * 100 / sent.max(1), down * 100 / sent.max(1)],
        tail_drops: w.tail_drops_dir,
        small_drops: w.tail_drops_small,
    }
}

fn grid() -> Vec<Case> {
    let mut v = Vec::new();
    for paths in [[(4_000, 5), (4_000, 25)], [(30_000, 15), (15_000, 25)]] {
        for load_pct in [70, 80, 90] {
            for jitter_ms in [0, 3, 5] {
                for buffer_ms in [20, 60, 200] {
                    for (two_way, burst, rt) in [(true, 1, true), (true, 4, true)] {
                        for seed in 0..2 {
                            v.push(Case {
                                paths,
                                load_pct,
                                jitter_ms,
                                buffer_ms,
                                two_way,
                                burst,
                                rt,
                                seed,
                            });
                        }
                    }
                }
            }
        }
    }
    v
}

/// Measure the grid (`--ignored --nocapture`, in release).
#[test]
#[ignore = "survey"]
fn survey() {
    for c in grid() {
        let o = run(&c);
        println!(
            "{:?} load {}% jitter {} buffer {} burst {} seed {}: exits {} delivered {:?}% tail drops {:?} (small {:?})",
            c.paths,
            c.load_pct,
            c.jitter_ms,
            c.buffer_ms,
            c.burst,
            c.seed,
            o.exits,
            o.delivered_pct,
            o.tail_drops,
            o.small_drops
        );
    }
}

#[test]
#[ignore = "survey"]
fn isolate() {
    for (two_way, rt) in [(false, false), (true, false), (false, true), (true, true)] {
        for load_pct in [50, 70] {
            for jitter_ms in [0, 3] {
                let c = Case {
                    paths: [(4_000, 5), (4_000, 25)],
                    load_pct,
                    jitter_ms,
                    buffer_ms: 60,
                    two_way,
                    burst: 1,
                    rt,
                    seed: 0,
                };
                let o = run(&c);
                println!("two_way {two_way} rt {rt} load {load_pct} jitter {jitter_ms}: {o:?}");
            }
        }
    }
}
