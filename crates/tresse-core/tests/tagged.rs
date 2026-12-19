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

/// The last payloads a sender has are lost, and nothing is sent after
/// them: they must still be declared lost (a tail loss). Otherwise they
/// stay in flight for good, the stream's window stays full, and nothing new
/// is ever sent (the proxy stalled this way).
#[test]
fn a_lost_tail_is_declared_lost() {
    let mut w = World::new(
        vec![capped(15, 30_000, 1), capped(25, 15_000, 2)],
        PathConfig::default(),
    );
    let mut s = Sender::new();
    w.run(Duration::from_secs(1), |w, _| s.pump(w, Some(2_000)));
    let sent = s.next;
    // The tail: a few payloads into links that drop them, then silence.
    w.links[0].loss_permille = 1000;
    w.links[1].loss_permille = 1000;
    let tail = sent + 8;
    w.run(ms(5), |w, _| s.pump(w, Some(tail)));
    w.links[0].loss_permille = 0;
    w.links[1].loss_permille = 0;
    // No new payload: only feedback and outcomes may resolve the tail. The
    // peer keeps sending (interactive traffic), so the paths stay in
    // service: their silence does not give the tail back.
    w.run(Duration::from_secs(3), |w, i| {
        if i % 20 == 0 {
            w.pop_send(Class::Rt, 7, 200);
        }
        s.collect(w);
    });
    let lost_tail = s.resend.iter().filter(|&&t| t >= sent).count();
    assert!(s.next > sent, "the tail was not sent");
    let states: Vec<_> = w.client.paths().map(|p| p.state()).collect();
    assert!(
        states.iter().all(|s| *s == tresse_core::PathState::Active),
        "the paths left service: {states:?}"
    );
    assert_eq!(
        lost_tail,
        (s.next - sent) as usize,
        "tail of {} payloads, {lost_tail} declared lost",
        s.next - sent
    );
}

/// As [`a_lost_tail_is_declared_lost`], with no traffic at all from the
/// peer afterwards: the sender has nothing more to send (its peer's credit
/// is used up) and the peer has nothing to say. Only feedback may resolve
/// the tail (the user-space TCP test stalled this way under CPU load).
#[test]
fn a_lost_tail_is_declared_lost_without_return_traffic() {
    let mut w = World::new(vec![capped(15, 30_000, 1)], PathConfig::default());
    let mut s = Sender::new();
    w.run(Duration::from_secs(1), |w, _| s.pump(w, Some(2_000)));
    let sent = s.next;
    w.links[0].loss_permille = 1000;
    let tail = sent + 4;
    w.run(ms(5), |w, _| s.pump(w, Some(tail)));
    w.links[0].loss_permille = 0;
    w.run(Duration::from_secs(3), |w, _| s.collect(w));
    let lost_tail = s.resend.iter().filter(|&&t| t >= sent).count();
    let paths: Vec<_> = w
        .client
        .paths()
        .map(|p| (p.state(), p.bytes_in_flight()))
        .collect();
    assert!(s.next > sent, "the tail was not sent");
    assert_eq!(
        lost_tail,
        (s.next - sent) as usize,
        "tail of {} payloads, {lost_tail} declared lost, paths {paths:?}",
        s.next - sent
    );
}

