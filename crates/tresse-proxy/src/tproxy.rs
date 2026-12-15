//! Capture on Linux by transparent redirection (BRIEF section 4c).
//!
//! An nftables rule (see `scripts/client-tproxy.sh`) hands the chosen TCP
//! connections to a listener with `IP_TRANSPARENT`. The kernel accepts them
//! on the device's behalf; the listener's view of each connection's local
//! address is the destination the application asked for. The kernel's own
//! TCP stack terminates the connection: no user-space TCP on Linux.

use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use socket2::{Domain, Protocol, Socket, Type};
use tokio::net::TcpListener;
use tresse_io::DriverHandle;

use crate::policy::ProxyRules;
use crate::{splice_tcp, to_addr};

/// A transparent listener: needs `CAP_NET_ADMIN`.
pub fn listen(addr: SocketAddr) -> io::Result<TcpListener> {
    let domain = if addr.is_ipv4() {
        Domain::IPV4
    } else {
        Domain::IPV6
    };
    let s = Socket::new(domain, Type::STREAM, Some(Protocol::TCP))?;
    s.set_reuse_address(true)?;
    if addr.is_ipv4() {
        s.set_ip_transparent_v4(true)?;
    } else {
        s.set_only_v6(true)?;
        s.set_ip_transparent_v6(true)?;
    }
    s.set_nonblocking(true)?;
    s.bind(&addr.into())?;
    s.listen(1024)?;
    TcpListener::from_std(s.into())
}

/// Counters of the capture.
#[derive(Debug, Default)]
pub struct CaptureStats {
    pub accepted: AtomicU64,
    /// Connections the rules did not select (the nftables rules and the
    /// proxy rules disagree): closed.
    pub skipped: AtomicU64,
    pub open_failed: AtomicU64,
}

/// Accept redirected connections and carry each in a stream.
pub async fn run(
    listener: TcpListener,
    driver: DriverHandle,
    rules: ProxyRules,
    stats: Arc<CaptureStats>,
) -> io::Result<()> {
    loop {
        let (tcp, _peer) = listener.accept().await?;
        // With TPROXY, the local address is the original destination.
        let dst = tcp.local_addr()?;
        if !rules.matches(dst.ip(), dst.port()) {
            stats.skipped.fetch_add(1, Ordering::Relaxed);
            continue;
        }
        stats.accepted.fetch_add(1, Ordering::Relaxed);
        let driver = driver.clone();
        let stats = Arc::clone(&stats);
        tokio::spawn(async move {
            match driver.open_stream(to_addr(dst)).await {
                Ok((tx, rx)) => {
                    splice_tcp(tcp, tx, rx).await;
                }
                Err(e) => {
                    // Stream table full, or the session is gone: the
                    // application sees a reset, never a clean end.
                    tracing::debug!(%dst, error = %e, "stream open failed");
                    stats.open_failed.fetch_add(1, Ordering::Relaxed);
                    let _ = socket2::SockRef::from(&tcp).set_linger(Some(Duration::ZERO));
                }
            }
        });
    }
}
