//! Load on the UDP relay (ADR 0014): many flows at once, one flow at full
//! rate, the flow table's bound and expiry. Two drivers on loopback, one
//! path. Measured in release only, one test at a time (CI runs it so: the
//! overload test would starve the others): an unoptimised build
//! measures the compiler, not the relay.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tokio::net::UdpSocket;
use tokio::time::{Instant, sleep, timeout};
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
        session_id: 13,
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

struct Setup {
    apps: MemPeer,
    client: Arc<UdpStats>,
    pop: Arc<UdpStats>,
    handles: (DriverHandle, DriverHandle),
}

async fn setup(client_cfg: UdpConfig, pop_cfg: UdpConfig) -> Setup {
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
    let egress = UdpEgress {
        cfg: pop_cfg,
        ..UdpEgress::new(Arc::new(policy))
    };
    let pop_stats = Arc::clone(&egress.stats);
    tokio::spawn(egress.run(up, pop.clone()));

    let (dev, apps) = MemDevice::pair(4096);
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
        client_cfg,
        captured,
        down,
        client.clone(),
        dev,
        Arc::clone(&client_stats),
    ));
    let sock = Arc::new(bind_udp(&BindSpec::any(LOCAL.parse().unwrap())).unwrap());
    let socket = client.add_socket(sock).await.unwrap();
    let binding = PathBinding {
        socket,
        remote: Some(pop_addr),
        learn: false,
    };
    client
        .add_path(
            0,
            binding,
            PathMeta {
                carrier: 208_001,
                backup: false,
            },
        )
        .await
        .unwrap()
        .unwrap();
    timeout(Duration::from_secs(3), async {
        loop {
            let s = client.stats().await.unwrap();
            if s.paths.iter().any(|p| p.state == PathState::Active) {
                return;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("path did not become active");
    Setup {
        apps,
        client: client_stats,
        pop: pop_stats,
        handles: (client, pop),
    }
}

/// A server echoing every datagram; counts them, and remembers which
/// public addresses it saw.
async fn echo(
    count: Arc<AtomicU64>,
    seen: Arc<std::sync::Mutex<BTreeSet<SocketAddr>>>,
) -> SocketAddr {
    let s = UdpSocket::bind(LOCAL).await.unwrap();
    // Room for bursts: what this test measures is the relay, not how fast
    // the test's own server is scheduled.
    let _ = socket2::SockRef::from(&s).set_recv_buffer_size(8 << 20);
    let addr = s.local_addr().unwrap();
    tokio::spawn(async move {
        let mut buf = [0u8; 2048];
        loop {
            let (n, from) = s.recv_from(&mut buf).await.unwrap();
            count.fetch_add(1, Ordering::Relaxed);
            seen.lock().unwrap().insert(from);
            let _ = s.send_to(&buf[..n], from).await;
        }
    });
    addr
}

fn app(port: u16) -> SocketAddr {
    SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 77, 0, 2)), port)
}

fn packet(from: SocketAddr, to: SocketAddr, payload: &[u8]) -> Vec<u8> {
    let mut buf = [0u8; 2048];
    let n = build_udp(from, to, 0, 64, payload, &mut buf).unwrap();
    buf[..n].to_vec()
}

/// Reads every packet the relay writes to the applications, as it comes:
/// a full device would stall the relay, and measure the test, not it.
fn drain(mut rx: tokio::sync::mpsc::Receiver<Vec<u8>>) -> Arc<std::sync::Mutex<Vec<Vec<u8>>>> {
    let got = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = Arc::clone(&got);
    tokio::spawn(async move {
        while let Some(p) = rx.recv().await {
            sink.lock().unwrap().push(p);
        }
    });
    got
}

