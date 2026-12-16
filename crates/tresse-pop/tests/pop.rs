//! Roadmap PR 7: the PoP accepts a two-path session from a test peer.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use tokio::net::UdpSocket;
use tokio::time::{sleep, timeout};
use tresse_adapt::Policy;
use tresse_core::{PathConfig, PathMeta, PathState, Role, SessionConfig};
use tresse_crypto::{
    AnyModule, Established, HANDSHAKE_MAX, HandshakePacket, Initiator, NullModule, STAGE_INIT,
    StaticKeypair, WgEmbedded, encode_handshake, handshake_mac_key, random, to_hex,
};
use tresse_io::{
    BindSpec, ConnectOptions, Driver, DriverConfig, DriverHandle, MemDevice, MemPeer, PathBinding,
    bind_udp, bind_udp_shards, connect,
};
use tresse_pop::{CryptoChoice, Pop, PopConfig, PopHandle};

const DEVICE_ADDR: Ipv4Addr = Ipv4Addr::new(10, 77, 0, 2);
const DEVICE_ADDR6: Ipv6Addr = Ipv6Addr::new(0xfd77, 0, 0, 0, 0, 0, 0, 2);

fn sock() -> UdpSocket {
    bind_udp(&BindSpec::any("127.0.0.1:0".parse().unwrap())).unwrap()
}

struct Env {
    pop: PopHandle,
    pop_tun: MemPeer,
    pop_key: StaticKeypair,
    device_key: StaticKeypair,
}

async fn start_pop(crypto: CryptoChoice) -> Env {
    start_pop_sharded(crypto, 1).await
}

/// A PoP with `shards` threads (ADR 0019) sharing one in-memory TUN.
async fn start_pop_sharded(crypto: CryptoChoice, shards: usize) -> Env {
    let pop_key = StaticKeypair::generate().unwrap();
    let device_key = StaticKeypair::generate().unwrap();
    let cfg = PopConfig::from_toml(&format!(
        r#"
listen = "127.0.0.1:0"
private_key = "{}"
crypto = "{}"
[tun]
address = "10.77.0.1"
prefix = 24
address6 = "fd77::1"
[[device]]
name = "laptop"
public_key = "{}"
address = "{DEVICE_ADDR}"
address6 = "{DEVICE_ADDR6}"
"#,
        to_hex(&pop_key.private),
        if crypto == CryptoChoice::Null {
            "null"
        } else {
            "wireguard"
        },
        to_hex(&device_key.public),
    ))
    .unwrap();
    let (tun, pop_tun) = MemDevice::pair(1024);
    // Shared: every shard reads and writes the same in-memory TUN.
    let tun = Arc::new(tun);
    let (pop, handle) = if shards == 1 {
        Pop::new(&cfg, sock(), Arc::new(tun)).unwrap()
    } else {
        let sockets =
            bind_udp_shards(&BindSpec::any("127.0.0.1:0".parse().unwrap()), shards).unwrap();
        let parts = sockets
            .into_iter()
            .map(|s| {
                let tun = Arc::clone(&tun);
                (s, move || Ok(tun))
            })
            .collect();
        Pop::sharded(&cfg, parts).unwrap()
    };
    tokio::spawn(pop.run());
    Env {
        pop: handle,
        pop_tun,
        pop_key,
        device_key,
    }
}

fn packet(src: Ipv4Addr, dst: Ipv4Addr, seq: u32) -> Vec<u8> {
    let mut p = vec![0u8; 40];
    p[0] = 0x45;
    p[2..4].copy_from_slice(&40u16.to_be_bytes());
    p[8] = 64;
    p[9] = 17;
    p[12..16].copy_from_slice(&src.octets());
    p[16..20].copy_from_slice(&dst.octets());
    p[20..22].copy_from_slice(&40000u16.to_be_bytes());
    p[22..24].copy_from_slice(&9000u16.to_be_bytes());
    p[24..26].copy_from_slice(&20u16.to_be_bytes());
    p[28..32].copy_from_slice(&seq.to_be_bytes());
    p
}

fn seq_of(p: &[u8]) -> u32 {
    u32::from_be_bytes(p[28..32].try_into().unwrap())
}

fn packet6(src: Ipv6Addr, dst: Ipv6Addr, seq: u32) -> Vec<u8> {
    let mut p = vec![0u8; 52];
    p[0] = 0x60;
    p[4..6].copy_from_slice(&12u16.to_be_bytes());
    p[6] = 17;
    p[7] = 64;
    p[8..24].copy_from_slice(&src.octets());
    p[24..40].copy_from_slice(&dst.octets());
    p[40..42].copy_from_slice(&40000u16.to_be_bytes());
    p[42..44].copy_from_slice(&9000u16.to_be_bytes());
    p[44..46].copy_from_slice(&12u16.to_be_bytes());
    p[48..52].copy_from_slice(&seq.to_be_bytes());
    p
}

