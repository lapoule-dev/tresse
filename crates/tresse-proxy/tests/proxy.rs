//! The split proxy over two drivers on loopback: an application's TCP
//! connection is carried in a stream, the PoP opens the real connection, and
//! bytes, ends and resets cross both ways.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::io::ErrorKind;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{sleep, timeout};
use tresse_adapt::Policy;
use tresse_core::{PathConfig, PathMeta, PathState, Role, SessionConfig, SessionKeys};
use tresse_crypto::{NullModule, StreamCipher, StreamKeys};
use tresse_io::{
    BindSpec, Driver, DriverConfig, DriverHandle, MemDevice, PathBinding, StreamSetup, bind_udp,
};
use tresse_proto::mac::MacKey;
use tresse_proxy::{Cidr, Egress, EgressPolicy, EgressStats, splice_tcp, to_addr};
use tresse_stream::Side;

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
        session_id: 7,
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
    /// Where an application connects: stands for the TPROXY listener.
    front: SocketAddr,
    stats: Arc<EgressStats>,
    _pop: DriverHandle,
}

/// Client and PoP drivers on one path; the PoP serves streams with
/// `policy`; connections to `front` are carried to `dst`.
async fn setup(policy: EgressPolicy, dst: SocketAddr) -> Setup {
    let pop_sock = Arc::new(bind_udp(&BindSpec::any(LOCAL.parse().unwrap())).unwrap());
    let pop_addr = pop_sock.local_addr().unwrap();
    let (pop_dev, pop_peer) = MemDevice::pair(64);
    let (pop_driver, pop) = Driver::new(config(Role::Responder), Arc::new(pop_dev), NullModule);
    let (pop_driver, accepted) = pop_driver
        .with_streams(StreamSetup::new(cipher(false), Side::Responder))
        .unwrap();
    tokio::spawn(pop_driver.run());
    pop.add_socket(pop_sock).await.unwrap();
    std::mem::forget(pop_peer);
    let egress = Egress::new(policy);
    let stats = Arc::clone(&egress.stats);
    tokio::spawn(egress.run(accepted));

    let (dev, peer) = MemDevice::pair(64);
    let (driver, client) = Driver::new(config(Role::Initiator), Arc::new(dev), NullModule);
    let (driver, none) = driver
        .with_streams(StreamSetup::new(cipher(true), Side::Initiator))
        .unwrap();
    tokio::spawn(driver.run());
    std::mem::forget(peer);
    std::mem::forget(none);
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

    let listener = TcpListener::bind(LOCAL).await.unwrap();
    let front = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let (tcp, _) = listener.accept().await.unwrap();
            let client = client.clone();
            tokio::spawn(async move {
                let (tx, rx) = client.open_stream(to_addr(dst)).await.unwrap();
                splice_tcp(tcp, tx, rx).await;
            });
        }
    });
    Setup {
        front,
        stats,
        _pop: pop,
    }
}

fn loopback_allowed() -> EgressPolicy {
    EgressPolicy {
        allow: vec!["127.0.0.0/8".parse::<Cidr>().unwrap()],
        ..EgressPolicy::default()
    }
}

fn pattern(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i * 31 % 251) as u8).collect()
}

/// A server that answers each connection with its input reversed in
/// blocks, then closes: checks both directions and both ends.
async fn echo_server() -> SocketAddr {
    let l = TcpListener::bind(LOCAL).await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let (mut s, _) = l.accept().await.unwrap();
            tokio::spawn(async move {
                let mut all = Vec::new();
                s.read_to_end(&mut all).await.unwrap();
                all.reverse();
                s.write_all(&all).await.unwrap();
                s.shutdown().await.unwrap();
            });
        }
    });
    addr
}

/// Read until EOF or error; the error kind if any.
async fn drain(s: &mut TcpStream) -> (Vec<u8>, Option<ErrorKind>) {
    let mut out = Vec::new();
    let mut buf = vec![0u8; 65536];
    loop {
        match s.read(&mut buf).await {
            Ok(0) => return (out, None),
            Ok(n) => out.extend_from_slice(&buf[..n]),
            Err(e) => return (out, Some(e.kind())),
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_connection_crosses_the_proxy_both_ways() {
    let server = echo_server().await;
    let s = setup(loopback_allowed(), server).await;
    let data = pattern(2 << 20);
    let mut app = TcpStream::connect(s.front).await.unwrap();
    let (mut r, mut w) = app.split();
    let (sent, got) = timeout(Duration::from_secs(20), async {
        tokio::join!(
            async {
                w.write_all(&data).await.unwrap();
                w.shutdown().await.unwrap();
            },
            async {
                let mut out = Vec::new();
                r.read_to_end(&mut out).await.unwrap();
                out
            }
        )
    })
    .await
    .expect("transfer timed out");
    let () = sent;
    let mut expect = data.clone();
    expect.reverse();
    assert_eq!(got.len(), expect.len());
    assert!(got == expect, "bytes differ");
    assert_eq!(s.stats.connected.load(Ordering::Relaxed), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_pop_refuses_its_own_networks() {
    let server = echo_server().await;
    // Default policy: loopback is denied.
    let s = setup(EgressPolicy::default(), server).await;
    let mut app = TcpStream::connect(s.front).await.unwrap();
    // The reset can come before the request is written.
    let _ = app.write_all(b"GET / HTTP/1.0\r\n\r\n").await;
    let (got, err) = timeout(Duration::from_secs(5), drain(&mut app))
        .await
        .expect("no answer");
    assert!(got.is_empty());
    assert_eq!(err, Some(ErrorKind::ConnectionReset));
    assert_eq!(s.stats.forbidden.load(Ordering::Relaxed), 1);
    assert_eq!(s.stats.connected.load(Ordering::Relaxed), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unreachable_destination_resets_the_application() {
    // A port nobody listens on.
    let closed = TcpListener::bind(LOCAL)
        .await
        .unwrap()
        .local_addr()
        .unwrap();
    let s = setup(loopback_allowed(), closed).await;
    // On loopback the reset can come before `connect` returns.
    let err = match TcpStream::connect(s.front).await {
        Ok(mut app) => {
            timeout(Duration::from_secs(5), drain(&mut app))
                .await
                .expect("no answer")
                .1
        }
        Err(e) => Some(e.kind()),
    };
    assert_eq!(err, Some(ErrorKind::ConnectionReset));
    assert_eq!(s.stats.unreachable.load(Ordering::Relaxed), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_server_reset_reaches_the_application() {
    let l = TcpListener::bind(LOCAL).await.unwrap();
    let server = l.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut s, _) = l.accept().await.unwrap();
        s.write_all(b"partial").await.unwrap();
        sleep(Duration::from_millis(200)).await;
        socket2::SockRef::from(&s)
            .set_linger(Some(Duration::ZERO))
            .unwrap();
        drop(s);
    });
    let s = setup(loopback_allowed(), server).await;
    let mut app = TcpStream::connect(s.front).await.unwrap();
    let (got, err) = timeout(Duration::from_secs(5), drain(&mut app))
        .await
        .expect("no answer");
    assert_eq!(got, b"partial");
    assert_eq!(err, Some(ErrorKind::ConnectionReset));
}