/// A queue that keeps the delay of a path hovering at the threshold of a
/// delay shift (60 ms above its floor) must not take the path in and out of
/// service at every report: each exit gives back what is in flight, the
/// sender resends it at once, the queue stays full, and the path flaps for
/// good (the proxy stalled this way, about 250 exits a second).
#[test]
fn a_delay_hovering_at_the_threshold_does_not_flap() {
    let mut w = World::new(
        vec![capped(15, 30_000, 1), capped(25, 15_000, 2)],
        PathConfig::default(),
    );
    let mut s = Sender::new();
    w.run(Duration::from_secs(1), |w, _| s.pump(w, None));
    let base = w.links[1].delay;
    let given_back = |s: &Sender| s.abandoned_on.iter().filter(|&&p| p == 1).count();
    let before = given_back(&s);
    let acked_before = s.acked.len();
    w.run(Duration::from_secs(5), |w, i| {
        // 55 ms then 66 ms above the floor, switching every 30 ms.
        w.links[1].delay = base + if (i / 30) % 2 == 0 { ms(55) } else { ms(66) };
        s.pump(w, None);
    });
    let flaps = given_back(&s) - before;
    let progress = s.acked.len() - acked_before;
    assert!(
        flaps < 2_000,
        "path B gave back {flaps} payloads in 5 s ({progress} acknowledged)"
    );
    assert!(progress > 10_000, "only {progress} acknowledged in 5 s");
}

/// What one host pause did: transitions seen at each end, payloads given
/// back, throughput before and after, the estimate of path A before and
/// after.
#[derive(Debug)]
struct PauseOutcome {
    client_suspects: usize,
    pop_suspects: usize,
    given_back: u64,
    before_kbps: u64,
    after_kbps: u64,
    bw_before: u32,
    bw_after: u32,
    /// Losses the client's paths declared from feedback (not give-backs).
    declared_lost: u64,
    /// Datagrams the links really dropped meanwhile.
    tail_drops: u64,
}

/// Bulk from the client over two capped links; one end pauses for `d`.
fn host_pause(pop: bool, d: Duration, timers_first: bool) -> PauseOutcome {
    use tresse_core::{Event, PathState};
    let mut w = World::new(
        vec![capped(15, 30_000, 1), capped(25, 15_000, 2)],
        PathConfig::default(),
    );
    let mut s = Sender::new();
    let mut suspects = [0usize; 2];
    let tick = |w: &mut World, s: &mut Sender, suspects: &mut [usize; 2]| {
        if !w.is_paused(false) {
            s.pump(w, None);
        }
        for (i, sess) in [&mut w.client, &mut w.pop].into_iter().enumerate() {
            while let Some(e) = sess.poll_event() {
                if let Event::Path(t) = e
                    && t.to == PathState::Suspect
                {
                    suspects[i] += 1;
                }
            }
        }
    };
    w.run(Duration::from_secs(2), |w, _| {
        tick(w, &mut s, &mut suspects)
    });
    let a0 = s.acked.len();
    w.run(Duration::from_secs(1), |w, _| {
        tick(w, &mut s, &mut suspects)
    });
    let before = (s.acked.len() - a0) as u64;
    let bw_before = w.client.paths().next().unwrap().bandwidth_kbps();
    let lost0 = s.lost;
    let declared = |w: &World| w.client.paths().map(|p| p.counters().1).sum::<u64>();
    let declared0 = declared(&w);
    let drops0 = w.tail_drops;
    suspects = [0, 0];
    w.pause(pop, d, timers_first);
    w.run(d + ms(500), |w, _| tick(w, &mut s, &mut suspects));
    let bw_after = w.client.paths().next().unwrap().bandwidth_kbps();
    let a1 = s.acked.len();
    w.run(Duration::from_secs(1), |w, _| {
        tick(w, &mut s, &mut suspects)
    });
    let after = (s.acked.len() - a1) as u64;
    let kbps = |n: u64| n * LEN as u64 * 8 / 1000;
    PauseOutcome {
        client_suspects: suspects[0],
        pop_suspects: suspects[1],
        given_back: s.lost - lost0,
        before_kbps: kbps(before),
        after_kbps: kbps(after),
        bw_before,
        bw_after,
        declared_lost: declared(&w) - declared0,
        tail_drops: w.tail_drops - drops0,
    }
}

