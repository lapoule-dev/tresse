//! Throughput of a session over the real paths and the real PoP, with no TUN
//! and no root: a smoltcp stack plays the application and downloads over
//! plain HTTP through the tunnel. It tells apart what the engine and the PoP
//! can carry from what the operating system's tunnel adds.
//!
//! ```text
//! cargo run --release -p tresse-client --example userspace_bench -- \
//!     <client.toml> <interfaces> [seconds] [url-host] [url-path]
//! cargo run --release -p tresse-client --example userspace_bench -- \
//!     "$HOME/Library/Application Support/Tresse/client.toml" en0,en5 20
//! ```
//!
//! The configuration gives the keys and the PoP; the interfaces become the
//! paths. The device must not be in use by a running client.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::VecDeque;
use std::net::{SocketAddr, ToSocketAddrs};
use std::sync::Arc;
use std::time::{Duration, Instant};

use smoltcp::iface::{Config as IfaceConfig, Interface, SocketSet};
use smoltcp::phy::{Device, DeviceCapabilities, Medium};
use smoltcp::socket::tcp;
use smoltcp::time::Instant as SInstant;
use smoltcp::wire::{HardwareAddress, IpAddress, IpCidr, Ipv4Address};
use tokio::time::timeout;
use tresse_client::control::format_status;
use tresse_client::{ClientConfig, PathConfig, tunnel};
use tresse_io::MemDevice;

/// The application's kernel: a smoltcp interface over queues.
struct Queues {
    rx: VecDeque<Vec<u8>>,
    tx: VecDeque<Vec<u8>>,
    mtu: usize,
}
struct Rx(Vec<u8>);
struct Tx<'a>(&'a mut VecDeque<Vec<u8>>);
impl smoltcp::phy::RxToken for Rx {
    fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
        f(&self.0)
    }
}
impl smoltcp::phy::TxToken for Tx<'_> {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        let mut p = vec![0u8; len];
        let r = f(&mut p);
        self.0.push_back(p);
        r
    }
}
impl Device for Queues {
    type RxToken<'a> = Rx;
    type TxToken<'a> = Tx<'a>;
    fn receive(&mut self, _: SInstant) -> Option<(Rx, Tx<'_>)> {
        let p = self.rx.pop_front()?;
        Some((Rx(p), Tx(&mut self.tx)))
    }
    fn transmit(&mut self, _: SInstant) -> Option<Tx<'_>> {
        Some(Tx(&mut self.tx))
    }
    fn capabilities(&self) -> DeviceCapabilities {
        let mut c = DeviceCapabilities::default();
        c.medium = Medium::Ip;
        c.max_transmission_unit = self.mtu;
        c
    }
}

