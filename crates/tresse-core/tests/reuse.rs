//! ADR 0015, point 3: path ids are retired and used again under a new
//! generation; a packet of an earlier generation is rejected.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod sim;

use std::time::Duration;

use sim::*;
use tresse_core::path::PathState;
use tresse_core::{Dropped, Instant, PathConfig, PathMeta};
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

fn meta() -> PathMeta {
    PathMeta {
        carrier: 20801,
        backup: false,
    }
}

fn delivered_on(w: &World, path: u8, after: Instant) -> bool {
    w.pop_received()
        .iter()
        .any(|r| r.path_id == path && r.at > after)
}

/// Run until the client's path is active and the PoP delivers on it.
fn until_carried(w: &mut World, path: u8, limit: Duration) -> Duration {
    let start = w.now;
    loop {
        if w.client.path(path).unwrap().state() == PathState::Active && delivered_on(w, path, start)
        {
            return w.now - start;
        }
        assert!(
            w.now - start < limit,
            "path {path} not carrying after {limit:?}: client {:?} pop {:?}",
            w.client.path(path).map(|p| (p.state(), p.counters())),
            w.pop.path(path).map(|p| (p.state(), p.counters()))
        );
        // Interactive traffic goes on the two best paths: the new one too.
        w.client_send(Class::Rt, 1, 160);
        w.step(ms(1));
    }
}

#[test]
fn a_thousand_hot_plug_cycles_reuse_a_few_ids() {
    let mut w = World::new(
        vec![Link::new(10, 20801), Link::new(30, 20810)],
        PathConfig::default(),
    );
    w.run(ms(1000), bulk);
    // The interface on link 0 goes and comes back every 300 ms; it gets
    // the lowest id not in use, as a host would pick it.
    let mut current = 0u8;
    let mut highest = 0u8;
    let mut slowest = Duration::ZERO;
    let mut times = Vec::new();
    for _ in 0..1000u32 {
        w.links[0].up = false;
        w.client.close_path(w.now, current).unwrap();
        w.run(ms(100), voice);
        w.links[0].up = true;
        let id = (0..=u8::MAX)
            .find(|&id| id != 1 && w.client.add_path(w.now, id, meta()).is_ok())
            .expect("no path id left");
        // The simulated link 0 carries whatever id the path has.
        w.relink(id, 0);
        current = id;
        highest = highest.max(id);
        let took = until_carried(&mut w, id, ms(2000));
        times.push(took);
        slowest = slowest.max(took);
        w.run(ms(200), voice);
    }
    times.sort();
    println!(
        "1000 cycles; ids up to {highest}; return to service: median {:?}, 99th {:?}, slowest {slowest:?}",
        times[500], times[990]
    );
    assert!(highest < 8, "ids up to {highest}");
}

#[test]
fn a_packet_of_an_earlier_generation_is_rejected() {
    let mut w = World::new(
        vec![Link::new(10, 20801), Link::new(30, 20810)],
        PathConfig::default(),
    );
    w.run(ms(1000), bulk);
    // An observer records path 0 under its first generation.
    w.capture = Some(Vec::new());
    w.run(ms(50), bulk);
    let old: Vec<Vec<u8>> = w
        .capture
        .take()
        .unwrap()
        .into_iter()
        .filter(|(p, _)| *p == 0)
        .map(|(_, b)| b)
        .collect();
    assert!(!old.is_empty());

    // The interface goes and comes back: the id is retired, then reused.
    w.links[0].up = false;
    w.client.close_path(w.now, 0).unwrap();
    w.run(ms(1500), bulk);
    assert!(w.pop.path(0).is_none());
    w.links[0].up = true;
    w.client.add_path(w.now, 0, meta()).unwrap();
    until_carried(&mut w, 0, ms(1000));

    // Replayed now, every old packet fails the check of the new key.
    let received = w.pop.path(0).unwrap().counters();
    for b in &old {
        assert_eq!(w.inject_to_pop(b), Err(Dropped::BadMac));
    }
    assert_eq!(w.pop.path(0).unwrap().counters(), received);
    // And when the PoP has not retired it yet: same.
    w.links[0].up = false;
    w.client.close_path(w.now, 0).unwrap();
    w.run(ms(100), bulk);
    for b in &old {
        assert_eq!(w.inject_to_pop(b), Err(Dropped::BadMac));
    }
}

#[test]
fn the_client_opens_no_more_paths_than_the_pop_accepts() {
    let mut w = World::new(
        vec![Link::new(10, 20801), Link::new(30, 20810)],
        PathConfig::default(),
    );
    w.run(ms(500), bulk);
    // The PoP's table holds 8 paths, which its PATH_CREDIT says.
    for id in 2..8 {
        w.client.add_path(w.now, id, meta()).unwrap();
    }
    // The client's own table is full too; what matters is the credit
    // was learnt: closing one makes room for exactly one.
    assert!(w.client.add_path(w.now, 8, meta()).is_err());
    w.client.close_path(w.now, 7).unwrap();
    w.client.add_path(w.now, 8, meta()).unwrap();
}
