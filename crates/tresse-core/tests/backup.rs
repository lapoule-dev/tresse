//! ADR 0015, point 2: a backup path carries no data while an available
//! path works, and takes over when it fails.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod sim;

use sim::*;
use tresse_core::path::PathState;
use tresse_core::{PathConfig, PathMeta};
use tresse_proto::Class;

fn bulk(w: &mut World, _i: u64) {
    w.client_send(Class::Bulk, 7, 1000);
    w.pop_send(Class::Bulk, 7, 1000);
}

fn voice(w: &mut World, i: u64) {
    if i.is_multiple_of(20) {
        w.client_send(Class::Rt, 1, 160);
        w.pop_send(Class::Rt, 1, 160);
    }
}

/// Path 0 fast and metered (kept for backup by the client), path 1 slower.
fn world() -> World {
    let mut w = World::new(
        vec![Link::new(10, 20801), Link::new(30, 20810)],
        PathConfig::default(),
    );
    w.client
        .set_path_meta(
            0,
            PathMeta {
                carrier: 20801,
                backup: true,
            },
        )
        .unwrap();
    w
}

fn data_on(rx: &[Rx], path: u8, class: Class, after: tresse_core::Instant) -> usize {
    rx.iter()
        .filter(|r| r.path_id == path && r.class == class && r.at > after)
        .count()
}

#[test]
fn a_backup_path_carries_no_bulk_in_either_direction() {
    let mut w = world();
    w.run(ms(500), |_, _| {});
    let start = w.now;
    w.run(ms(3000), bulk);
    let up = data_on(w.pop_received(), 0, Class::Bulk, start);
    let down = data_on(w.client_received(), 0, Class::Bulk, start);
    let other = data_on(w.pop_received(), 1, Class::Bulk, start);
    println!("bulk on the backup path: {up} up, {down} down; {other} on the other");
    assert_eq!(up, 0, "the client sent bulk on its backup path");
    // The PoP learnt it from PATH_PREFERENCE.
    assert_eq!(down, 0, "the PoP sent bulk on the client's backup path");
    assert!(other > 1000);
    // Still validated and ready.
    assert_eq!(w.pop.path(0).unwrap().state(), PathState::Active);
}

#[test]
fn a_backup_path_takes_over_when_the_available_one_fails() {
    let mut w = world();
    w.run(ms(2000), bulk);
    let cut = w.now;
    w.links[1].up = false;
    w.run(ms(2000), bulk);
    let resumed = w
        .pop_received()
        .iter()
        .find(|r| r.class == Class::Bulk && r.at > cut && r.path_id == 0)
        .map(|r| r.at - cut)
        .expect("bulk never moved to the backup path");
    let back = w
        .client_received()
        .iter()
        .find(|r| r.class == Class::Bulk && r.at > cut && r.path_id == 0)
        .map(|r| r.at - cut)
        .expect("the PoP never used the backup path");
    println!("backup took over after {resumed:?} up, {back:?} down");
    // Rerouting target of gate A: detection (3 feedback intervals and the
    // delay of what was in flight) and the backup's one-way delay.
    assert!(resumed <= ms(10 + 60 + 30 + 10), "up after {resumed:?}");
    assert!(back <= ms(10 + 60 + 30 + 10), "down after {back:?}");
}

#[test]
fn interactive_duplicates_use_the_backup_only_without_a_second_available_path() {
    // Two available paths and a backup: duplicates stay off the backup.
    let mut w = World::new(
        vec![
            Link::new(10, 20801),
            Link::new(20, 20810),
            Link::new(30, 20820),
        ],
        PathConfig::default(),
    );
    w.client
        .set_path_meta(
            0,
            PathMeta {
                carrier: 20801,
                backup: true,
            },
        )
        .unwrap();
    w.run(ms(1500), voice);
    let start = w.now;
    w.run(ms(1000), voice);
    assert_eq!(data_on(w.pop_received(), 0, Class::Rt, start), 0);

    // One available path left: the backup carries the duplicate.
    w.links[2].up = false;
    w.run(ms(1000), voice);
    let start = w.now;
    w.run(ms(1000), voice);
    let dup = w
        .pop_received()
        .iter()
        .filter(|r| r.path_id == 0 && r.class == Class::Rt && r.at > start)
        .count();
    println!("interactive with one available path: {dup} delivered through the backup");
    // The receiver keeps the first copy: the duplicate on the backup
    // (10 ms against 20) arrives first each time.
    assert!(dup >= 45, "{dup} duplicates on the backup");
}

#[test]
fn probes_on_a_backup_path_stay_within_their_budget() {
    let mut w = world();
    let stripe = |w: &mut World, _i: u64| w.client_send(Class::Stripe, 9, 1000);
    w.run(ms(1000), stripe);
    // The backup path goes away and comes back: it would be probed with
    // real data to be re-evaluated, but it is metered.
    w.links[0].up = false;
    w.run(ms(3000), stripe);
    w.links[0].up = true;
    let back = w.now;
    w.run(ms(10_000), stripe);
    let bytes: usize = w
        .pop_received()
        .iter()
        .filter(|r| r.path_id == 0 && r.at > back)
        .map(|r| r.payload.len())
        .sum();
    println!("data on the backup path after it came back: {bytes} bytes");
    assert!(bytes <= 64 * 1024, "{bytes} bytes");
    assert_ne!(w.pop.path(0).unwrap().state(), PathState::Closed);
}
