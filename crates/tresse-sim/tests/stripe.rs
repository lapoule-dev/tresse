//! One flow striped over two capped paths (ADR 0016), in simulated time:
//! the scenario of `tresse-proxy/tests/stripe.rs`. Two paths of 4 Mbit/s
//! each way with 60 ms of buffer, 5 and 25 ms one way; the application
//! offers 6 Mbit/s of 1200-byte datagrams for 3 s, echoed and protected.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use tresse_adapt::udp::Mode;
use tresse_sim::app::{Cbr, inversions, numbers, run};
use tresse_sim::{CLIENT, LinkSpec, POP, World, WorldConfig};

fn flow(mode: Mode) -> Cbr {
    Cbr {
        flow: 1,
        len: 1200,
        pps: 625,
        secs: 3,
        mode,
        // Two-way and balanced, so protected (ADR 0018): its repairs must
        // find no spare room on the loaded paths and not take theirs.
        fec: true,
    }
}

fn world(seed: u64, jitter_ms: u64) -> World {
    let links = vec![
        LinkSpec::new(5).rate(4_000, 60).jitter(jitter_ms),
        LinkSpec::new(25).rate(4_000, 60).jitter(jitter_ms),
    ];
    World::new(WorldConfig::new(links, seed)).unwrap()
}

#[test]
fn a_striped_flow_beats_one_path_and_stays_in_order() {
    // With jitter, each seed delays packets differently.
    for (seed, jitter) in [(0, 0), (1, 1), (2, 1), (3, 1)] {
        let mut one = world(seed, jitter);
        let r1 = run(&mut one, &[flow(Mode::Bulk)])[0];
        let mut both = world(seed, jitter);
        let r2 = run(&mut both, &[flow(Mode::Stripe)])[0];
        let (u1, _) = r1.permille();
        let (u2, d2) = r2.permille();
        let up = numbers(&both, POP, 1);
        let down = numbers(&both, CLIENT, 1);
        println!(
            "seed {seed} jitter {jitter} ms: one path {u1}, striped {u2}/{d2}, inversions {}/{}, reordered {}",
            inversions(&up),
            inversions(&down),
            both.reorder_stats(POP).reordered
        );
        // A bulk flow keeps to one path: 4 of the 6 Mbit/s.
        assert!(u1 < 750, "one path carried {u1}");
        assert!(u2 > 950 && d2 > 950, "striped {u2}/{d2}");
        assert!(both.reorder_stats(POP).reordered > 0);
        assert!(inversions(&up) * 100 < up.len());
        assert!(inversions(&down) * 100 < down.len());
    }
}

/// With 3 to 5 ms of jitter a protected striped flow keeps at least
/// 94 % up and 92 % round trip. Before the FQ-CoDel ingress queue, ECF and
/// the stripe pacing gate it collapsed to 91 %/77 % through a delay-suspect
/// ping-pong; the residual loss is accepted (ADR 0021).
#[test]
fn a_striped_flow_holds_with_jitter() {
    for jitter in [3, 5] {
        for seed in 1..4 {
            let mut w = world(seed, jitter);
            let r = run(&mut w, &[flow(Mode::Stripe)])[0];
            let (u, d) = r.permille();
            assert!(u >= 940 && d >= 920, "jitter {jitter} seed {seed}: {u}/{d}");
        }
    }
}
