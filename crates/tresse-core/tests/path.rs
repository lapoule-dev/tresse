#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use common::*;
use tresse_core::path::{PathError, PathState, Role, RxVerdict};
use tresse_core::{Instant, PathConfig, authenticate};
use tresse_proto::{Class, PacketKind};

#[test]
fn validation_then_active_on_both_sides() {
    let mut pair = Pair::new(ms(10));
    pair.establish();
    assert!(pair.client.path.is_validated() && pair.pop.path.is_validated());
    // RTT from the challenge, then from status echoes: about 2 × 10 ms.
    let srtt = pair.client.path.rtt().srtt();
    assert!(srtt >= ms(18) && srtt <= ms(25), "srtt {srtt:?}");
}

#[test]
fn responder_amplification_fails_closed() {
    let now = Instant::from_micros(1_000);
    let mut pop = End::new(Role::Responder, now);
    // Heard nothing: may send nothing.
    assert!(!pop.path.can_send(1));
    assert_eq!(
        pop.path.on_sent(now, 1, false),
        Err(PathError::Amplification)
    );
    // Hears 100 bytes: may send 300, not one more.
    let p = packet(PacketKind::Data, Class::Bulk, 0, 0, &[0u8; 68]);
    assert_eq!(p.len(), 100);
    pop.receive(now, &p);
    assert!(pop.path.on_sent(now, 300, false).is_ok());
    assert_eq!(
        pop.path.on_sent(now, 1, false),
        Err(PathError::Amplification)
    );
    assert_eq!(
        pop.path.bytes_in_flight(),
        300,
        "a refused send must leave no trace"
    );
}

#[test]
fn initiator_is_not_capped() {
    let now = Instant::from_micros(1_000);
    let mut client = End::new(Role::Initiator, now);
    assert!(client.path.on_sent(now, 10_000, true).is_ok());
}

#[test]
fn replays_are_dropped() {
    let now = Instant::from_micros(1_000);
    let mut pop = End::new(Role::Responder, now);
    let p = packet(PacketKind::Data, Class::Bulk, 7, 0, &[1, 2, 3]);
    let pkt = authenticate(&KEY, &p).unwrap();
    assert!(matches!(
        pop.path.on_packet(now, &pkt).0,
        RxVerdict::Accept { path_seq: 7, .. }
    ));
    assert_eq!(pop.path.on_packet(now, &pkt).0, RxVerdict::Replay);
}

#[test]
fn forged_packets_change_nothing() {
    let now = Instant::from_micros(1_000);
    let mut pop = End::new(Role::Responder, now);
    let mut p = packet(PacketKind::Data, Class::Bulk, 0, 0, &[0u8; 68]);
    p[10] ^= 1; // corrupt the header after sealing
    assert!(authenticate(&KEY, &p).is_err());
    pop.receive(now, &p);
    assert!(
        !pop.path.can_send(1),
        "a forged packet must not raise the amplification budget"
    );
}

#[test]
fn outage_makes_path_suspect_quickly_then_standby() {
    let mut pair = Pair::new(ms(10));
    pair.establish();
    pair.run(ms(100), Some(ms(10)));
    assert_eq!(pair.client.state(), PathState::Active);

    assert!(
        pair.client
            .transitions
            .iter()
            .all(|t| t.to == PathState::Active),
        "spurious transitions on a healthy path: {:?}",
        pair.client.transitions
    );
    pair.up = false;
    let cut = pair.now;
    let mut suspect_at = None;
    for _ in 0..1000 {
        pair.run(ms(1), Some(ms(10)));
        if suspect_at.is_none() && pair.client.state() == PathState::Suspect {
            suspect_at = Some(pair.now - cut);
        }
        if pair.client.state() == PathState::Standby {
            break;
        }
    }
    let detected = suspect_at.expect("never suspect");
    // Packets already in flight still land for one delay; then three feedback
    // intervals (20 ms) of silence.
    assert!(
        detected <= ms(10 + 3 * 20 + 2),
        "suspect after {detected:?}"
    );
    assert_eq!(pair.client.state(), PathState::Standby);
}

