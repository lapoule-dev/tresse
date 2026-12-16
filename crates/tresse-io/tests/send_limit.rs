//! The send rate cap over loopback (ADR 0033): the PoP's datagrams in a
//! second stay near the limit, the excess is counted, and the transfer
//! still completes because the engine recovers the losses.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod streams_common;

use std::time::{Duration, Instant};

use streams_common::*;
use tokio::time::timeout;
use tresse_io::FromStream;

const LIMIT: u32 = 2000;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_cap_bounds_the_datagrams_sent_and_the_transfer_completes() {
    let mut s = setup_limited(false, false, LIMIT).await;
    let (mut tx, mut rx) = s.client.open_stream(dst()).await.unwrap();
    let down = pattern(3 * 1024 * 1024, 2);

    let a = timeout(Duration::from_secs(5), async {
        tx.send(vec![1]).await.unwrap();
        s.accepted.recv().await
    })
    .await
    .unwrap()
    .unwrap();
    let (mut ptx, _prx) = (a.tx, a.rx);
    let before = s._pop.stats().await.unwrap();
    let t0 = Instant::now();
    let down2 = down.clone();
    let writer = tokio::spawn(async move {
        send_all(&mut ptx, &down2).await;
        ptx.finish();
    });
    let (got, end) = timeout(Duration::from_secs(60), read_all(&mut rx))
        .await
        .unwrap();
    let elapsed = t0.elapsed();
    writer.await.unwrap();
    let after = s._pop.stats().await.unwrap();

    assert_eq!(end, Some(FromStream::Fin));
    assert!(got == down, "download corrupted");
    let sent = after.udp_tx - before.udp_tx;
    let limited = after.udp_limited - before.udp_limited;
    // Data is capped at the rate plus one burst (200); control datagrams
    // are exempt and few, so allow a margin for them.
    let ceiling = (f64::from(LIMIT) * elapsed.as_secs_f64()) as u64 + 200;
    assert!(
        sent <= ceiling + ceiling / 4,
        "sent {sent} datagrams in {elapsed:?}, ceiling {ceiling}"
    );
    assert!(limited > 0, "the cap never dropped a datagram");
}
