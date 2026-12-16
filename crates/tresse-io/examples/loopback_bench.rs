//! The engine and the system's UDP calls, without a network: two drivers
//! over loopback, in-memory devices at both ends. It pushes full-size packets
//! from one device to the other and reports packets and megabytes per
//! second and the process's CPU time per megabyte. What it shows is the cost
//! of the packet path on this OS (system calls, copies, the engine), the
//! part a faster link or a bigger PoP does not change.
//!
//!   cargo run --release -p tresse-io --example loopback_bench -- [seconds] [packet bytes]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::time::{sleep, timeout};
use tresse_adapt::Policy;
use tresse_core::{PathConfig, PathMeta, PathState, Role, SessionConfig, SessionKeys};
use tresse_crypto::NullModule;
use tresse_io::{BindSpec, Driver, DriverConfig, MemDevice, PathBinding, bind_udp};
use tresse_proto::mac::MacKey;

fn config(role: Role) -> DriverConfig {
    let (a, b) = (MacKey([1; 16]), MacKey([2; 16]));
    let keys = if role == Role::Initiator {
        SessionKeys { tx: a, rx: b }
    } else {
        SessionKeys { tx: b, rx: a }
    };
    DriverConfig {
        role,
        session_id: 9,
        keys,
        seed: [role as u8 + 3; 16],
        label_key: [5; 16],
        policy: Policy::Rules,
        path: PathConfig::default(),
        session: SessionConfig::default(),
        crypto_tick: Duration::from_millis(100),
    }
}

/// An IPv4 UDP packet of `len` bytes between two tunnel addresses.
fn packet(len: usize, n: u32) -> Vec<u8> {
    let mut p = vec![0u8; len];
    p[0] = 0x45;
    p[2..4].copy_from_slice(&(len as u16).to_be_bytes());
    p[8] = 64;
    p[9] = 17;
    p[12..16].copy_from_slice(&[10, 77, 0, 2]);
    p[16..20].copy_from_slice(&[10, 77, 0, 1]);
    p[20..24].copy_from_slice(&[0x9c, 0x40, 0x13, 0x88]);
    p[28..32].copy_from_slice(&n.to_be_bytes());
    p
}

fn cpu_seconds() -> f64 {
    // SAFETY-free: read the process's times through the standard library's
    // `Instant` is not enough, so ask `ps` for this process.
    let out = std::process::Command::new("ps")
        .args(["-o", "cputime=", "-p", &std::process::id().to_string()])
        .output()
        .ok();
    let s = out
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();
    // [[dd-]hh:]mm:ss.cc
    s.rsplit(':')
        .enumerate()
        .map(|(i, v)| v.trim().parse::<f64>().unwrap_or(0.0) * 60f64.powi(i as i32))
        .sum()
}

#[tokio::main(flavor = "multi_thread", worker_threads = 4)]
async fn main() {
    let args: Vec<String> = std::env::args().collect();
    let seconds: u64 = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(5);
    let size: usize = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(1340);

    let spec = BindSpec::any("127.0.0.1:0".parse().unwrap());
    let pop_sock = Arc::new(bind_udp(&spec).unwrap());
    let pop_addr = pop_sock.local_addr().unwrap();
    let (pop_dev, mut pop_peer) = MemDevice::pair(4096);
    let (pop_driver, pop) = Driver::new(config(Role::Responder), Arc::new(pop_dev), NullModule);
    tokio::spawn(pop_driver.run());
    pop.add_socket(pop_sock).await.unwrap();

    let (dev, client_peer) = MemDevice::pair(4096);
    let (driver, client) = Driver::new(config(Role::Initiator), Arc::new(dev), NullModule);
    tokio::spawn(driver.run());
    let socket = client
        .add_socket(Arc::new(bind_udp(&spec).unwrap()))
        .await
        .unwrap();
    let binding = PathBinding {
        socket,
        remote: Some(pop_addr),
        learn: false,
    };
    client
        .add_path(
            0,
            binding,
            PathMeta {
                carrier: 1,
                backup: false,
            },
        )
        .await
        .unwrap()
        .unwrap();
    timeout(Duration::from_secs(3), async {
        loop {
            let s = client.stats().await.unwrap();
            if s.paths.iter().any(|p| p.state == PathState::Active) {
                return;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the path did not become active");

    // Drain at the far end and count.
    let counter = tokio::spawn(async move {
        let (mut n, mut bytes) = (0u64, 0u64);
        while let Some(p) = pop_peer.rx.recv().await {
            n += 1;
            bytes += p.len() as u64;
        }
        (n, bytes)
    });

    let cpu0 = cpu_seconds();
    let begin = Instant::now();
    let mut sent = 0u32;
    while begin.elapsed() < Duration::from_secs(seconds) {
        // `send` waits when the device queue is full: that is the pacing.
        if client_peer.tx.send(packet(size, sent)).await.is_err() {
            break;
        }
        sent = sent.wrapping_add(1);
    }
    sleep(Duration::from_millis(300)).await;
    let secs = begin.elapsed().as_secs_f64();
    let cpu = cpu_seconds() - cpu0;
    let stats = client.stats().await.unwrap();
    drop(client_peer);
    drop(client);
    drop(pop);
    let (n, bytes) = timeout(Duration::from_secs(2), counter)
        .await
        .map(|r| r.unwrap())
        .unwrap_or((0, 0));
    let mb = bytes as f64 / 1e6;
    println!(
        "{n} of {sent} packets of {size} B delivered in {secs:.1} s: {:.0} kpps, {:.1} MB/s ({:.0} Mbit/s)",
        n as f64 / secs / 1e3,
        mb / secs,
        mb * 8.0 / secs
    );
    println!(
        "CPU {:.2} s for the process: {:.1} ms per MB; udp tx {} (offloaded sends {}), udp too big {}",
        cpu,
        cpu * 1000.0 / mb.max(0.001),
        stats.udp_tx,
        stats.udp_gso,
        stats.udp_too_big
    );
}
