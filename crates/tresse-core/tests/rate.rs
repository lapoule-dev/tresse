//! Rate control (ADR 0007): per-path window for bulk, interactive traffic
//! never held back, bulk leaves a lossy path.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod sim;

use sim::*;
use tresse_core::{PathConfig, SessionError};
use tresse_proto::Class;

#[test]
fn window_follows_measured_bandwidth() {
    let mut w = World::new(vec![Link::new(10, 1)], PathConfig::default());
    let floor = u64::from(PathConfig::default().min_cwnd);
    w.run(ms(500), |_, _| {});
    assert_eq!(
        w.client.path(0).unwrap().cwnd(),
        floor,
        "floor before any data"
    );

    // About 48 Mbit/s of bulk for two seconds.
    w.run(ms(2000), |w, _| {
        for _ in 0..5 {
            w.client_send(Class::Bulk, 9, 1200);
        }
    });
    let p = w.client.path(0).unwrap();
    println!(
        "bandwidth {} kbit/s, cwnd {} B",
        p.bandwidth_kbps(),
        p.cwnd()
    );
    assert!(
        p.bandwidth_kbps() > 20_000,
        "bandwidth {}",
        p.bandwidth_kbps()
    );
    assert!(p.cwnd() > floor, "cwnd {}", p.cwnd());
}

#[test]
fn full_window_drops_bulk_but_never_interactive() {
    let mut w = World::new(vec![Link::new(10, 1)], PathConfig::default());
    w.run(ms(500), |_, _| {});
    // A burst far above the floor window, within one instant.
    let mut congested = 0;
    for _ in 0..400 {
        match w.try_client_send(Class::Bulk, 9, 1200) {
            Ok(()) => {}
            Err(SessionError::Congested) => congested += 1,
            Err(e) => panic!("unexpected {e:?}"),
        }
    }
    assert!(congested > 100, "only {congested} bulk packets refused");
    for _ in 0..20 {
        w.try_client_send(Class::Rt, 1, 160).unwrap();
        w.try_client_send(Class::Ctrl, 2, 60).unwrap();
    }
    // Once acknowledged, the window opens again.
    w.run(ms(200), |_, _| {});
    w.try_client_send(Class::Bulk, 9, 1200).unwrap();
}

#[test]
fn bulk_leaves_a_lossy_path() {
    // Path 0 is fast but loses 20 %; path 1 is slower and clean.
    let mut lossy = Link::new(10, 1);
    lossy.loss_permille = 200;
    let mut w = World::new(vec![lossy, Link::new(30, 2)], PathConfig::default());
    w.run(ms(500), |_, _| {});
    w.run(ms(2000), |w, _| w.client_send(Class::Bulk, 9, 1200));
    let late = w.now;
    w.run(ms(1000), |w, _| w.client_send(Class::Bulk, 9, 1200));
    let (mut on0, mut on1) = (0, 0);
    for r in w.pop_received() {
        if matches!(r.class, Class::Bulk | Class::Stripe) && r.at >= late {
            if r.path_id == 0 { on0 += 1 } else { on1 += 1 }
        }
    }
    let l = w.client.path(0).unwrap().loss_q16();
    println!("loss on path 0: {l}/65536");
    println!("last second: {on0} bulk packets on the lossy path, {on1} on the clean one");
    assert!(
        on1 > 4 * on0,
        "bulk stayed on the lossy path ({on0} vs {on1})"
    );
}

#[test]
fn reordering_is_not_loss() {
    // 30 ms each way plus up to 6 ms of jitter: heavy reordering at
    // 5 packets per millisecond, no loss at all.
    let mut a = Link::new(15, 1);
    a.jitter = ms(6);
    let mut b = Link::new(25, 2);
    b.jitter = ms(6);
    let mut w = World::new(vec![a, b], PathConfig::default());
    w.run(ms(500), |_, _| {});
    w.run(ms(3000), |w, _| {
        for _ in 0..5 {
            w.client_send(Class::Bulk, 9, 1200);
        }
    });
    for id in 0..2 {
        let p = w.client.path(id).unwrap();
        let (acked, lost) = (p.counters(), p.loss_q16());
        println!("path {id}: counters {acked:?}, loss {lost}/65536");
        assert!(
            p.loss_q16() < tresse_core::session::LOSS_MOVE / 4,
            "path {id} sees loss {lost}"
        );
    }
}

#[test]
fn startup_ends_at_the_bottleneck_rate() {
    // 20 Mbit/s bottleneck, 20 ms each way; the sender offers 48 Mbit/s.
    let mut l = Link::new(20, 1);
    l.rate_kbps = 20_000;
    let mut w = World::new(vec![l], PathConfig::default());
    w.run(ms(500), |_, _| {});
    assert!(w.client.path(0).unwrap().in_startup());
    let mut left_at = None;
    w.run(ms(4000), |w, i| {
        for _ in 0..5 {
            w.client_send(Class::Bulk, 9, 1200);
        }
        if left_at.is_none() && !w.client.path(0).unwrap().in_startup() {
            left_at = Some(i);
        }
    });
    let p = w.client.path(0).unwrap();
    println!(
        "start-up left after {left_at:?} ms; estimate {} kbit/s, cwnd {} B, loss {}/65536",
        p.bandwidth_kbps(),
        p.cwnd(),
        p.loss_q16()
    );
    assert!(left_at.is_some_and(|t| t < 2000), "start-up never ended");
    assert!(!p.in_startup());
    // The estimate is the bottleneck's rate (wire bytes, headers included).
    let bw = p.bandwidth_kbps();
    assert!((18_000..=22_000).contains(&bw), "estimate {bw} kbit/s");
}

#[test]
fn an_idle_path_stays_in_startup() {
    // Only interactive traffic: rounds never fill the window, so nothing
    // is learnt about the link and start-up must not end.
    let mut w = World::new(vec![Link::new(20, 1)], PathConfig::default());
    w.run(ms(3000), |w, i| {
        if i.is_multiple_of(20) {
            w.client_send(Class::Rt, 1, 160);
        }
    });
    assert!(w.client.path(0).unwrap().in_startup());
}
