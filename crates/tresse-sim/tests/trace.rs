//! The session's trace (ADR 0025), read in the simulator: the same run
//! gives the same bytes, nothing is lost when the ring is drained after
//! each call, and the records answer the question the delivery figures
//! cannot: *why* a striped payload waited.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use tresse_adapt::udp::Mode;
use tresse_core::trace::{Record, flags, kind, refuse};
use tresse_sim::app::{Cbr, run};
use tresse_sim::{CLIENT, LinkSpec, World, WorldConfig};

/// 20 Mbit/s at 10 ms and 5 Mbit/s at 60 ms, `kbps` offered for `secs`.
fn traced(kbps: u64, secs: u64, seed: u64) -> (Vec<Record>, u64) {
    let links = vec![
        LinkSpec::new(10).rate(20_000, 60).jitter(3),
        LinkSpec::new(60).rate(5_000, 60).jitter(3),
    ];
    let mut w = World::new(WorldConfig::new(links, seed)).unwrap();
    w.trace(CLIENT, kind::ALL);
    let flow = Cbr {
        flow: 1,
        len: 1200,
        pps: kbps * 1000 / (1200 * 8),
        secs,
        mode: Mode::Stripe,
        fec: false,
    };
    run(&mut w, &[flow]);
    let (records, lost) = w.traced(CLIENT);
    (records.to_vec(), lost)
}

#[test]
fn the_same_run_gives_the_same_trace() {
    let bytes = |seed| {
        let (records, lost) = traced(15_000, 3, seed);
        assert_eq!(lost, 0);
        records
            .iter()
            .flat_map(|r| r.to_bytes())
            .collect::<Vec<u8>>()
    };
    let first = bytes(1);
    assert!(first.len() > 100 * Record::LEN);
    assert_eq!(first, bytes(1));
    assert_ne!(first, bytes(2));
}

#[test]
fn every_path_is_sampled_ten_times_a_second() {
    let (records, _) = traced(15_000, 3, 1);
    for path in 0..2u8 {
        let of = |k| {
            records
                .iter()
                .filter(|r| r.kind == k && r.path == path)
                .count()
        };
        let n = of(kind::PATH_SAMPLE);
        // 3 s of traffic and what follows: about 35 samples, at most one
        // every 100 ms.
        assert!((25..=36).contains(&n), "path {path}: {n} samples");
        assert_eq!(of(kind::PATH_RTT), n);
        assert_eq!(of(kind::PATH_DELAY), n);
        assert_eq!(of(kind::PATH_PACE), n);
    }
    // Once the paths carry the flow, the estimates are those of the links.
    let last = |path| {
        records
            .iter()
            .rfind(|r| r.kind == kind::PATH_SAMPLE && r.path == path)
            .unwrap()
    };
    assert!((15_000..=21_000).contains(&last(0).b), "{:?}", last(0));
    assert!((4_000..=5_500).contains(&last(1).b), "{:?}", last(1));
    assert_ne!(last(0).a & flags::IN_SERVICE, 0);
}

#[test]
#[cfg_attr(debug_assertions, ignore = "slow in debug: run with --release")]
fn the_trace_says_why_a_payload_waited() {
    for kbps in [15_000, 19_000, 22_000] {
        let (records, lost) = traced(kbps, 30, 1);
        assert_eq!(lost, 0);
        let refusals: Vec<&Record> = records
            .iter()
            .filter(|r| r.kind == kind::SCHED_REFUSE)
            .collect();
        let share = |path: u32, why: u32| {
            let n = refusals
                .iter()
                .filter(|r| (r.b >> (4 * path)) & 0xF == why)
                .count();
            n * 100 / refusals.len().max(1)
        };
        let waits = records.iter().filter(|r| r.kind == kind::ECF_WAIT).count();
        let exits = records
            .iter()
            .filter(|r| r.kind == kind::PATH_STATE && r.a & 0xF == 1 && r.a >> 4 == 2)
            .count();
        println!(
            "{kbps} kbit/s offered: {} refusals recorded (one a ms at most), {waits} ECF waits, \
             {exits} exits to suspect",
            refusals.len()
        );
        for path in 0..2 {
            println!(
                "  path {path}: out of service {} %, window {} %, queue guard {} %, pace {} %, \
                 free and passed over {} %",
                share(path, refuse::NOT_IN_SERVICE),
                share(path, refuse::WINDOW),
                share(path, refuse::QUEUE_GUARD),
                share(path, refuse::PACE),
                share(path, refuse::ECF_WAIT),
            );
        }
        // Every refusal names a reason for each of the two paths.
        assert!(
            refusals
                .iter()
                .all(|r| r.b & 0xF != refuse::NONE && (r.b >> 4) & 0xF != refuse::NONE)
        );
    }
}