#[cfg_attr(debug_assertions, ignore = "load: run with --release")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn many_flows_at_once_each_reply_finds_its_socket() {
    let _serial = SERIAL.lock().await;
    const FLOWS: u16 = 256;
    const EACH: u32 = 20;
    let s = setup(UdpConfig::default(), UdpConfig::default()).await;
    let count = Arc::new(AtomicU64::new(0));
    let seen = Arc::default();
    let mut servers = Vec::new();
    for _ in 0..4 {
        servers.push(echo(Arc::clone(&count), Arc::clone(&seen)).await);
    }
    let (tx, back) = (s.apps.tx, drain(s.apps.rx));
    let start = Instant::now();
    let mut payload = vec![0u8; 1000];
    for k in 0..EACH {
        for f in 0..FLOWS {
            let port = 20_000 + f;
            payload[..2].copy_from_slice(&port.to_be_bytes());
            payload[2..6].copy_from_slice(&k.to_be_bytes());
            let to = servers[usize::from(f) % servers.len()];
            tx.send(packet(app(port), to, &payload)).await.unwrap();
        }
        // 256 datagrams every 10 ms: 25 600 per second, 205 Mbit/s.
        sleep(Duration::from_millis(10)).await;
    }
    sleep(Duration::from_millis(500)).await;
    let total = u64::from(FLOWS) * u64::from(EACH);
    let mut got: BTreeMap<u16, BTreeSet<u32>> = BTreeMap::new();
    let mut misrouted = 0;
    for pkt in back.lock().unwrap().iter() {
        let u = parse_udp(pkt).unwrap();
        let port = u16::from_be_bytes(u.payload[..2].try_into().unwrap());
        let k = u32::from_be_bytes(u.payload[2..6].try_into().unwrap());
        if u.dst != app(port) {
            misrouted += 1;
        }
        got.entry(port).or_default().insert(k);
    }
    let replies: usize = got.values().map(BTreeSet::len).sum();
    let elapsed = start.elapsed();
    let public = seen.lock().unwrap().len();
    println!(
        "{FLOWS} flows x {EACH}: server got {} of {total}, replies {replies}, misrouted {misrouted}, \
         public addresses {public}, flows at the PoP {}, dropped client {} PoP {}, in {elapsed:?}",
        count.load(Ordering::Relaxed),
        s.pop.flows.load(Ordering::Relaxed),
        s.client.dropped.load(Ordering::Relaxed),
        s.pop.dropped.load(Ordering::Relaxed),
    );
    for (who, h) in [("client", &s.handles.0), ("PoP", &s.handles.1)] {
        let d = h.stats().await.unwrap();
        println!(
            "{who} driver: datagrams tx {} rx {} dropped {}, udp tx {} rx {} dropped {}, congested {}, send dropped {}",
            d.datagrams_tx,
            d.datagrams_rx,
            d.datagrams_dropped,
            d.udp_tx,
            d.udp_rx,
            d.udp_dropped,
            d.congested,
            d.send_dropped
        );
    }
    assert_eq!(misrouted, 0);
    assert_eq!(got.len(), usize::from(FLOWS), "every flow heard back");
    assert_eq!(public, usize::from(FLOWS), "one public address per flow");
    assert_eq!(s.pop.flows.load(Ordering::Relaxed), u64::from(FLOWS));
    // A burst of 256 new flows may overflow a queue for a few datagrams,
    // as it would a NIC's.
    let left = s.pop.up.load(Ordering::Relaxed);
    assert!(left * 100 >= total * 99, "{left} of {total} left the PoP");
    assert!(
        replies as u64 * 100 >= total * 99,
        "{replies} replies of {total}"
    );
}

