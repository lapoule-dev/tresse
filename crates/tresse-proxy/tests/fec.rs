//! Forward error correction of interactive flows (ADR 0018), end to end
//! over two lossy paths: random losses and bursts on each. An unmarked
//! two-way flow (a video call on random ports) is found interactive by its
//! behaviour and protected; a marked call (DSCP 46) is protected on top of
//! its duplication. With protection, both get back what the paths lost;
//! a link cut costs a protected flow nothing.
//!
//! Smoke tests in real time: they check that the real pieces fit
//! (capture, flow detection, drivers, egress), with loose thresholds. A
//! loaded CPU delays acknowledgements and moves the numbers by a few
//! percent; the exact quality thresholds are in `tresse-sim` (ADR 0020).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::net::UdpSocket;
use tokio::time::{Instant, sleep, sleep_until, timeout};
use tresse_adapt::Policy;
use tresse_adapt::udp::{build_udp, parse_udp};
use tresse_core::{PathConfig, PathMeta, PathState, Role, SessionConfig, SessionKeys};
use tresse_crypto::{NullModule, StreamCipher, StreamKeys};
use tresse_io::{
    BindSpec, Driver, DriverConfig, DriverHandle, MemDevice, MemPeer, PathBinding, StreamSetup,
    bind_udp,
};
use tresse_proto::mac::MacKey;
use tresse_proto::{Header, PayloadType};
use tresse_proxy::{Cidr, EgressPolicy, ProxyRules, UdpConfig, UdpEgress, UdpSplit, UdpStats};
use tresse_stream::Side;

/// The tests measure losses in real time: one at a time, so that none
/// takes the others' CPU (a starved driver loses what a link would not).
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
const LOCAL: &str = "127.0.0.1:0";

fn config(role: Role) -> DriverConfig {
    let (a, b) = (MacKey([1; 16]), MacKey([2; 16]));
    let keys = if role == Role::Initiator {
        SessionKeys { tx: a, rx: b }
    } else {
        SessionKeys { tx: b, rx: a }
    };
    DriverConfig {
        role,
        session_id: 12,
        keys,
        seed: [role as u8 + 5; 16],
        label_key: [5; 16],
        policy: Policy::Rules,
        path: PathConfig::default(),
        session: SessionConfig::default(),
        crypto_tick: Duration::from_millis(100),
    }
}

fn cipher(initiator: bool) -> StreamCipher {
    let (a, b) = ([7u8; 32], [8u8; 32]);
    let keys = if initiator {
        StreamKeys { seal: a, open: b }
    } else {
        StreamKeys { seal: b, open: a }
    };
    StreamCipher::new(&keys)
}

/// Losses of a mobile link (Gilbert-Elliott): `random` per thousand
/// packets in the good state; from it, a burst starts with probability
/// `burst` per thousand and loses every packet until it ends, with
/// probability 300 per thousand at each packet (bursts of 3 on average).
#[derive(Clone, Copy)]
struct Loss {
    random: u64,
    burst: u64,
}

/// The losses met by one sequence of packets.
struct Draw {
    rng: u64,
    bad: bool,
}

impl Draw {
    fn new(seed: u64) -> Self {
        Self {
            rng: seed | 1,
            bad: false,
        }
    }

    fn roll(&mut self) -> u64 {
        self.rng ^= self.rng << 13;
        self.rng ^= self.rng >> 7;
        self.rng ^= self.rng << 17;
        self.rng % 1000
    }

    fn lost(&mut self, loss: Loss) -> bool {
        if self.bad {
            self.bad = self.roll() >= 300;
            true
        } else if self.roll() < loss.burst {
            self.bad = true;
            true
        } else {
            self.roll() < loss.random
        }
    }
}

