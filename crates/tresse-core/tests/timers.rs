//! The deadline a session asks to be called back at must be in the future
//! once it has been served: a deadline left in the past has the host call
//! back at once, again and again, and spin a core while nothing happens.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod sim;

use std::time::Duration;

use sim::*;
use tresse_core::PathConfig;
use tresse_proto::Class;

fn assert_ahead(w: &World, phase: &str) {
    for (name, s, pop) in [("client", &w.client, false), ("pop", &w.pop, true)] {
        if w.is_paused(pop) {
            continue; // not served
        }
        if let Some(t) = s.poll_timeout(w.now) {
            assert!(
                t > w.now,
                "{phase}: the {name} asks to be called back {:?} ago",
                w.now.saturating_since(t)
            );
        }
    }
}

#[test]
fn served_deadlines_are_in_the_future() {
    let mut w = World::new(
        vec![Link::new(10, 1), Link::new(30, 2), Link::new(20, 3)],
        PathConfig::default(),
    );
    // Nothing served yet: the first call is due at once.
    w.step(ms(1));
    let mut phase = "handshake";
    w.run(ms(500), |w, _| assert_ahead(w, phase));
    phase = "traffic";
    w.run(Duration::from_secs(1), |w, i| {
        assert_ahead(w, phase);
        if i.is_multiple_of(2) {
            w.client_send(Class::Bulk, 1, 1200);
            w.pop_send(Class::Rt, 2, 160);
        }
    });
    // Idle past the active window, then the idle cadence.
    phase = "idle";
    w.run(Duration::from_secs(5), |w, _| assert_ahead(w, phase));
    // A link cut: suspect, standby, then closed.
    phase = "cut";
    w.links[1].up = false;
    w.run(Duration::from_secs(40), |w, i| {
        assert_ahead(w, phase);
        if i.is_multiple_of(10) {
            w.client_send(Class::Bulk, 1, 1200);
        }
    });
    phase = "pause";
    w.pause(true, ms(300), false);
    w.run(Duration::from_secs(2), |w, i| {
        assert_ahead(w, phase);
        if i.is_multiple_of(5) {
            w.client_send(Class::Bulk, 1, 1200);
        }
    });
}