fn seq6_of(p: &[u8]) -> u32 {
    u32::from_be_bytes(p[48..52].try_into().unwrap())
}

/// A client: handshake on its first socket, then a driver with two paths.
async fn client(env: &Env, crypto: CryptoChoice) -> (DriverHandle, MemPeer, Established) {
    let pop_addr = env.pop.local_addr();
    let s0 = sock();
    let est = connect(
        &s0,
        pop_addr,
        &env.device_key,
        &env.pop_key.public,
        0,
        ConnectOptions::default(),
    )
    .await
    .unwrap();
    let module = match crypto {
        CryptoChoice::Null => AnyModule::Null(NullModule),
        CryptoChoice::Wireguard => AnyModule::Wg(Box::new(WgEmbedded::new(
            env.device_key.private,
            env.pop_key.public,
            None,
            None,
            1,
        ))),
    };
    let cfg = DriverConfig {
        role: Role::Initiator,
        session_id: est.session_id,
        keys: est.keys.clone(),
        seed: random().unwrap(),
        label_key: random().unwrap(),
        policy: Policy::Rules,
        path: PathConfig::default(),
        session: SessionConfig::default(),
        crypto_tick: Duration::from_millis(100),
    };
    let (dev, peer) = MemDevice::pair(1024);
    let (driver, h) = Driver::new(cfg, Arc::new(dev), module);
    tokio::spawn(driver.run());
    for (path_id, s) in [(0u8, s0), (1u8, sock())] {
        let socket = h.add_socket(Arc::new(s)).await.unwrap();
        let binding = PathBinding {
            socket,
            remote: Some(pop_addr),
            learn: false,
        };
        h.add_path(
            path_id,
            binding,
            PathMeta {
                carrier: 208_001 + u32::from(path_id),
                backup: false,
            },
        )
        .await
        .unwrap()
        .unwrap();
    }
    (h, peer, est)
}

