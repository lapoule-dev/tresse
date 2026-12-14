//! The PoP side: each stream a device opens becomes a TCP connection from
//! the PoP to the destination, if the policy permits it.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::time::timeout;
use tresse_io::Accepted;

use crate::policy::EgressPolicy;
use crate::{codes, splice_tcp, to_socket_addr};

/// Counters of one device's egress.
#[derive(Debug, Default)]
pub struct EgressStats {
    pub connected: AtomicU64,
    pub forbidden: AtomicU64,
    pub unreachable: AtomicU64,
    pub bytes_up: AtomicU64,
    pub bytes_down: AtomicU64,
}

/// Serves the streams of one session.
#[derive(Debug, Clone)]
pub struct Egress {
    pub policy: Arc<EgressPolicy>,
    pub connect_timeout: Duration,
    pub stats: Arc<EgressStats>,
}

impl Egress {
    pub fn new(policy: EgressPolicy) -> Self {
        Self {
            policy: Arc::new(policy),
            connect_timeout: Duration::from_secs(10),
            stats: Arc::default(),
        }
    }

    /// Take streams until the session ends.
    pub async fn run(self, mut accepted: mpsc::Receiver<Accepted>) {
        while let Some(a) = accepted.recv().await {
            let this = self.clone();
            tokio::spawn(async move { this.serve(a).await });
        }
    }

    async fn serve(&self, a: Accepted) {
        let dst = to_socket_addr(&a.dst);
        if !self.policy.permits(dst.ip(), dst.port()) {
            tracing::info!(%dst, "egress refused by policy");
            self.stats.forbidden.fetch_add(1, Ordering::Relaxed);
            a.tx.reset(codes::FORBIDDEN);
            return;
        }
        let tcp = match timeout(self.connect_timeout, TcpStream::connect(dst)).await {
            Ok(Ok(t)) => t,
            Ok(Err(e)) => {
                tracing::debug!(%dst, error = %e, "egress connect failed");
                self.stats.unreachable.fetch_add(1, Ordering::Relaxed);
                a.tx.reset(codes::UNREACHABLE);
                return;
            }
            Err(_) => {
                self.stats.unreachable.fetch_add(1, Ordering::Relaxed);
                a.tx.reset(codes::UNREACHABLE);
                return;
            }
        };
        self.stats.connected.fetch_add(1, Ordering::Relaxed);
        let s = splice_tcp(tcp, a.tx, a.rx).await;
        self.stats.bytes_up.fetch_add(s.down, Ordering::Relaxed);
        self.stats.bytes_down.fetch_add(s.up, Ordering::Relaxed);
    }
}
