//! One connection joined to one stream.
//!
//! Two tasks share the connection: one reads it and writes the stream, the
//! other reads the stream and writes it. Their ends are carried across:
//! - a connection end (FIN) becomes a stream finish, and a stream finish
//!   becomes a half-close;
//! - a reset on either side becomes a reset on the other. The connection
//!   is aborted with an RST, never closed cleanly, so a broken transfer
//!   never looks complete to the application.
//!
//! The connection is a kernel socket ([`TcpStream`]) or a connection of
//! the user-space stack (`tresse-usertcp`): both implement [`Endpoint`].

use std::future::poll_fn;
use std::io;
use std::net::Shutdown;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use socket2::SockRef;
use tokio::net::TcpStream;
use tokio::sync::Notify;
use tresse_io::streams::CHUNK;
use tresse_io::{FromStream, StreamRx, StreamTx};

use crate::codes;

/// A connection, shared by the two directions of a splice.
pub trait Endpoint: Send + Sync + 'static {
    /// Read into `buf`; `Ok(0)` is the peer's end.
    fn poll_read(&self, cx: &mut Context<'_>, buf: &mut [u8]) -> Poll<io::Result<usize>>;
    /// Write from `buf`; never `Ok(0)` for a non-empty `buf`.
    fn poll_write(&self, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>>;
    /// Send our end (FIN) after what is written.
    fn shutdown_write(&self);
    /// End with an RST, once every owner has let go.
    fn abort(&self);
}

impl Endpoint for TcpStream {
    fn poll_read(&self, cx: &mut Context<'_>, buf: &mut [u8]) -> Poll<io::Result<usize>> {
        loop {
            if let Err(e) = std::task::ready!(self.poll_read_ready(cx)) {
                return Poll::Ready(Err(e));
            }
            match self.try_read(buf) {
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                r => return Poll::Ready(r),
            }
        }
    }

    fn poll_write(&self, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        loop {
            if let Err(e) = std::task::ready!(self.poll_write_ready(cx)) {
                return Poll::Ready(Err(e));
            }
            match self.try_write(buf) {
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                r => return Poll::Ready(r),
            }
        }
    }

    fn shutdown_write(&self) {
        let _ = SockRef::from(self).shutdown(Shutdown::Write);
    }

    /// No shutdown: it would send a FIN first, and the application would
    /// read a clean end. The close by the last owner, with linger 0, sends
    /// the RST.
    fn abort(&self) {
        let _ = SockRef::from(self).set_linger(Some(Duration::ZERO));
    }
}

/// Bytes moved by one spliced connection.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SpliceStats {
    /// From the connection into the stream.
    pub up: u64,
    /// From the stream into the connection.
    pub down: u64,
    /// Ended by a reset on either side.
    pub aborted: bool,
}

/// State shared by the two directions.
struct Shared<E> {
    ep: E,
    aborted: AtomicBool,
    wake: Notify,
}

impl<E: Endpoint> Shared<E> {
    fn abort(&self) {
        self.ep.abort();
        self.aborted.store(true, Ordering::SeqCst);
        self.wake.notify_one();
    }

    fn aborted(&self) -> bool {
        self.aborted.load(Ordering::SeqCst)
    }
}

async fn up<E: Endpoint>(sh: Arc<Shared<E>>, mut tx: StreamTx) -> u64 {
    let mut moved = 0u64;
    let mut buf = vec![0u8; CHUNK];
    loop {
        let r = tokio::select! {
            r = poll_fn(|cx| sh.ep.poll_read(cx, &mut buf)) => Some(r),
            () = sh.wake.notified() => None,
        };
        if sh.aborted() {
            tracing::debug!(moved, "splice up: aborted by the other direction");
            tx.reset(codes::TCP_RESET);
            return moved;
        }
        match r {
            None => {}
            Some(Ok(0)) => {
                tx.finish();
                return moved;
            }
            Some(Ok(n)) => {
                moved += n as u64;
                let chunk = buf.get(..n).unwrap_or_default().to_vec();
                if tx.send(chunk).await.is_err() {
                    tracing::debug!(moved, "splice up: stream closed under the writer");
                    sh.abort();
                    return moved;
                }
            }
            Some(Err(e)) => {
                tracing::debug!(moved, error = %e, "splice up: read error on the connection");
                sh.abort();
                tx.reset(codes::TCP_RESET);
                return moved;
            }
        }
    }
}

async fn write_all<E: Endpoint>(ep: &E, mut data: &[u8]) -> io::Result<()> {
    while !data.is_empty() {
        let n = poll_fn(|cx| ep.poll_write(cx, data)).await?;
        if n == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        data = data.get(n..).unwrap_or_default();
    }
    Ok(())
}

async fn down<E: Endpoint>(sh: Arc<Shared<E>>, mut rx: StreamRx) -> u64 {
    let mut moved = 0u64;
    loop {
        match rx.recv().await {
            Some(FromStream::Data(d)) => {
                if let Err(e) = write_all(&sh.ep, &d).await {
                    tracing::debug!(moved, error = %e, "splice down: write error on the connection");
                    sh.abort();
                    return moved;
                }
                moved += d.len() as u64;
            }
            Some(FromStream::Fin) => {
                sh.ep.shutdown_write();
                return moved;
            }
            r @ (Some(FromStream::Reset(_)) | None) => {
                tracing::debug!(moved, reset = ?r.is_some(), "splice down: stream reset or dropped");
                sh.abort();
                return moved;
            }
        }
    }
}

/// Join a connection to the stream `(tx, rx)` until both directions end.
pub async fn splice<E: Endpoint>(ep: E, tx: StreamTx, rx: StreamRx) -> SpliceStats {
    let sh = Arc::new(Shared {
        ep,
        aborted: AtomicBool::new(false),
        wake: Notify::new(),
    });
    let (up, down) = tokio::join!(up(Arc::clone(&sh), tx), down(Arc::clone(&sh), rx));
    SpliceStats {
        up,
        down,
        aborted: sh.aborted(),
    }
}

/// [`splice`] for a kernel socket.
pub async fn splice_tcp(tcp: TcpStream, tx: StreamTx, rx: StreamRx) -> SpliceStats {
    let _ = tcp.set_nodelay(true);
    splice(tcp, tx, rx).await
}
