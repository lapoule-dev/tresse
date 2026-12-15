//! Streams through the drivers over loopback (ADR 0009, 0010): a client opens
//! a stream, the PoP accepts it, bytes go both ways, sealed, in order, and
//! survive a cut path.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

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

const LOCAL: &str = "127.0.0.1:0";

/// A relay between one client socket and the PoP that can be cut.
async fn link(pop: SocketAddr) -> (SocketAddr, Arc<AtomicBool>) {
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

fn config(role: Role) -> DriverConfig {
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

fn cipher(initiator: bool, wrong: bool) -> StreamCipher {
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

struct Setup {
    client: DriverHandle,
    _pop: DriverHandle,
    accepted: mpsc::Receiver<Accepted>,
    cuts: Vec<Arc<AtomicBool>>,
}

async fn setup(wrong_keys: bool) -> Setup {
    setup_with(wrong_keys, false).await
}

async fn setup_with(wrong_keys: bool, clear: bool) -> Setup {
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

fn pattern(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
        .collect()
}

async fn send_all(tx: &mut StreamTx, data: &[u8]) {
    for c in data.chunks(16 * 1024) {
        tx.send(c.to_vec()).await.unwrap();
    }
}

/// Read until the end; returns the bytes and how it ended.
async fn read_all(rx: &mut StreamRx) -> (Vec<u8>, Option<FromStream>) {
    let mut got = Vec::new();
    loop {
        match rx.recv().await {
            Some(FromStream::Data(d)) => got.extend_from_slice(&d),
            end => return (got, end),
        }
    }
}

fn dst() -> Addr {
    Addr::v4([192, 0, 2, 7], 443)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stream_carries_bytes_both_ways_sealed_and_in_order() {
    let mut s = setup(false).await;
    let (mut tx, mut rx) = s.client.open_stream(dst()).await.unwrap();
    let up = pattern(1024 * 1024, 1);
    let down = pattern(512 * 1024 + 17, 2);

    let up2 = up.clone();
    let writer = tokio::spawn(async move {
        send_all(&mut tx, &up2).await;
        tx.finish();
    });
    let a = timeout(Duration::from_secs(5), s.accepted.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(a.dst, dst());
    let (mut ptx, mut prx) = (a.tx, a.rx);
    let down2 = down.clone();
    let pop_writer = tokio::spawn(async move {
        send_all(&mut ptx, &down2).await;
        ptx.finish();
    });

    let t0 = std::time::Instant::now();
    let down_reader = tokio::spawn(async move { (read_all(&mut rx).await, t0.elapsed()) });
    let (got_up, end_up) = timeout(Duration::from_secs(20), read_all(&mut prx))
        .await
        .unwrap();
    let ((got_down, end_down), _) = timeout(Duration::from_secs(20), down_reader)
        .await
        .unwrap()
        .unwrap();
    writer.await.unwrap();
    pop_writer.await.unwrap();
    assert_eq!(end_up, Some(FromStream::Fin));
    assert_eq!(end_down, Some(FromStream::Fin));
    assert!(
        got_up == up,
        "upload corrupted: {} of {} bytes",
        got_up.len(),
        up.len()
    );
    assert!(got_down == down, "download corrupted");
    let st = s.client.stats().await.unwrap().streams.unwrap();
    assert_eq!(st.opened, 1);
    assert_eq!(st.open_rejected, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cut_path_loses_no_byte() {
    let mut s = setup(false).await;
    let (mut tx, _rx) = s.client.open_stream(dst()).await.unwrap();
    let up = pattern(2 * 1024 * 1024, 3);
    let up2 = up.clone();
    let cut = Arc::clone(&s.cuts[0]);
    let writer = tokio::spawn(async move {
        let half = up2.len() / 2;
        send_all(&mut tx, &up2[..half]).await;
        cut.store(true, Ordering::Relaxed);
        send_all(&mut tx, &up2[half..]).await;
        tx.finish();
    });
    let mut a = timeout(Duration::from_secs(5), s.accepted.recv())
        .await
        .unwrap()
        .unwrap();
    let (got, end) = timeout(Duration::from_secs(30), read_all(&mut a.rx))
        .await
        .unwrap();
    writer.await.unwrap();
    assert_eq!(end, Some(FromStream::Fin));
    assert!(got == up, "corrupted: {} of {} bytes", got.len(), up.len());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn payloads_under_other_keys_are_dropped() {
    let mut s = setup(true).await;
    let (mut tx, _rx) = s.client.open_stream(dst()).await.unwrap();
    tx.send(b"secret".to_vec()).await.unwrap();
    assert!(
        timeout(Duration::from_millis(500), s.accepted.recv())
            .await
            .is_err(),
        "a stream opened under the wrong key"
    );
    tx.finish();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dropping_the_writer_resets_the_stream() {
    let mut s = setup(false).await;
    let (mut tx, _rx) = s.client.open_stream(dst()).await.unwrap();
    tx.send(b"partial".to_vec()).await.unwrap();
    let mut a = timeout(Duration::from_secs(5), s.accepted.recv())
        .await
        .unwrap()
        .unwrap();
    drop(tx);
    let (_, end) = timeout(Duration::from_secs(5), read_all(&mut a.rx))
        .await
        .unwrap();
    assert!(matches!(end, Some(FromStream::Reset(_))), "{end:?}");
}

/// A cut while the window is full of data on both paths: the stream must
/// repair what the dead path held and go on (the proxy stalled for good
/// here with a 2 MiB window).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cut_under_full_load_does_not_stall() {
    for down in [false, true] {
        let mut s = setup_with(false, true).await;
        let (mut ctx, crx) = s.client.open_stream(dst()).await.unwrap();
        ctx.send(b"open".to_vec()).await.unwrap();
        let acc = timeout(Duration::from_secs(5), s.accepted.recv())
            .await
            .unwrap()
            .unwrap();
        let (ptx, mut prx) = (acc.tx, acc.rx);
        assert_eq!(prx.recv().await, Some(FromStream::Data(b"open".to_vec())));
        // Writer and reader for this direction; the other halves stay open.
        let (mut tx, mut rx, _keep_tx, _keep_rx) = if down {
            (ptx, crx, ctx, prx)
        } else {
            (ctx, prx, ptx, crx)
        };
        let data = pattern(24 * 1024 * 1024, 5);
        let data2 = data.clone();
        let writer = tokio::spawn(async move {
            send_all(&mut tx, &data2).await;
            tx.finish();
        });
        let cut = Arc::clone(&s.cuts[0]);
        tokio::spawn(async move {
            sleep(Duration::from_millis(150)).await;
            cut.store(true, Ordering::Relaxed);
        });
        let dir = if down { "down" } else { "up" };
        let Ok((got, end)) = timeout(Duration::from_secs(30), read_all(&mut rx)).await else {
            let (c1, p1) = (
                s.client.stats().await.unwrap(),
                s._pop.stats().await.unwrap(),
            );
            sleep(Duration::from_secs(1)).await;
            let (c2, p2) = (
                s.client.stats().await.unwrap(),
                s._pop.stats().await.unwrap(),
            );
            let sent = |x: &tresse_io::Stats| {
                x.streams
                    .as_ref()
                    .map_or((0, 0), |s| (s.payloads_sent, s.send_refused))
            };
            let pa = |x: &tresse_io::Stats| {
                x.paths
                    .iter()
                    .map(|p| (p.path_id, p.acked, p.lost))
                    .collect::<Vec<_>>()
            };
            eprintln!(
                "payloads (built, refused) client {:?} -> {:?}, pop {:?} -> {:?}; client paths {:?} -> {:?}; pop paths {:?} -> {:?}; congested {} -> {}",
                sent(&c1),
                sent(&c2),
                sent(&p1),
                sent(&p2),
                pa(&c1),
                pa(&c2),
                pa(&p1),
                pa(&p2),
                c1.congested,
                c2.congested
            );
            eprintln!(
                "in 1 s: client udp rx +{} tx +{}, pop udp rx +{} tx +{}",
                c2.udp_rx - c1.udp_rx,
                c2.udp_tx - c1.udp_tx,
                p2.udp_rx - p1.udp_rx,
                p2.udp_tx - p1.udp_tx
            );
            eprintln!("client {c2:#?}");
            eprintln!("pop {p2:#?}");
            panic!("stalled ({dir})");
        };
        writer.await.unwrap();
        assert_eq!(end, Some(FromStream::Fin), "{dir}");
        assert!(got == data, "{dir}: {} of {} bytes", got.len(), data.len());
    }
}

/// The application reads late: the stream closes (both ends finished,
/// everything acknowledged) while the channel to the application is full.
/// Its end must still be delivered once the application reads, or the
/// proxy takes the closed channel for a reset and aborts a connection whose
/// last bytes are still in its socket (the user-space TCP test lost them
/// this way under CPU load).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_end_reaches_a_late_reader() {
    let mut s = setup(false).await;
    let (mut tx, mut rx) = s.client.open_stream(dst()).await.unwrap();
    let a = async {
        tx.send(vec![0]).await.unwrap();
        timeout(Duration::from_secs(5), s.accepted.recv())
            .await
            .unwrap()
            .unwrap()
    };
    let a = a.await;
    let (ptx, mut prx) = (a.tx, a.rx);
    ptx.finish();
    // One payload per chunk: with the first byte, they fill the channel to
    // the application (16 messages, `CHUNKS` in tresse-io), which reads
    // nothing yet; the end finds no room.
    for i in 1..=15u8 {
        tx.send(vec![i; 1000]).await.unwrap();
        sleep(Duration::from_millis(20)).await;
    }
    tx.finish();
    let (_, end_down) = timeout(Duration::from_secs(5), read_all(&mut rx))
        .await
        .unwrap();
    assert_eq!(end_down, Some(FromStream::Fin));
    // Both ends are done; give the close time to happen, then read.
    sleep(Duration::from_millis(500)).await;
    let (got, end) = timeout(Duration::from_secs(5), read_all(&mut prx))
        .await
        .unwrap();
    assert_eq!(got.len(), 1 + 1000 * 15);
    assert_eq!(end, Some(FromStream::Fin), "the end was not delivered");
}
