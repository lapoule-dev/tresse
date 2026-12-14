//! One TCP connection joined to one stream.
//!
//! Two tasks share the socket: one reads TCP and writes the stream, the
//! other reads the stream and writes TCP. Their ends are carried across:
//! - a TCP end (FIN) becomes a stream finish, and a stream finish becomes a
//!   TCP half-close;
//! - a reset on either side becomes a reset on the other. TCP is aborted
//!   with an RST (linger 0), never closed cleanly, so a broken transfer
//!   never looks complete to the application.

use std::io;
use std::net::Shutdown;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use socket2::SockRef;
use tokio::net::TcpStream;
use tokio::sync::Notify;
use tresse_io::streams::CHUNK;
use tresse_io::{FromStream, StreamRx, StreamTx};

use crate::codes;

/// Bytes moved by one spliced connection.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SpliceStats {
    /// From TCP into the stream.
    pub up: u64,
    /// From the stream into TCP.
    pub down: u64,
    /// Ended by a reset on either side.
    pub aborted: bool,
}

/// State shared by the two directions.
struct Shared {
    tcp: TcpStream,
    aborted: AtomicBool,
    wake: Notify,
}

impl Shared {
    /// End with an RST. No shutdown: it would send a FIN first, and the
    /// application would read a clean end. The close by the last owner,
    /// with linger 0, sends the RST.
    fn abort(&self) {
        let _ = SockRef::from(&self.tcp).set_linger(Some(Duration::ZERO));
        self.aborted.store(true, Ordering::SeqCst);
        self.wake.notify_one();
    }

    fn aborted(&self) -> bool {
        self.aborted.load(Ordering::SeqCst)
    }
}

async fn write_all(tcp: &TcpStream, mut data: &[u8]) -> io::Result<()> {
    while !data.is_empty() {
        tcp.writable().await?;
        match tcp.try_write(data) {
            Ok(n) => data = data.get(n..).unwrap_or_default(),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

async fn tcp_to_stream(sh: Arc<Shared>, mut tx: StreamTx) -> u64 {
    let mut moved = 0u64;
    let mut buf = vec![0u8; CHUNK];
    loop {
        let ready = tokio::select! {
            r = sh.tcp.readable() => r.is_ok(),
            () = sh.wake.notified() => true,
        };
        if !ready {
            sh.abort();
        }
        if sh.aborted() {
            tx.reset(codes::TCP_RESET);
            return moved;
        }
        match sh.tcp.try_read(&mut buf) {
            Ok(0) => {
                tx.finish();
                return moved;
            }
            Ok(n) => {
                moved += n as u64;
                let chunk = buf.get(..n).unwrap_or_default().to_vec();
                if tx.send(chunk).await.is_err() {
                    sh.abort();
                    return moved;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
            Err(_) => {
                sh.abort();
                tx.reset(codes::TCP_RESET);
                return moved;
            }
        }
    }
}

async fn stream_to_tcp(sh: Arc<Shared>, mut rx: StreamRx) -> u64 {
    let mut moved = 0u64;
    loop {
        match rx.recv().await {
            Some(FromStream::Data(d)) => {
                if write_all(&sh.tcp, &d).await.is_err() {
                    sh.abort();
                    return moved;
                }
                moved += d.len() as u64;
            }
            Some(FromStream::Fin) => {
                let _ = SockRef::from(&sh.tcp).shutdown(Shutdown::Write);
                return moved;
            }
            Some(FromStream::Reset(_)) | None => {
                sh.abort();
                return moved;
            }
        }
    }
}

/// Join `tcp` to the stream `(tx, rx)` until both directions end.
pub async fn splice(tcp: TcpStream, tx: StreamTx, rx: StreamRx) -> SpliceStats {
    let _ = tcp.set_nodelay(true);
    let sh = Arc::new(Shared {
        tcp,
        aborted: AtomicBool::new(false),
        wake: Notify::new(),
    });
    let (up, down) = tokio::join!(
        tcp_to_stream(Arc::clone(&sh), tx),
        stream_to_tcp(Arc::clone(&sh), rx),
    );
    SpliceStats {
        up,
        down,
        aborted: sh.aborted(),
    }
}
