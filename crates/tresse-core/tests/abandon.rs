//! ADR 0015, point 1: a path closed on one side is closed on the other
//! with `PATH_ABANDON`, sent on the paths still in service.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod sim;

use std::time::Duration;

use sim::*;
use tresse_core::PathConfig;
use tresse_core::path::PathState;
use tresse_proto::Class;

fn bulk(w: &mut World, _i: u64) {
    w.client_send(Class::Bulk, 7, 1000);
    w.pop_send(Class::Bulk, 7, 1000);
}

/// Time until the PoP closes path 0 after the client closed it.
fn closed_at_pop_after(w: &mut World, limit: Duration) -> Option<Duration> {
    let start = w.now;
    while w.now - start < limit {
        if w.pop.path(0).unwrap().state() == PathState::Closed {
            return Some(w.now - start);
        }
        bulk(w, 0);
        w.step(ms(1));
    }
    None
}

#[test]
fn a_path_closed_by_the_client_is_closed_at_the_pop_within_one_rtt() {
    // Path 1, the one left, has a 60 ms round trip.
    let mut w = World::new(
        vec![Link::new(10, 20801), Link::new(30, 20810)],
        PathConfig::default(),
    );
    w.run(ms(2000), bulk);
    assert_eq!(w.pop.path(0).unwrap().state(), PathState::Active);
    w.links[0].up = false;
    w.client.close_path(w.now, 0).unwrap();
    let took = closed_at_pop_after(&mut w, ms(2000)).expect("the PoP never closed path 0");
    println!("PoP closed path 0 {took:?} after the client did (one-way delay 30 ms)");
    // One way on the surviving path, plus a step of the simulation.
    assert!(took <= ms(32), "closed after {took:?}");
    // Traffic goes on over the other path.
    w.run(ms(300), bulk);
    let after = w.now;
    w.run(ms(200), bulk);
    assert!(
        w.pop_received()
            .iter()
            .any(|r| r.at > after && r.path_id == 1)
    );
}

#[test]
fn a_lost_path_abandon_is_sent_again() {
    let mut w = World::new(
        vec![Link::new(10, 20801), Link::new(30, 20810)],
        PathConfig::default(),
    );
    w.run(ms(2000), bulk);
    w.links[0].up = false;
    // The surviving path drops everything for a while: the first copies
    // of PATH_ABANDON are lost.
    w.links[1].up = false;
    w.client.close_path(w.now, 0).unwrap();
    w.run(ms(40), bulk);
    assert_ne!(w.pop.path(0).unwrap().state(), PathState::Closed);
    w.links[1].up = true;
    let took = closed_at_pop_after(&mut w, ms(3000)).expect("the PoP never closed path 0");
    println!("PoP closed path 0 {took:?} after the surviving path came back");
    // The PoP's silence detector alone would take seconds.
    assert!(took < ms(500), "closed after {took:?}");
}

#[test]
fn the_pop_can_abandon_a_path_too() {
    let mut w = World::new(
        vec![Link::new(10, 20801), Link::new(30, 20810)],
        PathConfig::default(),
    );
    w.run(ms(2000), bulk);
    w.pop.abandon_path(w.now, 1, 2).unwrap();
    let start = w.now;
    while w.client.path(1).unwrap().state() != PathState::Closed {
        assert!(w.now - start < ms(100), "the client never closed path 1");
        bulk(&mut w, 0);
        w.step(ms(1));
    }
    println!("client closed path 1 {:?} after the PoP did", w.now - start);
    assert!(w.now - start <= ms(12));
}
