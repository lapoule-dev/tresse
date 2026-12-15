//! Streams through the drivers over loopback (ADR 0009, 0010): a client opens
//! a stream, the PoP accepts it, bytes go both ways, sealed, in order, and
//! survive a cut path.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod streams_common;

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use streams_common::*;
use tokio::time::{sleep, timeout};
use tresse_io::FromStream;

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