/// A host paused (descheduled, loaded) for 0 to 200 ms, at either end, in
/// the middle of a transfer over two capped links. The paused end must not
/// judge its paths on what queued meanwhile; the other end, which does see
/// a real silence of every path, must keep what was in flight rather than
/// give it back; nothing may overflow the links on resumption; the
/// throughput and the estimates must come back to where they were.
#[test]
fn a_host_pause_costs_nothing() {
    for (pop, d, first) in [
        (true, ms(200), false),
        (false, ms(200), false),
        (false, ms(200), true),
        (true, ms(50), false),
        (false, ms(50), false),
        (true, ms(0), false),
    ] {
        let o = host_pause(pop, d, first);
        let case = format!("{} paused {d:?}: {o:?}", if pop { "pop" } else { "client" });
        let paused_suspects = if pop {
            o.pop_suspects
        } else {
            o.client_suspects
        };
        assert_eq!(paused_suspects, 0, "{case}");
        assert_eq!(o.given_back, 0, "{case}");
        assert_eq!(o.tail_drops, 0, "{case}");
        assert_eq!(o.declared_lost, 0, "{case}");
        assert!(o.after_kbps * 100 >= o.before_kbps * 95, "{case}");
        assert!(
            u64::from(o.bw_after) * 10 >= u64::from(o.bw_before) * 9,
            "{case}"
        );
    }
}

/// Timers of a real host fire late (a loaded runner, a coarse clock): the
/// sender below is woken every 5 ms, five times the pacing quantum. The
/// pace it missed must be caught up. Otherwise the link carries less than
/// the pace, that shortfall becomes the next bandwidth estimate, and the
/// rate falls without end on an idle link (137 to 4 Mbit/s over loopback).
#[test]
fn late_wake_ups_do_not_lower_the_estimate() {
    const LINK: u64 = 50_000;
    let mut w = World::new(vec![capped(1, LINK, 1)], PathConfig::default());
    let mut s = Sender::new();
    let mut each = |w: &mut World, i: u64| {
        if i.is_multiple_of(5) {
            s.pump(w, None);
        }
    };
    w.run(Duration::from_secs(2), &mut each);
    let from = w.now;
    let mut lowest = u32::MAX;
    for _ in 0..10 {
        w.run(Duration::from_secs(1), &mut each);
        lowest = lowest.min(w.client.path(0).unwrap().bandwidth_kbps());
    }
    let kbps = unique_at_pop(&w, from) as u64 * LEN as u64 * 8 / 10 / 1000;
    println!(
        "goodput {kbps} kbit/s of {LINK}, lowest estimate {lowest} kbit/s, lost {}",
        s.lost
    );
    assert!(
        u64::from(lowest) > LINK * 8 / 10,
        "estimate fell to {lowest}"
    );
    assert!(kbps > LINK * 8 / 10, "goodput {kbps} kbit/s");
}

/// A download that takes all it can get leaves its room to a video on the
/// same paths: its window is the smaller one (ADR 0034).
#[test]
fn a_download_leaves_room_to_a_video() {
    let mut w = World::new(
        vec![capped(15, 8_000, 1), capped(25, 4_000, 2)],
        PathConfig::default(),
    );
    let mut s = Sender::new();
    w.run(Duration::from_secs(2), |w, _| s.pump(w, None));
    let (mut offered, mut refused) = (0u32, 0u32);
    let before = s.next;
    w.run(Duration::from_secs(5), |w, i| {
        // 2 Mbit/s of video, before the download takes its turn.
        if i % 4 == 0 {
            offered += 1;
            refused += u32::from(w.try_client_send(Class::Stripe, 5, 1000).is_err());
        }
        s.pump(w, None);
    });
    let download = u64::from(s.next - before) * 1200 * 8 / 5_000;
    println!("video: {refused} of {offered} refused; download {download} kbit/s");
    // 94 of 1250 measured, 1011 when the download had the wider window. The
    // relay holds what is refused and offers it again.
    assert!(refused * 10 <= offered, "{refused} of {offered} refused");
    assert!(download > 6_000, "the download got {download} kbit/s");
}
