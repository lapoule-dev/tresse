//! Tagged (reliable) payloads, ADR 0009: one sender spread over every path
//! with room, every loss reported, nothing left behind by a cut.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod sim;

use std::collections::{BTreeSet, VecDeque};
use std::time::Duration;

use sim::{Link, World, ms};
use tresse_core::{PathConfig, SessionError};
use tresse_proto::Class;

const LEN: usize = 1200;

fn capped(delay: u64, kbps: u64, carrier: u32) -> Link {
    let mut l = Link::new(delay, carrier);
    l.rate_kbps = kbps;
    l.buffer = ms(60);
    l
}

/// A greedy reliable sender: lost tags first, then new ones, while the
/// session accepts. Returns the tags acknowledged and the ones lost.
struct Sender {
    next: u32,
    resend: VecDeque<u32>,
    acked: BTreeSet<u32>,
    lost: u64,
    abandoned_on: Vec<u8>,
}

impl Sender {
    fn new() -> Self {
        Self {
            next: 0,
            resend: VecDeque::new(),
            acked: BTreeSet::new(),
            lost: 0,
            abandoned_on: Vec::new(),
        }
    }

    fn collect(&mut self, w: &mut World) {
        while let Some(o) = w.client.poll_outcome() {
            if o.acked {
                self.acked.insert(o.tag);
            } else if !self.acked.contains(&o.tag) {
                self.lost += 1;
                self.abandoned_on.push(o.path_id);
                self.resend.push_back(o.tag);
            }
        }
    }

    fn pump(&mut self, w: &mut World, limit: Option<u32>) {
        self.collect(w);
        loop {
            let (tag, fresh) = match self.resend.front() {
                Some(&t) => (t, false),
                None if limit.is_some_and(|l| self.next >= l) => return,
                None => (self.next, true),
            };
            match w.client_send_tagged(tag, LEN) {
                Ok(_) => {
                    if fresh {
                        self.next += 1;
                    } else {
                        self.resend.pop_front();
                    }
                }
                Err(SessionError::Congested | SessionError::NoPath) => return,
                Err(e) => panic!("{e:?}"),
            }
        }
    }
}

fn unique_at_pop(w: &World, from: tresse_core::Instant) -> usize {
    w.pop_received()
        .iter()
        .filter(|r| r.class == Class::Stripe && r.at >= from)
        .map(|r| u32::from_be_bytes(r.payload[..4].try_into().unwrap()))
        .collect::<BTreeSet<_>>()
        .len()
}

#[test]
fn one_sender_uses_both_capped_links() {
    let mut w = World::new(
        vec![capped(15, 30_000, 1), capped(25, 15_000, 2)],
        PathConfig::default(),
    );
    let mut s = Sender::new();
    w.run(Duration::from_secs(1), |w, _| s.pump(w, None));
    let lost0 = s.lost;
    let from = w.now;
    w.run(Duration::from_secs(3), |w, _| s.pump(w, None));
    let steady_lost = s.lost - lost0;
    let srtt: Vec<u128> = w
        .client
        .paths()
        .map(|p| p.rtt().srtt().as_millis())
        .collect();
    let got = unique_at_pop(&w, from);
    let kbps = got as u64 * LEN as u64 * 8 / 3 / 1000;
    let per_path: Vec<usize> = (0..2)
        .map(|p| {
            w.pop_received()
                .iter()
                .filter(|r| r.at >= from && r.path_id == p)
                .count()
        })
        .collect();
    println!(
        "goodput {kbps} kbit/s of 45000 (payload), per path {per_path:?}, \
         lost {} ({steady_lost} after start-up), srtt {srtt:?} ms",
        s.lost
    );
    // Payload only: headers and feedback take a few per cent of the links.
    assert!(kbps > 38_000, "aggregate goodput {kbps} kbit/s");
    assert!(per_path[0] > 0 && per_path[1] > 0);
    // Paced: the bottlenecks do not overflow once start-up is over, and
    // queueing stays a fraction of the base RTTs (30 and 50 ms).
    assert!(steady_lost < 50, "{steady_lost} losses after start-up");
    assert!(srtt[0] < 60 && srtt[1] < 90, "queueing: srtt {srtt:?} ms");
}

#[test]
fn a_cut_gives_back_what_its_path_carried() {
    let mut w = World::new(
        vec![capped(15, 30_000, 1), capped(25, 15_000, 2)],
        PathConfig::default(),
    );
    let mut s = Sender::new();
    let total = 20_000;
    w.run(Duration::from_secs(1), |w, _| s.pump(w, Some(total)));
    w.links[0].up = false;
    w.run(Duration::from_secs(12), |w, _| s.pump(w, Some(total)));
    s.collect(&mut w);
    assert!(
        s.abandoned_on.contains(&0),
        "the cut path gave nothing back"
    );
    assert_eq!(s.acked.len(), total as usize, "every payload acknowledged");
    assert_eq!(
        unique_at_pop(&w, tresse_core::Instant::from_micros(0)),
        total as usize
    );
}

