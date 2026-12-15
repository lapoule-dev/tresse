//! Client and PoP drivers over loopback, each path through a UDP relay that
//! can be cut (roadmap PR 6: "loopback tests pass").
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::net::UdpSocket;
use tokio::time::{sleep, timeout};
use tresse_adapt::Policy;
use tresse_core::{PathConfig, PathMeta, PathState, Role, SessionConfig, SessionKeys};
use tresse_crypto::{CryptoModule, NullModule, StaticKeypair, WgEmbedded};
use tresse_io::{
    BindSpec, Driver, DriverConfig, DriverHandle, MemDevice, MemPeer, PathBinding, bind_udp,
};
use tresse_proto::mac::MacKey;

const LOCAL: &str = "127.0.0.1:0";

/// A link: relays datagrams both ways between a client socket and the PoP,
/// unless cut.
struct Link {
    /// Where the client sends.
    addr: SocketAddr,
    cut: Arc<AtomicBool>,
}

/// A link whose relay holds each datagram for `delay`, each way.
async fn link_with_delay(pop: SocketAddr, delay: Duration) -> Link {
    let front = Arc::new(UdpSocket::bind(LOCAL).await.unwrap());
    let back = Arc::new(UdpSocket::bind(LOCAL).await.unwrap());
    let addr = front.local_addr().unwrap();
    let cut = Arc::new(AtomicBool::new(false));
    let client: Arc<std::sync::Mutex<Option<SocketAddr>>> = Arc::default();
    {
        let (front, back, cut, client) = (front.clone(), back.clone(), cut.clone(), client.clone());
        tokio::spawn(async move {
            let mut buf = vec![0u8; 2048];
            loop {
                let (n, from) = front.recv_from(&mut buf).await.unwrap();
                *client.lock().unwrap() = Some(from);
                if !cut.load(Ordering::Relaxed) {
                    let (back, data) = (back.clone(), buf[..n].to_vec());
                    tokio::spawn(async move {
                        sleep(delay).await;
                        let _ = back.send_to(&data, pop).await;
                    });
                }
            }
        });
    }
    {
        let cut = cut.clone();
        tokio::spawn(async move {
            let mut buf = vec![0u8; 2048];
            loop {
                let (n, _) = back.recv_from(&mut buf).await.unwrap();
                let to = *client.lock().unwrap();
                if let (false, Some(to)) = (cut.load(Ordering::Relaxed), to) {
                    let (front, data) = (front.clone(), buf[..n].to_vec());
                    tokio::spawn(async move {
                        sleep(delay).await;
                        let _ = front.send_to(&data, to).await;
                    });
                }
            }
        });
    }
    Link { addr, cut }
}

fn keys(dir: bool) -> SessionKeys {
    let a = MacKey([1; 16]);
    let b = MacKey([2; 16]);
    if dir {
        SessionKeys { tx: a, rx: b }
    } else {
        SessionKeys { tx: b, rx: a }
    }
}

fn config(role: Role) -> DriverConfig {
    DriverConfig {
        role,
        session_id: 42,
        keys: keys(role == Role::Initiator),
        seed: if role == Role::Initiator {
            [3; 16]
        } else {
            [4; 16]
        },
        label_key: [5; 16],
        policy: Policy::Rules,
        path: PathConfig::default(),
        session: SessionConfig::default(),
        crypto_tick: Duration::from_millis(100),
    }
}

/// A minimal IPv4/UDP packet carrying `seq`.
fn packet(dport: u16, seq: u32) -> Vec<u8> {
    let mut p = vec![0u8; 40];
    p[0] = 0x45;
    p[2..4].copy_from_slice(&40u16.to_be_bytes());
    p[8] = 64;
    p[9] = 17;
    p[12..16].copy_from_slice(&[10, 9, 0, 2]);
    p[16..20].copy_from_slice(&[10, 9, 0, 1]);
    p[20..22].copy_from_slice(&40000u16.to_be_bytes());
    p[22..24].copy_from_slice(&dport.to_be_bytes());
    p[24..26].copy_from_slice(&20u16.to_be_bytes());
    p[28..32].copy_from_slice(&seq.to_be_bytes());
    p
}

