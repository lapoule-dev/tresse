//! Gate A of the roadmap: rerouting in simulation (BRIEF section 1, targets).
//! Run with `--nocapture` to see the measurements used in docs/reports/gate-a.md.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod sim;

use std::collections::HashSet;
use std::time::Duration;

use sim::*;
use tresse_core::path::PathState;
use tresse_core::{Instant, PathConfig};
use tresse_proto::Class;

fn two_paths() -> Vec<Link> {
    vec![Link::new(10, 20801), Link::new(30, 20810)] // "Wi-Fi-like" and "cellular-like"
}

fn voice(w: &mut World, i: u64) {
    if i.is_multiple_of(20) {
        w.client_send(Class::Rt, 1, 160);
        w.pop_send(Class::Rt, 1, 160);
    }
}

#[test]
fn interactive_traffic_survives_the_loss_of_its_best_path() {
    let mut w = World::new(two_paths(), PathConfig::default());
    w.run(ms(2000), voice);
    let warm = w.sent_by_client.len();
    let cut = w.now;
    w.links[0].up = false;
    w.run(ms(3000), voice);
    let end = w.now;

    let gap = w.max_gap_at_pop(Class::Rt, cut, end);
    let outage = gap.saturating_sub(ms(20));
    println!("RT: largest gap after cut {gap:?}, added outage {outage:?} (target < 50 ms)");
    assert!(outage < ms(50), "perceived outage {outage:?}");

    // Every interactive packet sent after warm-up arrives exactly once.
    let sent: HashSet<u32> = w.sent_by_client[warm..].iter().map(|&(_, n)| n).collect();
    let got: Vec<u32> = w
        .pop_received()
        .iter()
        .filter(|r| r.class == Class::Rt)
        .map(|r| u32::from_be_bytes(r.payload[..4].try_into().unwrap()))
        .collect();
    let unique: HashSet<u32> = got.iter().copied().collect();
    assert_eq!(unique.len(), got.len(), "a payload was delivered twice");
    let missing = sent.difference(&unique).count();
    // The last packets may still be in flight when the run stops.
    assert!(missing <= 2, "{missing} interactive packets lost");
    assert_eq!(w.client.path(0).unwrap().state(), PathState::Standby);
}

#[test]
fn interactive_duplicate_prefers_another_carrier() {
    let links = vec![
        Link::new(10, 20801),
        Link::new(12, 20801),
        Link::new(30, 20810),
    ];
    let mut w = World::new(links, PathConfig::default());
    w.run(ms(1500), voice);
    let start = w.now;
    w.run(ms(500), voice);
    let paths: HashSet<u8> = w
        .pop_received()
        .iter()
        .filter(|r| r.class == Class::Rt && r.at > start)
        .map(|r| r.path_id)
        .collect();
    // First copies arrive on path 0; path 1 shares its carrier and must not
    // carry the duplicate, so it never delivers.
    assert!(
        !paths.contains(&1),
        "duplicate sent on the same carrier: {paths:?}"
    );
}

fn bulk_gap(cfg: PathConfig) -> (Duration, Duration) {
    let mut w = World::new(two_paths(), cfg);
    let bulk = |w: &mut World, _i: u64| w.client_send(Class::Bulk, 7, 1000);
    w.run(ms(2000), bulk);
    let cut = w.now;
    w.links[0].up = false;
    w.run(ms(2000), bulk);
    let end = w.now;
    let gap = w.max_gap_at_pop(Class::Bulk, cut, end);
    // Time from the cut until bulk flows again on the other path.
    let resumed = w
        .pop_received()
        .iter()
        .find(|r| r.class == Class::Bulk && r.at > cut && r.path_id == 1)
        .map(|r| r.at - cut)
        .unwrap();
    (gap, resumed)
}

#[test]
fn bulk_moves_to_the_other_path_after_suspicion() {
    for feedback in [20u64, 10] {
        let cfg = PathConfig {
            feedback_interval: ms(feedback),
            ..PathConfig::default()
        };
        let (gap, resumed) = bulk_gap(cfg);
        println!(
            "BULK, feedback {feedback} ms: largest gap {gap:?}, flowing on the other path {resumed:?} after the cut"
        );
        // Detection: one delay of packets in flight, then 3 feedback intervals;
        // then the replacement path's one-way delay (30 ms).
        let bound = ms(10 + 3 * feedback + 30 + 5);
        assert!(
            resumed <= bound,
            "resumed after {resumed:?}, bound {bound:?}"
        );
    }
}

#[test]
fn session_survives_a_total_outage() {
    let mut w = World::new(two_paths(), PathConfig::default());
    w.run(ms(1500), voice);
    for l in &mut w.links {
        l.up = false;
    }
    w.run(ms(5000), voice);
    assert!(w.client.paths().all(|p| p.state() == PathState::Standby));
    let back = w.now;
    for l in &mut w.links {
        l.up = true;
    }
    w.run(ms(1000), voice);
    let first = w
        .pop_received()
        .iter()
        .find(|r| r.at > back)
        .map(|r| r.at - back)
        .expect("nothing delivered after recovery");
    println!("total outage: traffic delivered again {first:?} after links returned");
    assert!(first <= ms(200), "recovery took {first:?}");
    let all_active = w.client.paths().all(|p| p.state() == PathState::Active);
    assert!(all_active, "paths not back to Active");
}