#[test]
fn losses_are_reported_and_repaired() {
    let mut a = capped(15, 30_000, 1);
    a.loss_permille = 20;
    let mut b = capped(25, 15_000, 2);
    b.loss_permille = 20;
    let mut w = World::new(vec![a, b], PathConfig::default());
    let mut s = Sender::new();
    let total = 15_000;
    w.run(Duration::from_secs(8), |w, _| s.pump(w, Some(total)));
    s.collect(&mut w);
    println!("lost {} of {total}", s.lost);
    assert!(s.lost > 100, "2 % loss must show: {}", s.lost);
    assert_eq!(s.acked.len(), total as usize);
}

/// An urgent payload goes on the best path and a copy on a second one: it
/// arrives whichever path loses everything, and is delivered once.
#[test]
fn urgent_payload_is_copied_on_a_second_path() {
    let delivered = |urgent: bool, lossy: usize| {
        let mut w = World::new(
            vec![capped(20, 20_000, 1), capped(40, 20_000, 2)],
            PathConfig::default(),
        );
        let mut s = Sender::new();
        w.run(Duration::from_secs(2), |w, _| s.pump(w, Some(500)));
        w.run(Duration::from_millis(500), |w, _| s.collect(w));
        let from = w.now;
        let marker = 0xABCD_0001u32;
        let mut payload = vec![0u8; LEN];
        payload[..4].copy_from_slice(&marker.to_be_bytes());
        w.links[lossy].loss_permille = 1000;
        w.send_tagged_with(true, &payload, marker, urgent).unwrap();
        w.run(Duration::from_millis(200), |_, _| {});
        w.pop_received()
            .iter()
            .filter(|r| r.at >= from && r.payload[..4] == marker.to_be_bytes())
            .count()
    };
    // Plain: lost when the path it took loses everything, so delivered in
    // one of the two cases. Urgent: delivered once in both.
    assert_eq!(delivered(false, 0) + delivered(false, 1), 1);
    assert_eq!(delivered(true, 0), 1);
    assert_eq!(delivered(true, 1), 1);
}

/// A cut while the other path's delay rises (a deep queue filling with the
/// moved load, a handover): that path becomes suspect too. With no path in service,
/// nothing was sent, so no fresh measurement came back, and the sender
/// stalled for good (the proxy's stall under a full 2 MiB window).
#[test]
fn a_cut_onto_a_deep_queue_does_not_stall() {
    let mut b = capped(25, 15_000, 2);
    b.buffer = ms(400);
    let mut w = World::new(vec![capped(15, 30_000, 1), b], PathConfig::default());
    let mut s = Sender::new();
    let total = 20_000;
    w.run(Duration::from_secs(1), |w, _| s.pump(w, Some(total)));
    w.links[0].up = false;
    w.links[1].delay += ms(150);
    w.run(Duration::from_secs(20), |w, _| s.pump(w, Some(total)));
    s.collect(&mut w);
    let states: Vec<_> = w
        .client
        .paths()
        .map(|p| (p.id(), p.state(), p.relative_delay_us()))
        .collect();
    assert_eq!(
        s.acked.len(),
        total as usize,
        "stalled: {} of {total} acknowledged, paths {states:?}",
        s.acked.len()
    );
}

/// As above, but the rise is brief (a queue that drains once the sender
/// stops): the last measurement stays high only if nothing is sent to
/// refresh it.
#[test]
fn a_cut_onto_a_brief_delay_peak_does_not_stall() {
    let mut w = World::new(
        vec![capped(15, 30_000, 1), capped(25, 15_000, 2)],
        PathConfig::default(),
    );
    let mut s = Sender::new();
    let total = 20_000;
    w.run(Duration::from_secs(1), |w, _| s.pump(w, Some(total)));
    w.links[0].up = false;
    w.links[1].delay += ms(150);
    w.run(ms(300), |w, _| s.pump(w, Some(total)));
    w.links[1].delay -= ms(150);
    w.run(Duration::from_secs(15), |w, _| s.pump(w, Some(total)));
    s.collect(&mut w);
    let states: Vec<_> = w
        .client
        .paths()
        .map(|p| (p.id(), p.state(), p.relative_delay_us()))
        .collect();
    assert_eq!(
        s.acked.len(),
        total as usize,
        "stalled: {} of {total} acknowledged, paths {states:?}",
        s.acked.len()
    );
}