#[tokio::main(flavor = "multi_thread")]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "warn".into()),
        )
        .init();
    let args: Vec<String> = std::env::args().collect();
    let (Some(config), Some(interfaces)) = (args.get(1), args.get(2)) else {
        eprintln!("usage: userspace_bench <client.toml> <en0,en5> [seconds] [host] [path]");
        std::process::exit(2);
    };
    let seconds: u64 = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(20);
    let host = args
        .get(4)
        .map_or("ipv4.download.thinkbroadband.com", String::as_str);
    let path = args.get(5).map_or("/1GB.zip", String::as_str);

    let mut cfg = ClientConfig::from_toml(&std::fs::read_to_string(config).unwrap()).unwrap();
    cfg.usb = None;
    let pop = cfg.pop.expect("a top-level pop in the configuration");
    cfg.paths = interfaces
        .split(',')
        .enumerate()
        .map(|(i, name)| {
            PathConfig::from_toml(&format!(
                "id = {i}\ninterface = \"{name}\"\npop = \"{pop}\"\n"
            ))
            .unwrap()
        })
        .collect();

    let (dev, mut peer) = MemDevice::pair(2048);
    let tunnel = tunnel::open(&cfg, Arc::new(dev)).await.unwrap();
    // A path whose interface is absent is skipped by `open` with a warning:
    // a bench that says "two links" must not run on one.
    let active = tunnel.handle.stats().await.map_or(0, |s| s.paths.len());
    if active != cfg.paths.len() {
        eprintln!(
            "only {active} of {} paths came up: is every interface present and routable?",
            cfg.paths.len()
        );
        std::process::exit(1);
    }
    println!(
        "session {} over {} path(s) to {pop}; downloading http://{host}{path} for {seconds} s",
        tunnel.session_id,
        cfg.paths.len()
    );

    let target: SocketAddr = (host, 80)
        .to_socket_addrs()
        .unwrap()
        .find(SocketAddr::is_ipv4)
        .expect("an IPv4 address");
    let SocketAddr::V4(target) = target else {
        unreachable!()
    };

    let mut dev = Queues {
        rx: VecDeque::new(),
        tx: VecDeque::new(),
        mtu: usize::from(cfg.tun.mtu),
    };
    let mut iface = Interface::new(
        IfaceConfig::new(HardwareAddress::Ip),
        &mut dev,
        SInstant::from_micros(0),
    );
    let me = cfg.tun.address.octets();
    iface.update_ip_addrs(|a| {
        a.push(IpCidr::new(
            IpAddress::Ipv4(Ipv4Address::new(me[0], me[1], me[2], me[3])),
            cfg.tun.prefix,
        ))
        .unwrap();
    });
    iface
        .routes_mut()
        .add_default_ipv4_route(Ipv4Address::new(me[0], me[1], me[2], 1))
        .unwrap();
    let mut sockets = SocketSet::new(Vec::new());
    let h = sockets.add(tcp::Socket::new(
        tcp::SocketBuffer::new(vec![0; 16 << 20]),
        tcp::SocketBuffer::new(vec![0; 64 << 10]),
    ));
    let t = target.ip().octets();
    sockets
        .get_mut::<tcp::Socket>(h)
        .connect(
            iface.context(),
            (
                IpAddress::Ipv4(Ipv4Address::new(t[0], t[1], t[2], t[3])),
                80,
            ),
            40_000,
        )
        .unwrap();
    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\nUser-Agent: tresse-bench\r\n\r\n"
    );

    let begin = Instant::now();
    let mut last = begin;
    let (mut total, mut window, mut sent) = (0u64, 0u64, false);
    let mut first_byte = None;
    while begin.elapsed() < Duration::from_secs(seconds) {
        let now = SInstant::from_micros(begin.elapsed().as_micros() as i64);
        iface.poll(now, &mut dev, &mut sockets);
        for p in dev.tx.drain(..) {
            if peer.tx.send(p).await.is_err() {
                return;
            }
        }
        let s = sockets.get_mut::<tcp::Socket>(h);
        if s.may_send() && !sent {
            s.send_slice(request.as_bytes()).unwrap();
            sent = true;
        }
        while s.can_recv() {
            let n = s.recv(|b| (b.len(), b.len())).unwrap();
            total += n as u64;
            window += n as u64;
            if first_byte.is_none() && n > 0 {
                first_byte = Some(begin.elapsed());
            }
        }
        if last.elapsed() >= Duration::from_secs(1) {
            println!(
                "t={:>3}s  {:>7.1} MB/s  ({:>6.0} Mbit/s)   total {:>6.0} MB",
                begin.elapsed().as_secs(),
                window as f64 / last.elapsed().as_secs_f64() / 1e6,
                window as f64 * 8.0 / last.elapsed().as_secs_f64() / 1e6,
                total as f64 / 1e6
            );
            window = 0;
            last = Instant::now();
        }
        if let Ok(Some(p)) = timeout(Duration::from_micros(500), peer.rx.recv()).await {
            dev.rx.push_back(p);
        }
        while let Ok(p) = peer.rx.try_recv() {
            dev.rx.push_back(p);
        }
    }
    let secs = begin.elapsed().as_secs_f64();
    println!(
        "\n{:.0} MB in {secs:.1} s: {:.1} MB/s on average (first byte after {:?})",
        total as f64 / 1e6,
        total as f64 / secs / 1e6,
        first_byte
    );
    if let Ok(stats) = tunnel.handle.stats().await {
        print!("{}", format_status(tunnel.session_id, &stats));
        for p in &stats.paths {
            println!(
                "path {}: datagram size {} B, {} black hole(s)",
                p.path_id, p.mtu, p.mtu_black_holes
            );
        }
    }
}