fn seq_of(p: &[u8]) -> u32 {
    u32::from_be_bytes(p[28..32].try_into().unwrap())
}

struct Setup {
    client: DriverHandle,
    pop: DriverHandle,
    client_dev: MemPeer,
    pop_dev: MemPeer,
    links: Vec<Link>,
    pop_addr: SocketAddr,
}

async fn setup<C: CryptoModule + Send + 'static>(client_crypto: C, pop_crypto: C) -> Setup {
    setup_with_delays(client_crypto, pop_crypto, [Duration::ZERO; 2]).await
}

async fn setup_with_delays<C: CryptoModule + Send + 'static>(
    client_crypto: C,
    pop_crypto: C,
    delays: [Duration; 2],
) -> Setup {
    let pop_sock = Arc::new(bind_udp(&BindSpec::any(LOCAL.parse().unwrap())).unwrap());
    let pop_addr = pop_sock.local_addr().unwrap();

    let (pop_dev, pop_peer) = MemDevice::pair(1024);
    let (pop_driver, pop) = Driver::new(config(Role::Responder), Arc::new(pop_dev), pop_crypto);
    tokio::spawn(pop_driver.run());
    pop.add_socket(pop_sock).await.unwrap();

    let (client_dev, client_peer) = MemDevice::pair(1024);
    let (client_driver, client) =
        Driver::new(config(Role::Initiator), Arc::new(client_dev), client_crypto);
    tokio::spawn(client_driver.run());

    let mut links = Vec::new();
    for path_id in 0..2u8 {
        let l = link_with_delay(pop_addr, delays[usize::from(path_id)]).await;
        let sock = Arc::new(bind_udp(&BindSpec::any(LOCAL.parse().unwrap())).unwrap());
        let socket = client.add_socket(sock).await.unwrap();
        let binding = PathBinding {
            socket,
            remote: Some(l.addr),
            learn: false,
        };
        // Two carriers, so interactive duplicates spread across both.
        let meta = PathMeta {
            carrier: 208_000 + u32::from(path_id),
            backup: false,
        };
        client
            .add_path(path_id, binding, meta)
            .await
            .unwrap()
            .unwrap();
        links.push(l);
    }
    Setup {
        client,
        pop,
        client_dev: client_peer,
        pop_dev: pop_peer,
        links,
        pop_addr,
    }
}

