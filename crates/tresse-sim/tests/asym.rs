//! Two unequal paths, the usual case on the move: 20 Mbit/s at 10 ms and
//! 5 Mbit/s at 60 ms one way, 60 ms of buffer each. One striped flow,
//! echoed, at several loads up to the sum of the two.
//!
//! What is asserted: the share delivered, and that the estimate of the
//! slow path stays a measure of its link. Before the sender marked only
//! the paths that held it (ADR 0024), every refused drain of the ingress
//! queue made each path's next sample count as link-limited: the slow
//! path's estimate fell to what it had carried (26 kbit/s at worst).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::time::Duration;

use tresse_adapt::udp::Mode;
use tresse_sim::app::{Cbr, run_sampled};
use tresse_sim::{CLIENT, LinkSpec, World, WorldConfig};

struct Outcome {
    up: u64,
    round_trip: u64,
    /// Minimum and 10th centile of each path's estimate after 5 s, kbit/s.
    estimate: Vec<(u32, u32)>,
}

fn asym(kbps: u64, secs: u64, seed: u64, jitter_ms: u64) -> Outcome {
    let links = vec![
        LinkSpec::new(10).rate(20_000, 60).jitter(jitter_ms),
        LinkSpec::new(60).rate(5_000, 60).jitter(jitter_ms),
    ];
    let mut w = World::new(WorldConfig::new(links, seed)).unwrap();
    let flow = Cbr {
        flow: 1,
        len: 1200,
        pps: kbps * 1000 / (1200 * 8),
        secs,
        mode: Mode::Stripe,
        fec: false,
    };
    let mut samples: Vec<Vec<u32>> = vec![Vec::new(); 2];
    let r = run_sampled(&mut w, &[flow], Duration::from_millis(100), |w, t| {
        if t < Duration::from_secs(5) {
            return;
        }
        for (i, p) in w.engine(CLIENT).session().paths().enumerate() {
            samples[i].push(p.bandwidth_kbps());
        }
    });
    let (up, round_trip) = r[0].permille();
    let estimate = samples
        .iter_mut()
        .map(|s| {
            s.sort_unstable();
            (s[0], s[s.len() / 10])
        })
        .collect();
    Outcome {
        up,
        round_trip,
        estimate,
    }
}

#[test]
#[cfg_attr(debug_assertions, ignore = "slow in debug: run with --release")]
fn unequal_paths_carry_their_sum() {
    // (offered kbit/s, jitter ms, seeds, floor up, floor round trip), per mille.
    let cases = [
        (10_000, 0, 1, 995, 995),
        (15_000, 0, 1, 995, 990),
        (19_000, 0, 1, 985, 985),
        (22_000, 0, 1, 970, 950),
        (15_000, 3, 3, 985, 980),
        (22_000, 3, 3, 900, 860),
    ];
    for (kbps, jitter, seeds, floor_up, floor_rt) in cases {
        for seed in 1..=seeds {
            let o = asym(kbps, 30, seed, jitter);
            println!(
                "20+5 Mbit/s, {kbps} kbit/s offered, jitter {jitter} ms, seed {seed}: \
                 up {} round trip {} per mille; estimates min/p10 {:?} kbit/s",
                o.up, o.round_trip, o.estimate
            );
            assert!(
                o.up >= floor_up && o.round_trip >= floor_rt,
                "{kbps} kbit/s, jitter {jitter}, seed {seed}: up {} round trip {}",
                o.up,
                o.round_trip
            );
            // The slow link carries 5 Mbit/s whatever it is given: nine
            // samples in ten of its estimate stay above half of that
            // (2984 kbit/s at worst; 26 before ADR 0024).
            assert!(
                o.estimate[1].1 >= 2_500,
                "{kbps} kbit/s, jitter {jitter}, seed {seed}: slow path estimated at {} kbit/s",
                o.estimate[1].1
            );
        }
    }
}
