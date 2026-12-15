//! A cut under full load, in a test binary of its own: `cargo test` runs
//! test binaries one after another, so no other test runs beside it. Run
//! next to others, the CPU it gets varies too much for its deadline.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod streams_common;

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use streams_common::*;
use tokio::time::{sleep, timeout};
use tresse_io::FromStream;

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