/// A link to `pop` with `delay` one way and `loss` each way, that loses
/// everything while `cut` is set. Returns the address clients send to.
///
/// The relayed datagrams have their own draw, each way: the k-th one meets
/// the same fate in every run of the same `seed`. With a single draw, the
/// acknowledgements, whose number depends on timing, decided which of them
/// were lost, and two runs to compare did not face the same losses.
async fn lossy(
    pop: SocketAddr,
    delay: Duration,
    loss: Loss,
    seed: u64,
    cut: Arc<AtomicBool>,
) -> SocketAddr {
    let s = Arc::new(UdpSocket::bind(LOCAL).await.unwrap());
    let addr = s.local_addr().unwrap();
    tokio::spawn(async move {
        let mut buf = [0u8; 2048];
        let mut client: Option<SocketAddr> = None;
        let mut draws = [0u64, 1, 2, 3].map(|i| Draw::new(seed.wrapping_add(i << 32)));
        loop {
            let (n, from) = s.recv_from(&mut buf).await.unwrap();
            let (dir, to) = if from == pop {
                let Some(c) = client else { continue };
                (1, c)
            } else {
                client = Some(from);
                (0, pop)
            };
            let relayed = Header::decode(&buf[..n]).is_ok_and(|(h, _)| {
                [PayloadType::DATAGRAM, PayloadType::DATAGRAM_CLEAR].contains(&h.payload_type)
            });
            let lost = draws[2 * dir + usize::from(relayed)].lost(loss);
            if lost || cut.load(Ordering::Relaxed) {
                continue;
            }
            let data = buf[..n].to_vec();
            let s = Arc::clone(&s);
            tokio::spawn(async move {
                sleep_until(Instant::now() + delay).await;
                let _ = s.send_to(&data, to).await;
            });
        }
    });
    addr
}

struct Setup {
    apps: MemPeer,
    handles: (DriverHandle, DriverHandle),
    /// Cuts the first path.
    cut: Arc<AtomicBool>,
}

