//! The UDP relay over two drivers on loopback: an application's datagrams
//! are taken from the client's device, leave the PoP from one socket per
//! application socket, and the replies come back as IP packets.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use tokio::net::UdpSocket;
use tokio::time::{sleep, timeout};
use tresse_adapt::Policy;
use tresse_adapt::udp::{build_udp, fragment_ip, join_fragments, parse_fragment, parse_udp};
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
const WAIT: Duration = Duration::from_secs(3);

fn config(role: Role) -> DriverConfig {
    let (a, b) = (MacKey([1; 16]), MacKey([2; 16]));
    let keys = if role == Role::Initiator {
        SessionKeys { tx: a, rx: b }
    } else {
        SessionKeys { tx: b, rx: a }
    };
    DriverConfig {
        role,
        session_id: 9,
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

/// The PoP's policy, with loopback allowed (the test servers live there).
fn loopback_allowed() -> EgressPolicy {
    EgressPolicy {
        allow: vec!["127.0.0.0/8".parse::<Cidr>().unwrap()],
        ..EgressPolicy::default()
    }
}

struct Setup {
    /// The applications' side of the client's device.
    apps: MemPeer,
    /// What reaches the PoP's device: the regular tunnel.
    pop_tun: MemPeer,
    client: Arc<UdpStats>,
    pop: Arc<UdpStats>,
    _handles: (DriverHandle, DriverHandle),
}

async fn setup(rules: ProxyRules, policy: EgressPolicy) -> Setup {
    let pop_sock = Arc::new(bind_udp(&BindSpec::any(LOCAL.parse().unwrap())).unwrap());
    let pop_addr = pop_sock.local_addr().unwrap();
    let (pop_dev, pop_tun) = MemDevice::pair(64);
    let (pop_driver, pop) = Driver::new(config(Role::Responder), Arc::new(pop_dev), NullModule);
    let (pop_driver, _accepted) = pop_driver
        .with_streams(StreamSetup::new(cipher(false), Side::Responder))
        .unwrap();
    let (pop_driver, up) = pop_driver.with_datagrams().unwrap();
    tokio::spawn(pop_driver.run());
    pop.add_socket(pop_sock).await.unwrap();
    let egress = UdpEgress::new(Arc::new(policy));
    let pop_stats = Arc::clone(&egress.stats);
    tokio::spawn(egress.run(up, pop.clone()));

    let (dev, apps) = MemDevice::pair(64);
    let dev = Arc::new(dev);
    let client_stats = Arc::new(UdpStats::default());
    let (split, captured) = UdpSplit::new(Arc::clone(&dev), rules, Arc::clone(&client_stats));
    let (driver, client) = Driver::new(config(Role::Initiator), Arc::new(split), NullModule);
    let (driver, _none) = driver
        .with_streams(StreamSetup::new(cipher(true), Side::Initiator))
        .unwrap();
    let (driver, down) = driver.with_datagrams().unwrap();
    tokio::spawn(driver.run());
    tokio::spawn(tresse_proxy::run_client(
        UdpConfig::default(),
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
    timeout(WAIT, async {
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
        pop_tun,
        client: client_stats,
        pop: pop_stats,
        _handles: (client, pop),
    }
}

/// A server that answers each datagram with the payload, then the address
/// it came from.
async fn echo() -> SocketAddr {
    let s = UdpSocket::bind(LOCAL).await.unwrap();
    let addr = s.local_addr().unwrap();
    tokio::spawn(async move {
        let mut buf = [0u8; 2048];
        loop {
            let (n, from) = s.recv_from(&mut buf).await.unwrap();
            let mut reply = buf[..n].to_vec();
            reply.extend_from_slice(format!("|{from}").as_bytes());
            s.send_to(&reply, from).await.unwrap();
        }
    });
    addr
}

fn app(port: u16) -> SocketAddr {
    SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 77, 0, 2)), port)
}

async fn send(apps: &MemPeer, from: SocketAddr, to: SocketAddr, dscp: u8, payload: &[u8]) {
    let mut buf = [0u8; 2048];
    let n = build_udp(from, to, dscp, 64, payload, &mut buf).unwrap();
    apps.tx.send(buf[..n].to_vec()).await.unwrap();
}

/// The next relayed reply: (from, to, dscp, payload).
async fn reply(apps: &mut MemPeer) -> (SocketAddr, SocketAddr, u8, String) {
    let pkt = timeout(WAIT, apps.rx.recv())
        .await
        .expect("no reply")
        .unwrap();
    let u = parse_udp(&pkt).expect("not UDP");
    let text = String::from_utf8(u.payload.to_vec()).unwrap();
    (u.src, u.dst, u.dscp, text)
}

fn rules(ports: Vec<u16>) -> ProxyRules {
    ProxyRules {
        ports,
        ..ProxyRules::default()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_datagram_goes_out_and_its_reply_comes_back() {
    let server = echo().await;
    let mut s = setup(rules(vec![server.port()]), loopback_allowed()).await;
    send(&s.apps, app(5000), server, 0, b"hello").await;
    let (from, to, dscp, text) = reply(&mut s.apps).await;
    assert_eq!((from, to, dscp), (server, app(5000), 0));
    let (payload, seen) = text.split_once('|').unwrap();
    assert_eq!(payload, "hello");
    // The server saw the PoP, not the device's address.
    assert!(seen.starts_with("127.0.0.1:"), "{seen}");
    assert_eq!(s.pop.flows.load(Ordering::Relaxed), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_application_socket_keeps_one_public_port() {
    let (a, b) = (echo().await, echo().await);
    let mut s = setup(ProxyRules::default(), loopback_allowed()).await;
    send(&s.apps, app(6000), a, 0, b"to a").await;
    let (_, _, _, ta) = reply(&mut s.apps).await;
    send(&s.apps, app(6000), b, 0, b"to b").await;
    let (_, _, _, tb) = reply(&mut s.apps).await;
    // Endpoint-independent mapping: both remotes see the same address.
    assert_eq!(ta.split_once('|').unwrap().1, tb.split_once('|').unwrap().1);
    assert_eq!(s.pop.flows.load(Ordering::Relaxed), 1);
    // Another application socket is another flow, another port.
    send(&s.apps, app(6001), a, 0, b"again").await;
    let (_, to, _, tc) = reply(&mut s.apps).await;
    assert_eq!(to, app(6001));
    assert_ne!(ta.split_once('|').unwrap().1, tc.split_once('|').unwrap().1);
    assert_eq!(s.pop.flows.load(Ordering::Relaxed), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_contacted_remotes_are_heard() {
    let server = echo().await;
    let mut s = setup(ProxyRules::default(), loopback_allowed()).await;
    send(&s.apps, app(7000), server, 0, b"x").await;
    let (_, _, _, text) = reply(&mut s.apps).await;
    let public: SocketAddr = text.split_once('|').unwrap().1.parse().unwrap();
    // A stranger finds the flow's public port.
    let stranger = UdpSocket::bind(LOCAL).await.unwrap();
    stranger.send_to(b"unsolicited", public).await.unwrap();
    timeout(WAIT, async {
        while s.pop.unsolicited.load(Ordering::Relaxed) == 0 {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("stranger not counted");
    assert!(
        timeout(Duration::from_millis(200), s.apps.rx.recv())
            .await
            .is_err()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_pop_policy_applies() {
    let server = echo().await;
    // The default policy refuses loopback.
    let mut s = setup(ProxyRules::default(), EgressPolicy::default()).await;
    send(&s.apps, app(8000), server, 0, b"x").await;
    timeout(WAIT, async {
        while s.pop.forbidden.load(Ordering::Relaxed) == 0 {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("refusal not counted");
    assert_eq!(s.pop.flows.load(Ordering::Relaxed), 0);
    assert!(
        timeout(Duration::from_millis(200), s.apps.rx.recv())
            .await
            .is_err()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_time_class_travels_with_the_flow() {
    let server = echo().await;
    let mut s = setup(ProxyRules::default(), loopback_allowed()).await;
    // DSCP EF marks a call.
    send(&s.apps, app(9000), server, 46, b"rtp").await;
    let (_, _, dscp, _) = reply(&mut s.apps).await;
    assert_eq!(dscp, 46);
    send(&s.apps, app(9001), server, 0, b"bulk").await;
    let (_, _, dscp, _) = reply(&mut s.apps).await;
    assert_eq!(dscp, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unselected_udp_stays_in_the_tunnel() {
    let server = echo().await;
    let mut s = setup(
        rules(vec![server.port().wrapping_add(1)]),
        loopback_allowed(),
    )
    .await;
    send(&s.apps, app(5000), server, 0, b"tunnel").await;
    let pkt = timeout(WAIT, s.pop_tun.rx.recv())
        .await
        .expect("not tunnelled")
        .unwrap();
    assert_eq!(parse_udp(&pkt).unwrap().payload, b"tunnel");
    assert_eq!(s.client.up.load(Ordering::Relaxed), 0);
    assert_eq!(s.pop.flows.load(Ordering::Relaxed), 0);
}

/// A server that sends each datagram back as it is, up to the largest.
async fn mirror() -> SocketAddr {
    let s = UdpSocket::bind(LOCAL).await.unwrap();
    tresse_proxy::udp::room_for_largest(&s);
    let addr = s.local_addr().unwrap();
    tokio::spawn(async move {
        let mut buf = vec![0u8; 65_536];
        loop {
            let (n, from) = s.recv_from(&mut buf).await.unwrap();
            s.send_to(&buf[..n], from).await.unwrap();
        }
    });
    addr
}

/// The IP fragments the sender's kernel would make of a datagram, for a
/// device of MTU 1380.
fn fragments(from: SocketAddr, to: SocketAddr, payload: &[u8], id: u32) -> Vec<Vec<u8>> {
    let mut whole = vec![0u8; 65_600];
    let n = build_udp(from, to, 0, 64, payload, &mut whole).unwrap();
    let mut out = Vec::new();
    let mut buf = [0u8; 1500];
    let mut i = 0;
    while let Some((len, more)) = fragment_ip(&whole[..n], 1380, id, i, &mut buf) {
        out.push(buf[..len].to_vec());
        i += 1;
        if !more {
            break;
        }
    }
    out
}

/// Reads fragments from the device until a datagram is whole: its
/// payload, the TTL it was written with, and how many fragments.
async fn whole_reply(apps: &mut MemPeer) -> (Vec<u8>, u8, usize) {
    let mut data = vec![0u8; 65_600];
    let (mut header, mut end, mut got, mut count) = (None, None, 0usize, 0);
    loop {
        let pkt = timeout(WAIT, apps.rx.recv())
            .await
            .expect("no reply")
            .unwrap();
        assert!(
            pkt.len() <= 1380,
            "written larger than the MTU: {}",
            pkt.len()
        );
        count += 1;
        let Some(f) = parse_fragment(&pkt) else {
            let u = parse_udp(&pkt).unwrap();
            return (u.payload.to_vec(), pkt[8], 1);
        };
        data[f.offset..f.offset + f.data.len()].copy_from_slice(f.data);
        got += f.data.len();
        if f.offset == 0 {
            header = Some((f.header.to_vec(), pkt[8]));
        }
        if !f.more {
            end = Some(f.offset + f.data.len());
        }
        if let (Some((h, ttl)), Some(e)) = (&header, end)
            && got >= e
        {
            let mut back = vec![0u8; 65_600];
            let n = join_fragments(h, 17, &data[..e], &mut back).unwrap();
            let u = parse_udp(&back[..n]).unwrap();
            return (u.payload.to_vec(), *ttl, count);
        }
    }
}

fn pattern(n: usize) -> Vec<u8> {
    (0..n).map(|i| (i * 7 + i / 251) as u8).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fragmented_datagram_is_relayed_whole_and_comes_back_fragmented() {
    let server = mirror().await;
    let mut s = setup(ProxyRules::default(), loopback_allowed()).await;
    let payload = pattern(5000);
    let frags = fragments(app(6000), server, &payload, 77);
    assert_eq!(frags.len(), 4);
    // Out of order, as a network may deliver them.
    for f in frags.iter().rev() {
        s.apps.tx.send(f.clone()).await.unwrap();
    }
    let (back, ttl, count) = whole_reply(&mut s.apps).await;
    assert_eq!(back, payload);
    assert_eq!(count, 4, "written as fragments of the device's MTU");
    assert_eq!(ttl, 63, "the PoP counts as one hop");
    let c = |x: &std::sync::atomic::AtomicU64| x.load(Ordering::Relaxed);
    assert_eq!(c(&s.client.reassembled), 1);
    assert_eq!(c(&s.client.cut), 1, "5000 bytes go up in pieces");
    assert_eq!(c(&s.pop.cut), 1, "and come down in pieces");
    assert_eq!(c(&s.client.fragmented), 1);
    assert!(
        timeout(Duration::from_millis(200), s.pop_tun.rx.recv())
            .await
            .is_err(),
        "nothing in the tunnel"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_largest_datagrams_cross_both_ways() {
    let server = mirror().await;
    let mut s = setup(ProxyRules::default(), loopback_allowed()).await;
    for (i, size) in [1352usize, 1353, 1400, 9000, 65_507 - 20]
        .into_iter()
        .enumerate()
    {
        let payload = pattern(size);
        for f in fragments(app(6100), server, &payload, 100 + i as u32) {
            s.apps.tx.send(f).await.unwrap();
        }
        let (back, _, _) = whole_reply(&mut s.apps).await;
        assert_eq!(back.len(), size);
        assert!(back == payload, "{size} bytes changed on the way");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fragments_of_unselected_udp_go_to_the_tunnel() {
    let server = mirror().await;
    let mut s = setup(
        rules(vec![server.port().wrapping_add(1)]),
        loopback_allowed(),
    )
    .await;
    let frags = fragments(app(6200), server, &pattern(3000), 9);
    for f in &frags {
        s.apps.tx.send(f.clone()).await.unwrap();
    }
    let mut seen = Vec::new();
    for _ in 0..frags.len() {
        let pkt = timeout(WAIT, s.pop_tun.rx.recv())
            .await
            .expect("not tunnelled")
            .unwrap();
        seen.push(pkt);
    }
    assert_eq!(seen, frags, "the same fragments, in order");
    assert_eq!(s.client.up.load(Ordering::Relaxed), 0);
}