async fn wait_active(h: &DriverHandle, n: usize) {
    timeout(Duration::from_secs(3), async {
        loop {
            let s = h.stats().await.unwrap();
            if s.paths
                .iter()
                .filter(|p| p.state == PathState::Active)
                .count()
                >= n
            {
                return;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("paths did not become active");
}

async fn exchange(s: &mut Setup) {
    wait_active(&s.client, 2).await;
    // Client to PoP: the first packet may go through a crypto handshake.
    s.client_dev.tx.send(packet(9000, 1)).await.unwrap();
    let got = timeout(Duration::from_secs(3), s.pop_dev.rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(seq_of(&got), 1);
    // PoP to client.
    s.pop_dev.tx.send(packet(9000, 2)).await.unwrap();
    let got = timeout(Duration::from_secs(3), s.client_dev.rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(seq_of(&got), 2);
    wait_active(&s.pop, 2).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn null_module_two_paths() {
    let mut s = setup(NullModule, NullModule).await;
    exchange(&mut s).await;
    let st = s.pop.stats().await.unwrap();
    assert_eq!(st.paths.len(), 2);
    // The PoP learnt one distinct remote per path.
    assert_ne!(st.paths[0].remote, st.paths[1].remote);
    assert_eq!(st.open_rejected, 0);
    s.client.shutdown().await;
    s.pop.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wireguard_two_paths() {
    let a = StaticKeypair::generate().unwrap();
    let b = StaticKeypair::generate().unwrap();
    let mut s = setup(
        WgEmbedded::new(a.private, b.public, None, None, 1),
        WgEmbedded::new(b.private, a.public, None, None, 2),
    )
    .await;
    exchange(&mut s).await;
    s.client.shutdown().await;
    s.pop.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cut_link_keeps_the_session() {
    let mut s = setup(NullModule, NullModule).await;
    exchange(&mut s).await;

    const N: u32 = 300;
    const CUT_AT: u32 = 100;
    let sender = s.client_dev.tx.clone();
    let mut acked_before = [0u64; 2];
    for i in 0..N {
        if i == CUT_AT {
            // Cut the link carrying the bulk flow: interactive traffic is
            // equal on both, so the busier link is the bulk one.
            let st = s.client.stats().await.unwrap();
            for p in &st.paths {
                acked_before[usize::from(p.path_id)] = p.acked;
            }
            let bulk_path = usize::from(acked_before[1] > acked_before[0]);
            s.links[bulk_path].cut.store(true, Ordering::Relaxed);
            eprintln!("acked per path before the cut: {acked_before:?}; cutting {bulk_path}");
        }
        sender.send(packet(5060, 10_000 + i)).await.unwrap(); // interactive
        sender.send(packet(9000, 20_000 + i)).await.unwrap(); // bulk
        sleep(Duration::from_millis(5)).await;
    }
    let mut rt = 0u32;
    let mut bulk = Vec::new();
    let _ = timeout(Duration::from_secs(6), async {
        while let Some(p) = s.pop_dev.rx.recv().await {
            match seq_of(&p) {
                q @ 10_000..20_000 => {
                    let _ = q;
                    rt += 1;
                }
                q => bulk.push(q - 20_000),
            }
            if rt == N && bulk.last() == Some(&(N - 1)) {
                break;
            }
        }
    })
    .await;

    if rt != N {
        eprintln!("client: {:?}", s.client.stats().await.unwrap());
        eprintln!("pop: {:?}", s.pop.stats().await.unwrap());
    }
    // Interactive traffic is duplicated on both links: nothing lost.
    assert_eq!(rt, N, "interactive packets lost across the cut");
    // Bulk resumed on the surviving link: the tail arrived.
    let tail = bulk.iter().filter(|&&q| q >= N - 50).count();
    assert_eq!(tail, 50, "bulk did not recover after the cut");
    let lost = N as usize - bulk.len();
    eprintln!("bulk lost across the cut: {lost} of {N} (5 ms spacing)");

    let cut = usize::from(acked_before[1] > acked_before[0]);
    let st = s.client.stats().await.unwrap();
    let p = st
        .paths
        .iter()
        .find(|p| usize::from(p.path_id) == cut)
        .unwrap();
    assert_ne!(p.state, PathState::Active, "the cut path is still active");
    assert!(lost < 40, "too much bulk lost across the cut: {lost}");
    s.client.shutdown().await;
    s.pop.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wireguard_two_paths_with_delay() {
    let a = StaticKeypair::generate().unwrap();
    let b = StaticKeypair::generate().unwrap();
    let mut s = setup_with_delays(
        WgEmbedded::new(a.private, b.public, None, None, 1),
        WgEmbedded::new(b.private, a.public, None, None, 2),
        [Duration::from_millis(15), Duration::from_millis(25)],
    )
    .await;
    exchange(&mut s).await;
    s.client.shutdown().await;
    s.pop.shutdown().await;
}

/// A packet that arrives before any path exists waits for one instead of
/// being lost: with WireGuard, a lost handshake message stalls for seconds.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn early_packet_waits_for_a_path() {
    let a = StaticKeypair::generate().unwrap();
    let b = StaticKeypair::generate().unwrap();
    let pop_sock = Arc::new(bind_udp(&BindSpec::any(LOCAL.parse().unwrap())).unwrap());
    let pop_addr = pop_sock.local_addr().unwrap();
    let (pop_dev, mut pop_peer) = MemDevice::pair(64);
    let (pop_driver, pop) = Driver::new(
        config(Role::Responder),
        Arc::new(pop_dev),
        WgEmbedded::new(b.private, a.public, None, None, 2),
    );
    tokio::spawn(pop_driver.run());
    pop.add_socket(pop_sock).await.unwrap();

    let (client_dev, client_peer) = MemDevice::pair(64);
    let (client_driver, client) = Driver::new(
        config(Role::Initiator),
        Arc::new(client_dev),
        WgEmbedded::new(a.private, b.public, None, None, 1),
    );
    tokio::spawn(client_driver.run());
    // The packet comes first, the path later.
    client_peer.tx.send(packet(9000, 7)).await.unwrap();
    sleep(Duration::from_millis(100)).await;
    let l = link_with_delay(pop_addr, Duration::from_millis(20)).await;
    let socket = client
        .add_socket(Arc::new(
            bind_udp(&BindSpec::any(LOCAL.parse().unwrap())).unwrap(),
        ))
        .await
        .unwrap();
    let binding = PathBinding {
        socket,
        remote: Some(l.addr),
        learn: false,
    };
    client
        .add_path(0, binding, PathMeta::default())
        .await
        .unwrap()
        .unwrap();

    // Generous deadline: the test checks delivery, not latency, and the
    // workspace runs CPU-heavy simulations in parallel.
    let got = timeout(Duration::from_secs(5), pop_peer.rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(seq_of(&got), 7);
    assert_eq!(client.stats().await.unwrap().send_dropped, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn removed_path_closes_at_once_and_a_new_one_opens() {
    let mut s = setup(NullModule, NullModule).await;
    exchange(&mut s).await;
    s.client.remove_path(0).await.unwrap();
    let st = s.client.stats().await.unwrap();
    let p0 = st.paths.iter().find(|p| p.path_id == 0).unwrap();
    assert_eq!(p0.state, PathState::Closed);
    // The PoP is told with PATH_ABANDON on path 1 and closes path 0 too,
    // without waiting for its silence detector (ADR 0015).
    let told = timeout(Duration::from_secs(1), async {
        loop {
            let st = s.pop.stats().await.unwrap();
            if st
                .paths
                .iter()
                .any(|p| p.path_id == 0 && p.state == PathState::Closed)
            {
                break;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    assert!(told.is_ok(), "the PoP did not close path 0");
    // Traffic goes on over path 1.
    s.client_dev.tx.send(packet(9000, 3)).await.unwrap();
    let got = timeout(Duration::from_secs(2), s.pop_dev.rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(seq_of(&got), 3);

    // The interface comes back: a fresh socket and a fresh path id.
    let pop_addr = s.pop_addr;
    let l = link_with_delay(pop_addr, Duration::ZERO).await;
    let sock = Arc::new(bind_udp(&BindSpec::any(LOCAL.parse().unwrap())).unwrap());
    let socket = s.client.add_socket(sock).await.unwrap();
    assert_eq!(socket, 0, "the released socket index is reused");
    let binding = PathBinding {
        socket,
        remote: Some(l.addr),
        learn: false,
    };
    s.client
        .add_path(
            2,
            binding,
            PathMeta {
                carrier: 208_002,
                backup: false,
            },
        )
        .await
        .unwrap()
        .unwrap();
    wait_active(&s.client, 2).await;
    s.client.shutdown().await;
    s.pop.shutdown().await;
}

/// An idle session must sleep between its timers: a deadline left in the
/// past made the driver call back at once, again and again, and spin a core
/// (on a phone, the battery) while nothing was sent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_idle_session_does_not_spin() {
    let mut s = setup(NullModule, NullModule).await;
    exchange(&mut s).await;
    let runs = |st: tresse_io::Stats| st.timer_runs;
    let (c0, p0) = (
        runs(s.client.stats().await.unwrap()),
        runs(s.pop.stats().await.unwrap()),
    );
    sleep(Duration::from_secs(2)).await;
    let (c1, p1) = (
        runs(s.client.stats().await.unwrap()),
        runs(s.pop.stats().await.unwrap()),
    );
    eprintln!(
        "timer runs in 2 s idle: client {}, pop {}",
        c1 - c0,
        p1 - p0
    );
    // Two paths, statuses every 20 ms while the window of activity lasts,
    // then every second: a few hundred at most.
    assert!(c1 - c0 < 1_000, "client ran its timers {} times", c1 - c0);
    assert!(p1 - p0 < 1_000, "pop ran its timers {} times", p1 - p0);
    s.client.shutdown().await;
    s.pop.shutdown().await;
}
