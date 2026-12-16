//! A striped UDP flow over two shaped paths (ADR 0016): the relay carries
//! more than either path, and the application sees its datagrams in order
//! although the paths' delays differ.
//!
//! A smoke test in real time, with loose thresholds: the exact ones are in
//! `tresse-sim` (tests/stripe.rs, ADR 0020), where a loaded CPU cannot
//! move them.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::Ordering;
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
use tresse_proxy::{Cidr, EgressPolicy, ProxyRules, UdpConfig, UdpEgress, UdpSplit, UdpStats};
use tresse_stream::Side;

const LOCAL: &str = "127.0.0.1:0";
const LEN: usize = 1200;

fn config(role: Role) -> DriverConfig {
    let (a, b) = (MacKey([1; 16]), MacKey([2; 16]));
    let keys = if role == Role::Initiator {
        SessionKeys { tx: a, rx: b }
    } else {
        SessionKeys { tx: b, rx: a }
    };
    DriverConfig {
        role,
        session_id: 11,
        keys,
        seed: [role as u8 + 3; 16],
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

/// Idle time a shaped link may carry over (10 kB at 4 Mbit/s).
const CREDIT: Duration = Duration::from_millis(20);

/// A link to `pop`: `rate_kbps` each way with 60 ms of buffer, then
/// `delay`. Returns the address clients send to.
async fn shaped(pop: SocketAddr, rate_kbps: u64, delay: Duration) -> SocketAddr {
    let s = Arc::new(UdpSocket::bind(LOCAL).await.unwrap());
    let addr = s.local_addr().unwrap();
    tokio::spawn(async move {
        let mut buf = [0u8; 2048];
        let mut client: Option<SocketAddr> = None;
        let mut free = [Instant::now(), Instant::now()];
        loop {
            let (n, from) = s.recv_from(&mut buf).await.unwrap();
            let (dir, to) = if from == pop {
                let Some(c) = client else { continue };
                (1, c)
            } else {
                client = Some(from);
                (0, pop)
            };
            let now = Instant::now();
            // A link idle for at most CREDIT before this packet is taken as
            // busy until now: a stall of this task (a loaded host), with the
            // packets waiting in its socket, then costs the link no
            // capacity. A token bucket of CREDIT at the link's rate.
            let start = free[dir].max(now - CREDIT);
            let done = start + Duration::from_micros(n as u64 * 8_000 / rate_kbps);
            if done - now > Duration::from_millis(60) {
                continue; // Tail drop.
            }
            free[dir] = done;
            let data = buf[..n].to_vec();
            let s = Arc::clone(&s);
            tokio::spawn(async move {
                sleep_until(done + delay).await;
                let _ = s.send_to(&data, to).await;
            });
        }
    });
    addr
}

struct Setup {
    apps: MemPeer,
    client: Arc<UdpStats>,
    pop: Arc<UdpStats>,
    handles: (DriverHandle, DriverHandle),
}

async fn setup(stripe: bool) -> Setup {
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
    let egress = UdpEgress::new(Arc::new(policy));
    let pop_stats = Arc::clone(&egress.stats);
    tokio::spawn(egress.run(up, pop.clone()));

    let (dev, apps) = MemDevice::pair(1024);
    let dev = Arc::new(dev);
    let client_stats = Arc::new(UdpStats::default());
    let (split, captured) = UdpSplit::new(
        Arc::clone(&dev),
        ProxyRules::default(),
        Arc::clone(&client_stats),
    );
    let (driver, client) = Driver::new(config(Role::Initiator), Arc::new(split), NullModule);
    let (driver, _none) = driver
        .with_streams(StreamSetup::new(cipher(true), Side::Initiator))
        .unwrap();
    let (driver, down) = driver.with_datagrams().unwrap();
    tokio::spawn(driver.run());
    tokio::spawn(tresse_proxy::run_client(
        UdpConfig {
            stripe,
            ..UdpConfig::default()
        },
        captured,
        down,
        client.clone(),
        dev,
        Arc::clone(&client_stats),
    ));
    // 4 Mbit/s each; 5 and 25 ms one way.
    for (id, delay) in [(0u8, 5), (1, 25)] {
        let link = shaped(pop_addr, 4_000, Duration::from_millis(delay)).await;
        let sock = Arc::new(bind_udp(&BindSpec::any(LOCAL.parse().unwrap())).unwrap());
        let socket = client.add_socket(sock).await.unwrap();
        let binding = PathBinding {
            socket,
            remote: Some(link),
            learn: false,
        };
        client
            .add_path(
                id,
                binding,
                PathMeta {
                    carrier: 208_001 + u32::from(id),
                    backup: false,
                },
            )
            .await
            .unwrap()
            .unwrap();
    }
    timeout(Duration::from_secs(5), async {
        loop {
            let s = client.stats().await.unwrap();
            if s.paths
                .iter()
                .filter(|p| p.state == PathState::Active)
                .count()
                == 2
            {
                return;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("paths did not become active");
    Setup {
        apps,
        client: client_stats,
        pop: pop_stats,
        handles: (client, pop),
    }
}

/// Numbers in arrival order, and how many arrived after a higher one.
#[derive(Default)]
struct Order {
    got: Vec<u32>,
}

impl Order {
    fn note(&mut self, payload: &[u8]) {
        self.got
            .push(u32::from_be_bytes(payload[..4].try_into().unwrap()));
    }

    fn inversions(&self) -> usize {
        let mut high = None;
        let mut n = 0;
        for &x in &self.got {
            match high {
                Some(h) if x < h => n += 1,
                _ => high = Some(x),
            }
        }
        n
    }
}

struct Run {
    sent: usize,
    up: Order,
    down: Order,
    acked: Vec<u64>,
}

/// An application sends `LEN`-byte datagrams at 6 Mbit/s for 3 s to a
/// server that echoes them.
async fn run(stripe: bool) -> (Run, Setup) {
    let mut s = setup(stripe).await;
    let server = Arc::new(UdpSocket::bind(LOCAL).await.unwrap());
    let server_addr = server.local_addr().unwrap();
    let up = Arc::new(Mutex::new(Order::default()));
    {
        let (server, up) = (Arc::clone(&server), Arc::clone(&up));
        tokio::spawn(async move {
            let mut buf = [0u8; 2048];
            loop {
                let (n, from) = server.recv_from(&mut buf).await.unwrap();
                up.lock().unwrap().note(&buf[..n]);
                let _ = server.send_to(&buf[..n], from).await;
            }
        });
    }
    let app = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 77, 0, 2)), 4433);
    let mut down = Order::default();
    let every = Duration::from_micros(LEN as u64 * 8_000 / 6_000);
    let mut tick = tokio::time::interval(every);
    let end = Instant::now() + Duration::from_secs(3);
    let mut sent = 0u32;
    let mut buf = [0u8; 2048];
    while Instant::now() < end {
        tokio::select! {
            _ = tick.tick() => {
                let mut payload = vec![0u8; LEN];
                payload[..4].copy_from_slice(&sent.to_be_bytes());
                let n = build_udp(app, server_addr, 0, 64, &payload, &mut buf).unwrap();
                if s.apps.tx.try_send(buf[..n].to_vec()).is_ok() {
                    sent += 1;
                }
            }
            Some(pkt) = s.apps.rx.recv() => {
                down.note(parse_udp(&pkt).unwrap().payload);
            }
        }
    }
    // The last replies.
    while let Ok(Some(pkt)) = timeout(Duration::from_millis(300), s.apps.rx.recv()).await {
        down.note(parse_udp(&pkt).unwrap().payload);
    }
    let acked = s
        .handles
        .0
        .stats()
        .await
        .unwrap()
        .paths
        .iter()
        .map(|p| p.acked)
        .collect();
    let up = std::mem::take(&mut *up.lock().unwrap());
    let r = Run {
        sent: sent as usize,
        up,
        down,
        acked,
    };
    (r, s)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_striped_flow_beats_one_path_and_stays_in_order() {
    let (one, _) = run(false).await;
    let (both, s) = run(true).await;
    let pct = |n: usize, of: usize| n * 100 / of.max(1);
    println!(
        "one path: up {}% down {}%, inversions up {} down {}, acked per path {:?}",
        pct(one.up.got.len(), one.sent),
        pct(one.down.got.len(), one.sent),
        one.up.inversions(),
        one.down.inversions(),
        one.acked,
    );
    println!(
        "striped: up {}% down {}%, inversions up {} down {}, acked per path {:?}; \
         reordered up {} down {}, skipped up {} down {}, late up {} down {}",
        pct(both.up.got.len(), both.sent),
        pct(both.down.got.len(), both.sent),
        both.up.inversions(),
        both.down.inversions(),
        both.acked,
        s.pop.reordered.load(Ordering::Relaxed),
        s.client.reordered.load(Ordering::Relaxed),
        s.pop.skipped.load(Ordering::Relaxed),
        s.client.skipped.load(Ordering::Relaxed),
        s.pop.late.load(Ordering::Relaxed),
        s.client.late.load(Ordering::Relaxed),
    );
    for (end, h) in [("client", &s.handles.0), ("pop", &s.handles.1)] {
        let st = h.stats().await.unwrap();
        println!(
            "{end}: datagrams tx {} rx {} dropped {}, {:?}, paths {:?}",
            st.datagrams_tx,
            st.datagrams_rx,
            st.datagrams_dropped,
            st.fec,
            st.paths
                .iter()
                .map(|p| (p.acked, p.lost, p.srtt.as_millis(), p.state))
                .collect::<Vec<_>>()
        );
    }
    // 6 Mbit/s offered, 4 Mbit/s per path: one path carries at most two
    // thirds; both carry it all once warmed up. The echo is two-way and
    // balanced, so it is protected (ADR 0018): its repairs find no spare
    // room on the loaded paths and do not take theirs.
    let (one_up, up, down) = (
        pct(one.up.got.len(), one.sent),
        pct(both.up.got.len(), both.sent),
        pct(both.down.got.len(), both.sent),
    );
    assert!(one_up < 75, "one path carried {one_up}%");
    // Real sockets and real time: a loaded runner pauses the test itself
    // (83 % and 80 % seen on macOS CI). The floors here only show that
    // both paths carry; the figures are held in the simulator
    // (tresse-sim, tests/stripe.rs).
    assert!(up > 75 && down > 70, "striped: up {up}% down {down}%");
    assert!(up > one_up + 10, "striped {up}% against one path {one_up}%");
    // The reorder buffers hide the 20 ms gap between the paths.
    assert!(s.pop.reordered.load(Ordering::Relaxed) > 0);
    assert!(both.up.inversions() * 20 < both.up.got.len());
    assert!(both.down.inversions() * 20 < both.down.got.len());
}
