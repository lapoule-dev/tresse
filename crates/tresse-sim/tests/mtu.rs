//! The size of datagrams each path carries (ADR 0032), in simulated time:
//! links that drop, without a word, what is larger than their MTU. The
//! application sends 1300-byte datagrams, which make tunnel datagrams
//! above the 1200 bytes every path is assumed to carry.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::time::Duration;

use tresse_adapt::udp::Mode;
use tresse_sim::app::{Cbr, run};
use tresse_sim::{CLIENT, LinkSpec, POP, World, WorldConfig};

const START: Duration = Duration::ZERO;

/// 5.2 Mbit/s by default: more than one of the 4 Mbit/s paths carries.
fn flow(secs: u64) -> Cbr {
    Cbr {
        flow: 1,
        len: 1300,
        pps: 500,
        secs,
        mode: Mode::Stripe,
        fec: false,
    }
}

/// Limit found, and times it was sent back to the base, per path.
fn limits(w: &World, host: usize) -> Vec<(usize, u32)> {
    w.engine(host)
        .session()
        .paths()
        .map(|p| (p.mtu(), p.pmtu().black_holes()))
        .collect()
}

/// Datagrams the links dropped for their size, both ways.
fn too_big(w: &World, path: usize) -> u64 {
    w.link_stats(path, CLIENT).too_big + w.link_stats(path, POP).too_big
}

/// Two paths that do not carry the same size: each is given what it
/// carries, the narrow one gets the large payloads in two parts, and only
/// probes are lost to the size.
#[test]
fn each_path_is_given_what_it_carries() {
    for seed in 0..4 {
        let links = vec![
            LinkSpec::new(10).rate(4_000, 60).jitter(1),
            LinkSpec::new(20).rate(4_000, 60).jitter(1).mtu(START, 1300),
        ];
        let mut w = World::new(WorldConfig::new(links, seed)).unwrap();
        let r = run(&mut w, &[flow(3)])[0];
        let (up, down) = r.permille();
        let (cut, joined) = w.engine(CLIENT).session().fragmented();
        println!(
            "seed {seed}: {up}/{down}, limits {:?} / {:?}, too big {} + {}, cut {cut} joined {joined}",
            limits(&w, CLIENT),
            limits(&w, POP),
            too_big(&w, 0),
            too_big(&w, 1),
        );
        for host in [CLIENT, POP] {
            let l = limits(&w, host);
            assert_eq!(l[0], (1452, 0));
            assert!((1292..=1300).contains(&l[1].0) && l[1].1 == 0, "{l:?}");
        }
        assert_eq!(too_big(&w, 0), 0);
        // The probes of the search and nothing else: 3 tries of a size at
        // most, a handful of sizes, two ends.
        assert!(too_big(&w, 1) <= 40, "{}", too_big(&w, 1));
        assert!(cut > 0 && joined > 0);
        assert!(up >= 990 && down >= 990, "{up}/{down}");
    }
}

/// A route changes under a session: what passed no longer does. The path
/// falls back to the base size within a few losses and finds the new
/// limit; the session goes on.
#[test]
fn a_path_that_narrows_is_found_out() {
    for seed in 0..4 {
        let links = vec![
            LinkSpec::new(10).rate(4_000, 60).jitter(1),
            LinkSpec::new(20)
                .rate(4_000, 60)
                .jitter(1)
                .mtu(Duration::from_secs(1), 1300),
        ];
        let mut w = World::new(WorldConfig::new(links, seed)).unwrap();
        let r = run(&mut w, &[flow(4)])[0];
        let (up, down) = r.permille();
        println!(
            "seed {seed}: {up}/{down}, limits {:?} / {:?}, too big {}",
            limits(&w, CLIENT),
            limits(&w, POP),
            too_big(&w, 1),
        );
        for host in [CLIENT, POP] {
            let l = limits(&w, host);
            assert_eq!(l[0], (1452, 0));
            assert!((1292..=1300).contains(&l[1].0) && l[1].1 == 1, "{l:?}");
        }
        assert!(up >= 950 && down >= 900, "{up}/{down}");
    }
}

/// A path at the minimum: nothing but probes is ever above it.
#[test]
fn a_path_at_the_base_size_loses_only_probes() {
    let links = vec![LinkSpec::new(10).rate(4_000, 60).mtu(START, 1200)];
    let mut w = World::new(WorldConfig::new(links, 1)).unwrap();
    let one = Cbr {
        pps: 200,
        ..flow(3)
    };
    let r = run(&mut w, &[one])[0];
    let (up, down) = r.permille();
    println!(
        "{up}/{down}, limits {:?}, too big {}",
        limits(&w, CLIENT),
        too_big(&w, 0)
    );
    assert_eq!(limits(&w, CLIENT), vec![(1200, 0)]);
    assert!(too_big(&w, 0) <= 40);
    assert!(up >= 990 && down >= 990, "{up}/{down}");
}