async fn active_paths_at_pop(pop: &PopHandle, n: usize) {
    timeout(Duration::from_secs(3), async {
        loop {
            let s = pop.sessions().await;
            if s.first().is_some_and(|s| {
                s.stats
                    .paths
                    .iter()
                    .filter(|p| p.state == PathState::Active)
                    .count()
                    >= n
            }) {
                return;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("two active paths at the PoP");
}

async fn two_path_session(crypto: CryptoChoice) {
    two_path_session_on(start_pop(crypto).await, crypto).await;
}

async fn two_path_session_on(mut env: Env, crypto: CryptoChoice) {
    let (h, mut dev, est) = client(&env, crypto).await;
    assert_ne!(est.session_id, 0);

    // Device to Internet, through the PoP's TUN.
    dev.tx
        .send(packet(DEVICE_ADDR, Ipv4Addr::new(1, 1, 1, 1), 1))
        .await
        .unwrap();
    let out = timeout(Duration::from_secs(3), env.pop_tun.rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(seq_of(&out), 1);
    // Internet to device.
    env.pop_tun
        .tx
        .send(packet(Ipv4Addr::new(1, 1, 1, 1), DEVICE_ADDR, 2))
        .await
        .unwrap();
    let back = timeout(Duration::from_secs(3), dev.rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(seq_of(&back), 2);

    active_paths_at_pop(&env.pop, 2).await;
    let s = env.pop.sessions().await;
    assert_eq!(s.len(), 1);
    assert_eq!(s[0].device, "laptop");
    assert_eq!(s[0].session_id, est.session_id);
    let remotes: Vec<_> = s[0].stats.paths.iter().map(|p| p.remote).collect();
    assert_ne!(remotes[0], remotes[1], "one remote per path");

    // A spoofed source address is not let out.
    dev.tx
        .send(packet(
            Ipv4Addr::new(10, 77, 0, 99),
            Ipv4Addr::new(1, 1, 1, 1),
            3,
        ))
        .await
        .unwrap();
    dev.tx
        .send(packet(DEVICE_ADDR, Ipv4Addr::new(1, 1, 1, 1), 4))
        .await
        .unwrap();
    let next = timeout(Duration::from_secs(3), env.pop_tun.rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(seq_of(&next), 4, "spoofed packet left the PoP");
    h.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_path_session_null() {
    two_path_session(CryptoChoice::Null).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_path_session_wireguard() {
    two_path_session(CryptoChoice::Wireguard).await;
}

/// Sharded per core: the session's datagrams are steered to its shard, and
/// none crosses to another (Linux: the steering program needs it).
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_path_session_sharded() {
    let env = start_pop_sharded(CryptoChoice::Wireguard, 3).await;
    let pop = env.pop.clone();
    two_path_session_on(env, CryptoChoice::Wireguard).await;
    assert_eq!(pop.cross_shard().datagrams, 0);
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reconnect_keeps_the_session_id_sharded() {
    reconnect_keeps_the_session_id_on(start_pop_sharded(CryptoChoice::Null, 3).await).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reconnect_keeps_the_session_id() {
    reconnect_keeps_the_session_id_on(start_pop(CryptoChoice::Null).await).await;
}

async fn reconnect_keeps_the_session_id_on(env: Env) {
    let (h1, _d1, a) = client(&env, CryptoChoice::Null).await;
    h1.shutdown().await;
    let (_h2, _d2, b) = client(&env, CryptoChoice::Null).await;
    assert_eq!(a.session_id, b.session_id);
    assert_ne!(a.keys.tx, b.keys.tx, "a new handshake gives new keys");
    assert_eq!(env.pop.sessions().await.len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unknown_device_gets_no_answer() {
    let env = start_pop(CryptoChoice::Null).await;
    let stranger = StaticKeypair::generate().unwrap();
    let opts = ConnectOptions {
        attempts: 2,
        per_attempt: Duration::from_millis(200),
    };
    let r = connect(
        &sock(),
        env.pop.local_addr(),
        &stranger,
        &env.pop_key.public,
        0,
        opts,
    )
    .await;
    assert_eq!(r.unwrap_err().kind(), std::io::ErrorKind::TimedOut);
    assert!(env.pop.sessions().await.is_empty());
}

/// Send a first message and report whether the PoP answers.
async fn answered(s: &UdpSocket, pop: SocketAddr, pkt: &[u8]) -> bool {
    s.send_to(pkt, pop).await.unwrap();
    let mut buf = [0u8; 512];
    timeout(Duration::from_millis(300), s.recv_from(&mut buf))
        .await
        .is_ok()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replayed_first_message_is_refused() {
    let env = start_pop(CryptoChoice::Null).await;
    let key = handshake_mac_key(&env.pop_key.public);
    let mut msg = [0u8; HANDSHAKE_MAX];
    let (_init, n) =
        Initiator::start(&env.device_key, &env.pop_key.public, 1000, &mut msg).unwrap();
    let mut pkt = [0u8; 512];
    let p = HandshakePacket {
        temp_id: 5,
        path_id: 0,
        stage: STAGE_INIT,
        message: &msg[..n],
    };
    let len = encode_handshake(&key, &p, &mut pkt).unwrap();
    let s = sock();
    assert!(answered(&s, env.pop.local_addr(), &pkt[..len]).await);
    assert!(
        !answered(&s, env.pop.local_addr(), &pkt[..len]).await,
        "replay answered"
    );
    // Junk and a wrong MAC key get silence too.
    assert!(!answered(&s, env.pop.local_addr(), &[0x11; 64]).await);
    let wrong = handshake_mac_key(&[9; 32]);
    let len = encode_handshake(&wrong, &p, &mut pkt).unwrap();
    assert!(!answered(&s, env.pop.local_addr(), &pkt[..len]).await);
}

async fn recv(rx: &mut tokio::sync::mpsc::Receiver<Vec<u8>>) -> Vec<u8> {
    timeout(Duration::from_secs(3), rx.recv())
        .await
        .unwrap()
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ipv6_is_routed_both_ways() {
    let mut env = start_pop(CryptoChoice::Null).await;
    let (h, mut dev, _) = client(&env, CryptoChoice::Null).await;
    let internet: Ipv6Addr = "2001:db8::9".parse().unwrap();
    dev.tx
        .send(packet6(DEVICE_ADDR6, internet, 1))
        .await
        .unwrap();
    assert_eq!(seq6_of(&recv(&mut env.pop_tun.rx).await), 1);
    env.pop_tun
        .tx
        .send(packet6(internet, DEVICE_ADDR6, 2))
        .await
        .unwrap();
    assert_eq!(seq6_of(&recv(&mut dev.rx).await), 2);
    // Another source address of the prefix is not let out.
    dev.tx
        .send(packet6("fd77::99".parse().unwrap(), internet, 3))
        .await
        .unwrap();
    dev.tx
        .send(packet6(DEVICE_ADDR6, internet, 4))
        .await
        .unwrap();
    assert_eq!(
        seq6_of(&recv(&mut env.pop_tun.rx).await),
        4,
        "spoofed packet left the PoP"
    );
    let s = env.pop.sessions().await;
    assert_eq!(s[0].address6, Some(DEVICE_ADDR6));
    h.shutdown().await;
}

/// The configuration shipped in the package parses once its keys are set.
#[test]
fn the_packaged_example_is_a_valid_configuration() {
    let example = include_str!("../../../packaging/pop/pop.toml.example");
    let key = to_hex(&StaticKeypair::generate().unwrap().private);
    let cfg = PopConfig::from_toml(&example.replace("<64 hex digits>", &key)).unwrap();
    assert_eq!(cfg.devices.len(), 1);
}
