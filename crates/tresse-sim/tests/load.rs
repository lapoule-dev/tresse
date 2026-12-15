//! Many interactive flows at once (the scenario of
//! `tresse-proxy/tests/load.rs` at the level of the relay engines): 256
//! flows start at the same instant, each sends 20 datagrams, echoed. The FEC
//! tables keep 32 flows each way; the others cross unprotected, and the
//! burst takes nothing from the flows already protected.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use tresse_adapt::udp::Mode;
use tresse_sim::app::{Cbr, run};
use tresse_sim::{CLIENT, LinkSpec, POP, World, WorldConfig};

#[test]
#[cfg_attr(debug_assertions, ignore = "load: run with --release")]
fn many_flows_at_once_all_get_through() {
    let links = vec![
        LinkSpec::new(10).rate(20_000, 60),
        LinkSpec::new(20).rate(20_000, 60),
    ];
    let mut w = World::new(WorldConfig::new(links, 0)).unwrap();
    // 20 datagrams each over a second, every flow starting at once.
    let flows: Vec<Cbr> = (1..=256u32)
        .map(|flow| Cbr {
            flow,
            len: 200,
            pps: 20,
            secs: 1,
            mode: Mode::Stripe,
            fec: true,
        })
        .collect();
    let runs = run(&mut w, &flows);
    let sent: u32 = runs.iter().map(|r| r.sent).sum();
    let up: usize = runs.iter().map(|r| r.up).sum();
    let down: usize = runs.iter().map(|r| r.down).sum();
    let client = w.engine(CLIENT).fec_stats();
    let pop = w.engine(POP).fec_stats();
    println!("sent {sent}, up {up}, round trip {down}; client {client:?}; pop {pop:?}");
    assert_eq!(sent, 256 * 20);
    assert!(runs.iter().all(|r| r.down > 0), "every flow heard back");
    assert_eq!(up, sent as usize, "nothing lost on clean links");
    assert_eq!(down, sent as usize);
    // The table's bound held: flows past it crossed unprotected.
    assert!(client.unprotected > 0);
    assert_eq!(w.engine(CLIENT).stats().datagrams_dropped, 0);
}