#[test]
fn recovered_path_returns_gradually() {
    let mut pair = Pair::new(ms(10));
    pair.establish();
    pair.up = false;
    pair.run(ms(700), Some(ms(10)));
    assert_eq!(pair.client.state(), PathState::Standby);
    assert!(!pair.client.path.usable_for(Class::Bulk));

    pair.up = true;
    let mut bulk_at = None;
    let mut rt_at = None;
    let back = pair.now;
    for _ in 0..1000 {
        pair.run(ms(1), Some(ms(10)));
        let p = &pair.client.path;
        if bulk_at.is_none() && p.usable_for(Class::Bulk) {
            assert!(!p.usable_for(Class::Rt), "interactive before bulk");
            bulk_at = Some(pair.now - back);
        }
        if rt_at.is_none() && p.usable_for(Class::Rt) {
            rt_at = Some(pair.now - back);
            break;
        }
    }
    let (bulk, rt) = (
        bulk_at.expect("bulk never back"),
        rt_at.expect("rt never back"),
    );
    assert!(bulk < rt, "bulk {bulk:?} rt {rt:?}");
    assert!(rt <= ms(400), "interactive back after {rt:?}");
}

#[test]
fn idle_path_stays_active_with_slow_feedback() {
    let mut pair = Pair::new(ms(10));
    pair.establish();
    // Data stops. Feedback keeps the 20 ms cadence for the active window
    // (1 s), then slows to about one report per second.
    pair.run(ms(1500), None);
    let before = pair.client.path.counters();
    pair.run(std::time::Duration::from_secs(10), None);
    assert_eq!(pair.client.state(), PathState::Active);
    assert_eq!(pair.pop.state(), PathState::Active);
    let after = pair.client.path.counters();
    let control_packets = (after.0 + after.1) - (before.0 + before.1);
    assert!(
        control_packets <= 12,
        "{control_packets} feedback packets in 10 s of idle"
    );

    // Waking up from idle must not count the idle silence against the path.
    pair.run(ms(200), Some(ms(5)));
    assert_eq!(pair.client.state(), PathState::Active);
    assert!(
        !pair
            .client
            .transitions
            .iter()
            .any(|t| t.to == PathState::Suspect),
        "{:?}",
        pair.client.transitions
    );
}

#[test]
fn losses_are_exact_at_high_packet_rates() {
    // 500 packets between two reports, one in 50 dropped: the 64-packet mask of
    // the first sketch would have counted most of them as lost.
    let now = Instant::from_micros(1_000_000);
    let mut client = End::new(Role::Initiator, now);
    let mut pop = End::new(Role::Responder, now);
    for i in 0..500u32 {
        let p = client.send_data(now, 1200).unwrap();
        if i % 50 != 25 {
            pop.receive(now, &p);
        }
    }
    // A challenge (the PoP has not validated the path yet), then the status.
    let control = pop.flush_control(now + ms(1));
    assert_eq!(control.len(), 2);
    for p in &control {
        client.receive(now + ms(20), p);
    }
    // The holes are not 9/8 RTT old yet: they could still be reordering.
    assert_eq!(client.path.counters(), (490, 0));
    // The next report, later, declares them lost.
    let control = pop.flush_control(now + ms(41));
    assert!(!control.is_empty());
    for p in &control {
        client.receive(now + ms(60), p);
    }
    let (acked, lost) = client.path.counters();
    assert_eq!((acked, lost), (490, 10));
    assert_eq!(client.path.bytes_in_flight(), 0);
}

#[test]
fn config_defaults_follow_the_brief() {
    let c = PathConfig::default();
    assert_eq!(c.feedback_interval, ms(20));
    assert_eq!(c.suspect_intervals, 3);
}

#[test]
fn a_dead_path_does_not_revive_when_it_becomes_idle() {
    // Regression: going idle raises the silence threshold from 60 ms to 3 s;
    // that alone must not bring a dead path back to Active.
    let mut pair = Pair::new(ms(10));
    pair.establish();
    pair.up = false;
    pair.run(ms(700), Some(ms(10)));
    assert_eq!(pair.client.state(), PathState::Standby);
    pair.run(ms(3000), None); // no more data: the path goes idle
    assert_eq!(pair.client.state(), PathState::Standby);
}