async fn setup(fec: bool, loss: Loss) -> Setup {
    let pop_sock = Arc::new(bind_udp(&BindSpec::any(LOCAL.parse().unwrap())).unwrap());
    let pop_addr = pop_sock.local_addr().unwrap();
    let (pop_dev, pop_tun) = MemDevice::pair(64);
    std::mem::forget(pop_tun);
    let (pop_driver, pop) = Driver::new(config(Role::Responder), Arc::new(pop_dev), NullModule);
    let (pop_driver, _accepted) = pop_driver
        .with_streams(StreamSetup::new(cipher(false), Side::Responder))
        .unwrap();
    let (pop_driver, up) = pop_driver.with_datagrams().unwrap();
    tokio::spawn(pop_driver.run());
    pop.add_socket(pop_sock).await.unwrap();
    let policy = EgressPolicy {
        allow: vec!["127.0.0.0/8".parse::<Cidr>().unwrap()],
        ..EgressPolicy::default()
    };
    tokio::spawn(UdpEgress::new(Arc::new(policy)).run(up, pop.clone()));

    let (dev, apps) = MemDevice::pair(1024);
    let dev = Arc::new(dev);
    let stats = Arc::new(UdpStats::default());
    let (split, captured) =
        UdpSplit::new(Arc::clone(&dev), ProxyRules::default(), Arc::clone(&stats));
    let (driver, client) = Driver::new(config(Role::Initiator), Arc::new(split), NullModule);
    let (driver, _none) = driver
        .with_streams(StreamSetup::new(cipher(true), Side::Initiator))
        .unwrap();
    let (driver, down) = driver.with_datagrams().unwrap();
    tokio::spawn(driver.run());
    tokio::spawn(tresse_proxy::run_client(
        UdpConfig {
            fec,
            ..UdpConfig::default()
        },
        captured,
        down,
        client.clone(),
        dev,
        stats,
    ));
    let cut = Arc::new(AtomicBool::new(false));
    for (id, delay) in [(0u8, 10), (1, 20)] {
        let seed = 0x9e37_79b9 * (u64::from(id) + 1);
        let this = if id == 0 {
            Arc::clone(&cut)
        } else {
            Arc::new(AtomicBool::new(false))
        };
        let link = lossy(pop_addr, Duration::from_millis(delay), loss, seed, this).await;
        let sock = Arc::new(bind_udp(&BindSpec::any(LOCAL.parse().unwrap())).unwrap());
        let socket = client.add_socket(sock).await.unwrap();
        let binding = PathBinding {
            socket,
            remote: Some(link),
            learn: false,
        };
        let meta = PathMeta {
            carrier: 208_001 + u32::from(id),
            backup: false,
        };
        client.add_path(id, binding, meta).await.unwrap().unwrap();
    }
    timeout(Duration::from_secs(5), async {
        loop {
            let s = client.stats().await.unwrap();
            let active = s.paths.iter().filter(|p| p.state == PathState::Active);
            if active.count() == 2 {
                return;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("paths did not become active");
    Setup {
        apps,
        handles: (client, pop),
        cut,
    }
}

/// What reached each end, by datagram number.
struct Run {
    sent: u32,
    up: usize,
    down: usize,
}

impl Run {
    fn pct(&self) -> (f64, f64) {
        let p = |n: usize| n as f64 * 100.0 / f64::from(self.sent.max(1));
        (p(self.up), p(self.down))
    }
}

/// An application sends `len`-byte datagrams, `pps` a second for 3 s,
/// marked `dscp`, to a server that echoes them. With `cut`, the first
/// path loses everything from 1 s to 2 s.
async fn run(s: &mut Setup, len: usize, pps: u64, dscp: u8, cut: bool) -> Run {
    let server = Arc::new(UdpSocket::bind(LOCAL).await.unwrap());
    let server_addr = server.local_addr().unwrap();
    let up = Arc::new(Mutex::new(HashSet::new()));
    {
        let (server, up) = (Arc::clone(&server), Arc::clone(&up));
        tokio::spawn(async move {
            let mut buf = [0u8; 2048];
            loop {
                let (n, from) = server.recv_from(&mut buf).await.unwrap();
                up.lock()
                    .unwrap()
                    .insert(u32::from_be_bytes(buf[..4].try_into().unwrap()));
                let _ = server.send_to(&buf[..n], from).await;
            }
        });
    }
    let app = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 77, 0, 2)), 50_000);
    let mut down = HashSet::new();
    let mut tick = tokio::time::interval(Duration::from_micros(1_000_000 / pps));
    let start = Instant::now();
    let end = start + Duration::from_secs(3);
    let mut sent = 0u32;
    let mut buf = [0u8; 2048];
    let note = |pkt: Vec<u8>, down: &mut HashSet<u32>| {
        let p = parse_udp(&pkt).unwrap().payload;
        down.insert(u32::from_be_bytes(p[..4].try_into().unwrap()));
    };
    while Instant::now() < end {
        tokio::select! {
            _ = tick.tick() => {
                let t = start.elapsed();
                s.cut.store(
                    cut && t >= Duration::from_secs(1) && t < Duration::from_secs(2),
                    Ordering::Relaxed,
                );
                let mut payload = vec![0u8; len];
                payload[..4].copy_from_slice(&sent.to_be_bytes());
                let n = build_udp(app, server_addr, dscp, 64, &payload, &mut buf).unwrap();
                if s.apps.tx.try_send(buf[..n].to_vec()).is_ok() {
                    sent += 1;
                }
            }
            Some(pkt) = s.apps.rx.recv() => note(pkt, &mut down),
        }
    }
    while let Ok(Some(pkt)) = timeout(Duration::from_millis(300), s.apps.rx.recv()).await {
        note(pkt, &mut down);
    }
    let up = up.lock().unwrap();
    let missing = |got: &HashSet<u32>| (0..sent).filter(|n| !got.contains(n)).collect::<Vec<_>>();
    println!(
        "  missing: up {}, round trip {}",
        missing(&up).len(),
        missing(&down).len()
    );
    let up = up.len();
    Run {
        sent,
        up,
        down: down.len(),
    }
}

async fn report(name: &str, r: &Run, s: &Setup) {
    let (u, d) = r.pct();
    println!("{name}: sent {}, up {u:.1}% down {d:.1}%", r.sent);
    for (end, h) in [("client", &s.handles.0), ("pop", &s.handles.1)] {
        let st = h.stats().await.unwrap();
        println!(
            "  {end}: datagrams tx {} rx {}, {:?}",
            st.datagrams_tx, st.datagrams_rx, st.fec
        );
    }
}

/// 5 % random loss and bursts on each path, about 8 % in all.
const MOBILE: Loss = Loss {
    random: 50,
    burst: 10,
};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unmarked_video_flow_gets_back_what_the_paths_lose() {
    let _serial = SERIAL.lock().await;
    // 1000-byte datagrams at 300 a second each way: a video call.
    let mut bare = setup(false, MOBILE).await;
    let without = run(&mut bare, 1000, 300, 0, false).await;
    report("video, no FEC", &without, &bare).await;
    let mut prot = setup(true, MOBILE).await;
    let with = run(&mut prot, 1000, 300, 0, false).await;
    report("video, FEC", &with, &prot).await;
    let pst = prot.handles.0.stats().await.unwrap().fec;
    assert!(pst.protected > 0, "flow not found interactive");
    assert!(pst.recovered > 0 || prot.handles.1.stats().await.unwrap().fec.recovered > 0);
    let (bu, bd) = without.pct();
    let (wu, wd) = with.pct();
    // Striped over two paths, each frame crosses once: the paths' loss
    // shows; protected, most of it comes back (the exact share is tested
    // in `tresse-sim`, tests/fec.rs).
    assert!(bu < 96.0 && bd < 96.0, "the links were not lossy");
    assert!(wu > 95.0 && wd > 93.0, "up {wu:.1}% down {wd:.1}%");
    assert!(
        (100.0 - wu) * 2.0 < 100.0 - bu,
        "up {wu:.1}% against {bu:.1}%"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_marked_call_gets_back_what_both_copies_lose() {
    let _serial = SERIAL.lock().await;
    // 160-byte datagrams at 50 a second, marked expedited forwarding:
    // duplicated on both paths, a datagram is lost when both copies are.
    let (mut bare, mut prot) = tokio::join!(setup(false, MOBILE), setup(true, MOBILE));
    let (without, with) = tokio::join!(
        run(&mut bare, 160, 50, 46, false),
        run(&mut prot, 160, 50, 46, false)
    );
    report("call, no FEC", &without, &bare).await;
    report("call, FEC", &with, &prot).await;
    assert!(prot.handles.0.stats().await.unwrap().fec.protected > 0);
    let lost = |r: &Run| 2 * r.sent as usize - r.up - r.down.min(r.up);
    // Round trips lost, both legs: protected, few (at most one in 150 in
    // `tresse-sim`).
    let (wu, wd) = with.pct();
    assert!(wu > 97.0 && wd > 97.0, "up {wu:.1}% down {wd:.1}%");
    assert!(
        lost(&with) <= lost(&without),
        "{} against {}",
        lost(&with),
        lost(&without)
    );
}

/// No random loss: one of the two paths is cut for a second.
const CLEAN: Loss = Loss {
    random: 0,
    burst: 0,
};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_link_cut_costs_a_protected_flow_nothing() {
    let _serial = SERIAL.lock().await;
    // Striped frames lost on the cut path are reinjected on the other
    // (ADR 0013) whether the flow is protected or not; protection must
    // not get in the way.
    let mut bare = setup(false, CLEAN).await;
    let without = run(&mut bare, 1000, 300, 0, true).await;
    report("video, cut, no FEC", &without, &bare).await;
    let mut prot = setup(true, CLEAN).await;
    let with = run(&mut prot, 1000, 300, 0, true).await;
    report("video, cut, FEC", &with, &prot).await;
    for (name, r) in [("no FEC", &without), ("FEC", &with)] {
        let (u, d) = r.pct();
        assert!(u > 98.0 && d > 98.0, "{name}: up {u:.1}% down {d:.1}%");
    }
}