/// One flow, echoed, at rising rates. Past what the relay takes, the
/// client drops at its queue to the driver, as a full NIC would: it never
/// waits, so it never holds the application back.
#[cfg_attr(debug_assertions, ignore = "load: run with --release")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_flow_at_rising_rates() {
    let _serial = SERIAL.lock().await;
    const SIZE: usize = 1200;
    let s = setup(UdpConfig::default(), UdpConfig::default()).await;
    let count = Arc::new(AtomicU64::new(0));
    let server = echo(Arc::clone(&count), Arc::default()).await;
    let (tx, back) = (s.apps.tx, drain(s.apps.rx));
    let mut payload = vec![0u8; SIZE];
    let mut kept_at_low = 0.0f64;
    for (i, mbps) in [20u64, 100, 400, 1600].into_iter().enumerate() {
        let at_server = count.load(Ordering::Relaxed);
        let returned = back.lock().unwrap().len() as u64;
        let dropped = s.client.dropped.load(Ordering::Relaxed);
        // One burst a millisecond, for one second.
        let per_ms = mbps * 1000 / 8 / SIZE as u64;
        let port = 4433 + u16::try_from(i).unwrap();
        let start = Instant::now();
        for ms in 0..1000u64 {
            for k in 0..per_ms {
                payload[..8].copy_from_slice(&(ms * per_ms + k).to_be_bytes());
                tx.send(packet(app(port), server, &payload)).await.unwrap();
            }
            tokio::time::sleep_until(start + Duration::from_millis(ms + 1)).await;
        }
        let took = start.elapsed();
        sleep(Duration::from_millis(400)).await;
        let n = per_ms * 1000;
        let at_server = count.load(Ordering::Relaxed) - at_server;
        let returned = back.lock().unwrap().len() as u64 - returned;
        let dropped = s.client.dropped.load(Ordering::Relaxed) - dropped;
        #[allow(clippy::cast_precision_loss)]
        let kept = returned as f64 / n as f64;
        if i == 0 {
            kept_at_low = kept;
        }
        println!(
            "{mbps:>5} Mbit/s offered ({n} datagrams in {took:?}): server got {at_server}, \
             back {returned} ({:.1} %), dropped at the client {dropped}",
            kept * 100.0
        );
    }
    let driver = s.handles.0.stats().await.unwrap();
    println!(
        "driver: datagrams dropped {}, path lost {:?}; PoP dropped {}",
        driver.datagrams_dropped,
        driver.paths.iter().map(|p| p.lost).collect::<Vec<_>>(),
        s.pop.dropped.load(Ordering::Relaxed),
    );
    // Four video calls' worth goes through whole.
    assert!(
        kept_at_low >= 0.99,
        "{:.1} % back at 20 Mbit/s",
        kept_at_low * 100.0
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_flow_table_is_bounded_at_both_ends() {
    let _serial = SERIAL.lock().await;
    let small = UdpConfig {
        max_flows: 32,
        ..UdpConfig::default()
    };
    let mut s = setup(UdpConfig::default(), small).await;
    let count = Arc::new(AtomicU64::new(0));
    let server = echo(Arc::clone(&count), Arc::default()).await;
    for f in 0..64u16 {
        s.apps
            .tx
            .send(packet(app(30_000 + f), server, b"x"))
            .await
            .unwrap();
    }
    let mut replies = 0;
    while let Ok(Some(_)) = timeout(Duration::from_millis(500), s.apps.rx.recv()).await {
        replies += 1;
    }
    println!(
        "64 flows, PoP bound 32: PoP flows {}, dropped {}, replies {replies}",
        s.pop.flows.load(Ordering::Relaxed),
        s.pop.dropped.load(Ordering::Relaxed)
    );
    assert_eq!(s.pop.flows.load(Ordering::Relaxed), 32);
    assert_eq!(s.pop.dropped.load(Ordering::Relaxed), 32);
    assert_eq!(replies, 32);

    // The client's bound: 8 flows, the next ones are dropped there.
    let tight = UdpConfig {
        max_flows: 8,
        ..UdpConfig::default()
    };
    let mut s = setup(tight, UdpConfig::default()).await;
    for f in 0..16u16 {
        s.apps
            .tx
            .send(packet(app(31_000 + f), server, b"y"))
            .await
            .unwrap();
    }
    let mut replies = 0;
    while let Ok(Some(_)) = timeout(Duration::from_millis(500), s.apps.rx.recv()).await {
        replies += 1;
    }
    assert_eq!(s.client.flows.load(Ordering::Relaxed), 8);
    assert_eq!(s.client.dropped.load(Ordering::Relaxed), 8);
    assert_eq!(replies, 8);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idle_flows_expire_and_free_their_socket() {
    let _serial = SERIAL.lock().await;
    let short = UdpConfig {
        idle: Duration::from_millis(300),
        ..UdpConfig::default()
    };
    let mut s = setup(short, short).await;
    let seen = Arc::new(std::sync::Mutex::new(BTreeSet::new()));
    let server = echo(Arc::default(), Arc::clone(&seen)).await;
    for _ in 0..2 {
        s.apps
            .tx
            .send(packet(app(5000), server, b"x"))
            .await
            .unwrap();
        timeout(Duration::from_secs(2), s.apps.rx.recv())
            .await
            .unwrap()
            .unwrap();
        // Same flow while it is in use.
        s.apps
            .tx
            .send(packet(app(5000), server, b"y"))
            .await
            .unwrap();
        timeout(Duration::from_secs(2), s.apps.rx.recv())
            .await
            .unwrap()
            .unwrap();
        sleep(Duration::from_millis(800)).await;
        // The flow's socket is closed: its port can be bound. (The system may
        // give the next flow the same port, so ports are not compared.)
        let used: Vec<u16> = seen.lock().unwrap().iter().map(SocketAddr::port).collect();
        assert_eq!(used.len(), 1, "one socket for the flow: {used:?}");
        let any = (Ipv4Addr::UNSPECIFIED, used[0]);
        timeout(Duration::from_secs(5), async {
            while UdpSocket::bind(any).await.is_err() {
                sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("the idle flow's socket stays open");
        seen.lock().unwrap().clear();
    }
    // Two flows over time, one per round.
    assert_eq!(s.pop.flows.load(Ordering::Relaxed), 2);
    assert_eq!(s.client.flows.load(Ordering::Relaxed), 2);
}