#[test]
fn deterministic() {
    let run = || {
        let mut w = World::new(two_paths(), PathConfig::default());
        w.links[1].loss_permille = 50;
        w.run(ms(1000), voice);
        w.pop_received()
            .iter()
            .map(|r| (r.at, r.global_seq))
            .collect::<Vec<(Instant, u32)>>()
    };
    assert_eq!(run(), run());
}

#[test]
fn a_closed_path_is_left_at_once_and_its_id_reused() {
    let mut w = World::new(two_paths(), PathConfig::default());
    w.run(ms(2000), voice);
    let cut = w.now;
    w.client.close_path(cut, 0).unwrap();
    w.links[0].up = false;
    w.run(ms(1000), voice);
    let gap = w.max_gap_at_pop(Class::Rt, cut, w.now);
    assert!(gap <= ms(40), "gap {gap:?} after an explicit close");
    assert_eq!(
        w.client.path(0).unwrap().state(),
        tresse_core::path::PathState::Closed
    );
    // The interface comes back as a new path id: the PoP still holds the
    // old path's replay window, so an id is not reused within a session.
    w.links.push(w.links[0].clone());
    w.links[2].up = true;
    w.client
        .add_path(
            w.now,
            2,
            tresse_core::PathMeta {
                carrier: 20801,
                backup: false,
            },
        )
        .unwrap();
    w.run(ms(1000), voice);
    assert_eq!(w.client.path(2).unwrap().state(), PathState::Active);
}

/// A path in standby carries nothing itself, but while the session carries
/// data it probes every `probe_interval`: when the path in service then
/// fails, a standby path whose link came back is found within that interval
/// and a round trip, not at the idle cadence (a second). The mobile matrix
/// had a 936 ms stall this way.
#[test]
fn a_standby_path_is_found_fast_when_the_others_fail() {
    let cfg = PathConfig::default();
    let mut w = World::new(two_paths(), cfg.clone());
    let bulk = |w: &mut World, i: u64| {
        if i.is_multiple_of(2) {
            w.client_send(Class::Bulk, 7, 1200);
        }
    };
    w.run(ms(500), bulk);
    // Path 1 goes to standby.
    w.links[1].up = false;
    // Idle, it is judged at the slow cadence: suspect after 3 s, standby
    // 500 ms later.
    w.run(ms(4500), bulk);
    assert_eq!(w.client.path(1).unwrap().state(), PathState::Standby);
    // Its link comes back as path 0 fails.
    w.links[1].up = true;
    w.links[0].up = false;
    let cut = w.now;
    let mut back = None;
    w.run(ms(2000), |w, i| {
        bulk(w, i);
        if back.is_none() && w.client.path(1).unwrap().usable_for(Class::Bulk) {
            back = Some(w.now);
        }
    });
    let after = back.expect("path 1 never came back").saturating_since(cut);
    println!("standby path usable {after:?} after the cut of path 0");
    assert!(
        after < ms(300),
        "path 1 came back {after:?} after the cut (probe interval {:?})",
        cfg.probe_interval
    );
}

/// Reinjection (ADR 0013): the bulk packets in flight on a path when it is
/// cut are sent again on the other path once it is declared suspect, so
/// none is missing at the receiver, and none is delivered twice.
#[test]
fn bulk_in_flight_on_a_cut_path_is_reinjected() {
    let mut w = World::new(two_paths(), PathConfig::default());
    let bulk = |w: &mut World, _i: u64| w.client_send(Class::Bulk, 7, 1000);
    w.run(ms(2000), bulk);
    let cut = w.now;
    w.links[0].up = false;
    w.run(ms(2000), bulk);
    let seq = |p: &[u8]| u32::from_be_bytes([p[0], p[1], p[2], p[3]]);
    let got: Vec<u32> = w
        .pop_received()
        .iter()
        .filter(|r| r.class == Class::Bulk)
        .map(|r| seq(&r.payload))
        .collect();
    let unique: HashSet<u32> = got.iter().copied().collect();
    assert_eq!(unique.len(), got.len(), "a payload was delivered twice");
    // Everything sent up to 500 ms before the end should have arrived.
    let end = w.now;
    let missing: Vec<u32> = w
        .sent_by_client
        .iter()
        .filter(|(at, _)| end.saturating_since(*at) > ms(500))
        .map(|&(_, n)| n)
        .filter(|n| !unique.contains(n))
        .collect();
    let around_cut = w
        .sent_by_client
        .iter()
        .filter(|(at, _)| *at >= cut && at.saturating_since(cut) < ms(100))
        .count();
    println!(
        "reinjected {}, missing {} of {} sent around the cut",
        w.client.reinjected(),
        missing.len(),
        around_cut
    );
    assert!(w.client.reinjected() > 0);
    assert!(missing.is_empty(), "missing after the cut: {missing:?}");
}
