//! A capture of a simulated run (ADR 0027): every datagram the two ends
//! send and every trace record, as a pcapng file Wireshark reads with
//! `tools/wireshark/tresse.lua`. No byte of the application's data is in
//! it.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use tresse_adapt::udp::Mode;
use tresse_core::trace::kind;
use tresse_relay::pcap;
use tresse_sim::app::{Cbr, run};
use tresse_sim::{CLIENT, LinkSpec, POP, World, WorldConfig};

fn sent(w: &World) -> u64 {
    (0..2)
        .flat_map(|path| [CLIENT, POP].map(|h| w.link_stats(path, h).sent))
        .sum()
}

/// The world after the run, the capture, and the datagrams it sent
/// while capturing.
fn captured() -> (World, Vec<u8>, u64) {
    let links = vec![
        LinkSpec::new(10).rate(20_000, 60),
        LinkSpec::new(60).rate(5_000, 60),
    ];
    let mut w = World::new(WorldConfig::new(links, 1)).unwrap();
    // The paths were opened while the world was built.
    let before = sent(&w);
    w.capture();
    w.trace(CLIENT, kind::ALL);
    w.trace(POP, kind::ALL);
    let flow = Cbr {
        flow: 1,
        len: 1200,
        pps: 1500,
        secs: 2,
        mode: Mode::Stripe,
        fec: false,
    };
    run(&mut w, &[flow]);
    let file = w.captured();
    let during = sent(&w) - before;
    (w, file, during)
}

#[test]
fn a_run_is_captured_without_the_application_s_data() {
    let (w, file, sent) = captured();
    let packets = pcap::packets(&file);
    let port = |p: &[u8]| u16::from_be_bytes([p[22], p[23]]);
    let datagrams: Vec<_> = packets.iter().filter(|p| port(p.1) == pcap::PORT).collect();
    let records = packets.iter().filter(|p| port(p.1) == pcap::TRACE_PORT);
    // What the links were given is what the capture holds.
    assert_eq!(datagrams.len() as u64, sent);
    assert_eq!(
        records.count(),
        w.traced(CLIENT).0.len() + w.traced(POP).0.len()
    );
    // Timestamps do not go back.
    assert!(packets.windows(2).all(|p| p[0].0 <= p[1].0));
    // A 1200-byte datagram of the flow is cut to its header: the capture
    // holds at most the 32 bytes of it, and says how long it was.
    let data: Vec<_> = datagrams.iter().filter(|p| p.1[28] & 0x0F != 1).collect();
    assert!(data.len() > 5000, "{} data packets", data.len());
    assert!(data.iter().all(|p| p.1.len() <= 28 + 32));
    assert!(data.iter().any(|p| p.2 > 1200));
    // The flow's payload is its number then zeros: no run of 64 zero
    // bytes can come from anything but it.
    assert!(!file.windows(64).any(|w| w.iter().all(|&b| b == 0)));
}

/// Writes the capture where `TRESSE_CAPTURE` says, for the dissector's
/// check in CI and for a look in Wireshark.
#[test]
fn the_capture_is_written_where_asked() {
    let Ok(path) = std::env::var("TRESSE_CAPTURE") else {
        return;
    };
    let (_, file, sent) = captured();
    std::fs::write(&path, &file).unwrap();
    println!("{path}: {sent} datagrams");
}
