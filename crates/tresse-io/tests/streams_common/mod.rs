//! Helpers shared by the stream tests over loopback.
#![allow(dead_code, clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tokio::time::{sleep, timeout};
use tresse_adapt::Policy;
use tresse_core::{PathConfig, PathMeta, PathState, Role, SessionConfig, SessionKeys};
use tresse_crypto::{NullModule, StreamCipher, StreamKeys};
use tresse_io::{
    Accepted, BindSpec, Driver, DriverConfig, DriverHandle, FromStream, MemDevice, PathBinding,
    StreamRx, StreamSetup, StreamTx, bind_udp,
};
use tresse_proto::mac::MacKey;
use tresse_stream::{Addr, Side};

pub const LOCAL: &str = "127.0.0.1:0";

/// A relay between one client socket and the PoP that can be cut.
pub async fn link(pop: SocketAddr) -> (SocketAddr, Arc<AtomicBool>) {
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
                    let _ = back.send_to(&buf[..n], pop).await;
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
                    let _ = front.send_to(&buf[..n], to).await;
                }
            }
        });
    }
    (addr, cut)
}

pub fn config(role: Role) -> DriverConfig {
    let (a, b) = (MacKey([1; 16]), MacKey([2; 16]));
    let keys = if role == Role::Initiator {
        SessionKeys { tx: a, rx: b }
    } else {
        SessionKeys { tx: b, rx: a }
    };
    DriverConfig {
        role,
        session_id: 42,
        keys,
        seed: [role as u8 + 3; 16],
        label_key: [5; 16],
        policy: Policy::Rules,
        path: PathConfig::default(),
        session: SessionConfig::default(),
        crypto_tick: Duration::from_millis(100),
    }
}

pub fn cipher(initiator: bool, wrong: bool) -> StreamCipher {
    let (a, b) = ([7u8; 32], [8u8; 32]);
    let keys = if initiator {
        StreamKeys { seal: a, open: b }
    } else if wrong {
        StreamKeys {
            seal: [9; 32],
            open: [9; 32],
        }
    } else {
        StreamKeys { seal: b, open: a }
    };
    StreamCipher::new(&keys)
}

pub struct Setup {
    pub client: DriverHandle,
    pub _pop: DriverHandle,
    pub accepted: mpsc::Receiver<Accepted>,
    pub cuts: Vec<Arc<AtomicBool>>,
}

pub async fn setup(wrong_keys: bool) -> Setup {
    setup_with(wrong_keys, false).await
}

pub async fn setup_with(wrong_keys: bool, clear: bool) -> Setup {
    setup_limited(wrong_keys, clear, 0).await
}

/// As `setup_with`, with the PoP's datagrams capped at `pps` per second
/// (0: no cap).
pub async fn setup_limited(wrong_keys: bool, clear: bool, pps: u32) -> Setup {
    let cipher = |initiator, wrong| {
        if clear {
            StreamCipher::Clear
        } else {
            cipher(initiator, wrong)
        }
    };
    let pop_sock = Arc::new(bind_udp(&BindSpec::any(LOCAL.parse().unwrap())).unwrap());
    let pop_addr = pop_sock.local_addr().unwrap();
    let (pop_dev, _pop_peer) = MemDevice::pair(64);
    let (pop_driver, pop) = Driver::new(config(Role::Responder), Arc::new(pop_dev), NullModule);
    let pop_driver = pop_driver.with_send_limit(pps);
    let (pop_driver, accepted) = pop_driver
        .with_streams(StreamSetup::new(cipher(false, wrong_keys), Side::Responder))
        .unwrap();
    tokio::spawn(pop_driver.run());
    pop.add_socket(pop_sock).await.unwrap();
    std::mem::forget(_pop_peer);

    let (client_dev, client_peer) = MemDevice::pair(64);
    let (client_driver, client) =
        Driver::new(config(Role::Initiator), Arc::new(client_dev), NullModule);
    let (client_driver, _none) = client_driver
        .with_streams(StreamSetup::new(cipher(true, false), Side::Initiator))
        .unwrap();
    tokio::spawn(client_driver.run());
    std::mem::forget(client_peer);
    std::mem::forget(_none);

    let mut cuts = Vec::new();
    for path_id in 0..2u8 {
        let (addr, cut) = link(pop_addr).await;
        let sock = Arc::new(bind_udp(&BindSpec::any(LOCAL.parse().unwrap())).unwrap());
        let socket = client.add_socket(sock).await.unwrap();
        let binding = PathBinding {
            socket,
            remote: Some(addr),
            learn: false,
        };
        let meta = PathMeta {
            carrier: 208_000 + u32::from(path_id),
            backup: false,
        };
        client
            .add_path(path_id, binding, meta)
            .await
            .unwrap()
            .unwrap();
        cuts.push(cut);
    }
    timeout(Duration::from_secs(3), async {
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
        client,
        _pop: pop,
        accepted,
        cuts,
    }
}

pub fn pattern(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
        .collect()
}

pub async fn send_all(tx: &mut StreamTx, data: &[u8]) {
    for c in data.chunks(16 * 1024) {
        tx.send(c.to_vec()).await.unwrap();
    }
}

/// Read until the end; returns the bytes and how it ended.
pub async fn read_all(rx: &mut StreamRx) -> (Vec<u8>, Option<FromStream>) {
    let mut got = Vec::new();
    loop {
        match rx.recv().await {
            Some(FromStream::Data(d)) => got.extend_from_slice(&d),
            end => return (got, end),
        }
    }
}

pub fn dst() -> Addr {
    Addr::v4([192, 0, 2, 7], 443)
}
