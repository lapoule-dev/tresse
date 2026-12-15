//! The client daemon (Linux).

use std::collections::BTreeMap;
use std::io;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UdpSocket;
use tokio::net::UnixListener;
use tresse_adapt::Policy;
use tresse_core::{PathMeta, Role, SessionConfig};
use tresse_crypto::StreamCipher;
use tresse_crypto::{AnyModule, NullModule, StaticKeypair, WgEmbedded, from_hex, random};
use tresse_io::{
    BindSpec, ConnectOptions, Datagram, Driver, DriverConfig, DriverHandle, Interface,
    PacketDevice, PathBinding, StreamSetup, TunSpec, bind_udp, connect, open_tun,
};
use tresse_proxy::{ProxyRules, UdpConfig, UdpSplit, UdpStats};
use tresse_stream::Side;
use tresse_usertcp::{Config as UserConfig, SplitDevice, Stack};

use crate::config::{Capture, ClientConfig, CryptoChoice, UsbConfig};
use crate::control::format_status;
use crate::usb::{IdPool, Rule, scan};

const SYS_NET: &str = "/sys/class/net";

/// Pooled interfaces and their path ids, shared with the control socket.
type Pooled = Arc<Mutex<BTreeMap<String, u8>>>;

fn bad(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg.into())
}

type Running = (
    tokio::task::JoinHandle<io::Result<()>>,
    DriverHandle,
    Option<tokio::sync::mpsc::Receiver<Datagram>>,
);

/// Start the driver over `dev`; the device accepts no stream (the
/// receiver is dropped, and the driver refuses any the PoP opens). With
/// `datagrams`, it relays UDP and returns the PoP's datagrams.
fn start<T: PacketDevice>(
    dcfg: DriverConfig,
    dev: Arc<T>,
    crypto: AnyModule,
    streams: StreamSetup,
    datagrams: bool,
) -> io::Result<Running> {
    let (driver, handle) = Driver::new(dcfg, dev, crypto);
    let (driver, _) = driver.with_streams(streams)?;
    let (driver, down) = match datagrams {
        true => {
            let (d, rx) = driver.with_datagrams()?;
            (d, Some(rx))
        }
        false => (driver, None),
    };
    Ok((tokio::spawn(driver.run()), handle, down))
}

/// Start the driver over `dev`, with user-space TCP capture in front of it
/// if `user` says so. `tun` is where the capture writes.
#[allow(clippy::too_many_arguments)]
fn start_capturing<T: PacketDevice, U: PacketDevice>(
    dcfg: DriverConfig,
    dev: Arc<T>,
    tun: Arc<U>,
    mtu: u16,
    user: Option<ProxyRules>,
    crypto: AnyModule,
    streams: StreamSetup,
    datagrams: bool,
) -> io::Result<Running> {
    let Some(rules) = user else {
        return start(dcfg, dev, crypto, streams, datagrams);
    };
    let stack = Stack::new(UserConfig {
        rules,
        mtu: usize::from(mtu),
        ..UserConfig::default()
    });
    let (new_tx, new_rx) = tokio::sync::mpsc::channel(64);
    let split = SplitDevice::new(dev, stack.clone(), new_tx);
    tokio::spawn(stack.run(tun));
    let r = start(dcfg, Arc::new(split), crypto, streams, datagrams)?;
    tokio::spawn(tresse_usertcp::serve(new_rx, r.1.clone()));
    tracing::info!("TCP proxy in user space");
    Ok(r)
}

/// Run the client until Ctrl-C or a fatal error.
pub async fn run(cfg: ClientConfig) -> io::Result<()> {
    let keypair = StaticKeypair::from_private(
        from_hex(&cfg.private_key).ok_or_else(|| bad("private_key: 64 hex digits"))?,
    );
    let pop_public =
        from_hex(&cfg.pop_public_key).ok_or_else(|| bad("pop_public_key: 64 hex digits"))?;

    // One socket per path, bound to its interface.
    let mut sockets = Vec::new();
    for p in &cfg.paths {
        sockets.push(Arc::new(bind_to(p.interface.clone(), p.pop)?));
    }
    let usb = cfg.usb.as_ref().map(|u| {
        let rule = Rule {
            drivers: u.drivers.clone(),
            name_prefixes: u.names.clone(),
            exclude: cfg
                .paths
                .iter()
                .filter_map(|p| p.interface.clone())
                .collect(),
        };
        (u, rule)
    });
    let mut ids = IdPool::new(cfg.paths.iter().map(|p| p.id).collect());

    // Handshake on the first configured path that answers.
    let hs = |socket: Arc<UdpSocket>, pop: SocketAddr, path_id: u8| {
        let (keypair, pop_public) = (keypair.clone(), pop_public);
        async move {
            connect(
                &socket,
                pop,
                &keypair,
                &pop_public,
                path_id,
                ConnectOptions::default(),
            )
            .await
        }
    };
    let mut established = None;
    for (p, s) in cfg.paths.iter().zip(&sockets) {
        match hs(Arc::clone(s), p.pop, p.id).await {
            Ok(e) => {
                tracing::info!(path = p.id, session = e.session_id, "handshake done");
                established = Some(e);
                break;
            }
            Err(e) => tracing::warn!(path = p.id, error = %e, "handshake failed"),
        }
    }
    // Else through a tethered phone, waiting for one if need be.
    let mut first_usb = None;
    if established.is_none() {
        let Some((u, rule)) = &usb else {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "no PoP answer"));
        };
        let pop = u.pop(&cfg.paths).ok_or_else(|| bad("[usb] pop"))?;
        tracing::info!("no configured path answered: waiting for a tethered phone");
        'wait: loop {
            for name in usable(rule).await {
                let Ok(socket) = bind_to(Some(name.clone()), pop).map(Arc::new) else {
                    continue;
                };
                let id = ids.take(&[]).ok_or_else(|| bad("no path id left"))?;
                match hs(Arc::clone(&socket), pop, id).await {
                    Ok(e) => {
                        tracing::info!(interface = %name, path = id, "handshake done");
                        established = Some(e);
                        first_usb = Some((name, id, socket));
                        break 'wait;
                    }
                    Err(e) => tracing::warn!(interface = %name, error = %e, "handshake failed"),
                }
            }
            tokio::time::sleep(Duration::from_millis(u.scan_ms)).await;
        }
    }
    let est =
        established.ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "no PoP answer"))?;

    let tun = Arc::new(open_tun(&TunSpec {
        name: cfg.tun.name.clone(),
        ipv4: (cfg.tun.address, cfg.tun.prefix),
        ipv6: cfg.tun.address6.map(|a| (a, cfg.tun.prefix6)),
        mtu: cfg.tun.mtu,
    })?);
    let tun_name = tun.name()?;
    for r in &cfg.routes {
        add_route(r, &tun_name).await?;
    }

    let crypto = match cfg.crypto {
        CryptoChoice::Null => AnyModule::Null(NullModule),
        CryptoChoice::Wireguard => AnyModule::Wg(Box::new(WgEmbedded::new(
            keypair.private,
            pop_public,
            None,
            Some(25),
            est.session_id & 0x00ff_ffff,
        ))),
    };
    let entropy = || random::<16>().ok_or_else(|| io::Error::other("no entropy"));
    let dcfg = DriverConfig {
        role: Role::Initiator,
        session_id: est.session_id,
        keys: est.keys.clone(),
        seed: entropy()?,
        label_key: entropy()?,
        policy: Policy::Rules,
        path: tresse_core::PathConfig::default(),
        session: SessionConfig::default(),
        crypto_tick: Duration::from_millis(100),
    };
    let streams = StreamSetup::new(StreamCipher::new(&est.stream_keys), Side::Initiator);
    let user = match &cfg.proxy {
        Some(p) if p.capture == Capture::User => Some(p.rules().map_err(bad)?),
        _ => None,
    };
    let udp = cfg
        .udp
        .as_ref()
        .map(|u| u.rules().map(|r| (r, u.stripe, u.fec)))
        .transpose()
        .map_err(bad)?;
    let mtu = cfg.tun.mtu;
    let (driver, handle) = match udp {
        None => {
            let (d, h, _) = start_capturing(
                dcfg,
                Arc::clone(&tun),
                tun,
                mtu,
                user,
                crypto,
                streams,
                false,
            )?;
            (d, h)
        }
        Some((rules, stripe, fec)) => {
            let stats = Arc::new(UdpStats::default());
            let (split, captured) = UdpSplit::new(Arc::clone(&tun), rules, Arc::clone(&stats));
            let (d, h, down) = start_capturing(
                dcfg,
                Arc::new(split),
                Arc::clone(&tun),
                mtu,
                user,
                crypto,
                streams,
                true,
            )?;
            let down = down.ok_or_else(|| io::Error::other("no datagram queue"))?;
            tokio::spawn(tresse_proxy::run_client(
                UdpConfig {
                    stripe,
                    fec,
                    mtu: usize::from(cfg.tun.mtu),
                    ..UdpConfig::default()
                },
                captured,
                down,
                h.clone(),
                tun,
                stats,
            ));
            tracing::info!("UDP relay on");
            (d, h)
        }
    };
    for (p, s) in cfg.paths.iter().zip(sockets) {
        let socket = handle.add_socket(s).await?;
        let binding = PathBinding {
            socket,
            remote: Some(p.pop),
            learn: false,
        };
        handle
            .add_path(
                p.id,
                binding,
                PathMeta {
                    carrier: p.carrier,
                    backup: p.metered,
                },
            )
            .await?
            .map_err(|e| io::Error::other(format!("path {}: {e:?}", p.id)))?;
    }

    let pooled: Pooled = Arc::default();
    let watcher = match usb {
        Some((u, rule)) => {
            let pop = u.pop(&cfg.paths).ok_or_else(|| bad("[usb] pop"))?;
            if let Some((name, id, socket)) = first_usb
                && add_bound(&handle, id, socket, pop).await?
            {
                lock(&pooled).insert(name, id);
            }
            Some(tokio::spawn(watch(
                u.clone(),
                rule,
                pop,
                ids,
                handle.clone(),
                Arc::clone(&pooled),
            )))
        }
        None => None,
    };

    let control = tokio::spawn(serve_control(
        cfg.control.clone(),
        est.session_id,
        handle.clone(),
        Arc::clone(&pooled),
    ));
    let mut proxies = Vec::new();
    if let Some(p) = cfg.proxy.as_ref().filter(|p| p.capture == Capture::Tproxy) {
        let rules = p.rules().map_err(bad)?;
        let stats = Arc::default();
        for addr in &p.listen {
            let listener = tresse_proxy::tproxy::listen(*addr)?;
            tracing::info!(%addr, "TCP proxy listening");
            proxies.push(tokio::spawn(tresse_proxy::tproxy::run(
                listener,
                handle.clone(),
                rules.clone(),
                Arc::clone(&stats),
            )));
        }
    }
    tracing::info!(tun = %tun_name, "tresse-client up");
    let r = tokio::select! {
        r = driver => r.map_err(io::Error::other).and_then(|r| r),
        _ = tokio::signal::ctrl_c() => Ok(()),
    };
    handle.shutdown().await;
    control.abort();
    for p in proxies {
        p.abort();
    }
    if let Some(w) = watcher {
        w.abort();
    }
    let _ = std::fs::remove_file(&cfg.control);
    r
}

/// A UDP socket bound to `interface` (or following the routing table),
/// of the address family of `pop`.
fn bind_to(interface: Option<String>, pop: SocketAddr) -> io::Result<UdpSocket> {
    let local = if pop.is_ipv6() { "[::]:0" } else { "0.0.0.0:0" };
    let spec = BindSpec {
        interface: interface.map(Interface::Name),
        ..BindSpec::any(local.parse().map_err(|_| bad("local address"))?)
    };
    bind_udp(&spec)
}

fn lock(p: &Pooled) -> std::sync::MutexGuard<'_, BTreeMap<String, u8>> {
    p.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Tethered interfaces that are up and have an IPv4 address.
async fn usable(rule: &Rule) -> Vec<String> {
    let mut out = Vec::new();
    for name in scan(Path::new(SYS_NET), rule) {
        if has_ipv4(&name).await {
            out.push(name);
        }
    }
    out
}

async fn has_ipv4(name: &str) -> bool {
    tokio::process::Command::new("ip")
        .args(["-4", "-o", "addr", "show", "dev", name])
        .output()
        .await
        .is_ok_and(|o| o.status.success() && !o.stdout.is_empty())
}

/// Hand a bound socket to the driver as path `id`. False if the session
/// refused the path (no free slot).
async fn add_bound(
    handle: &DriverHandle,
    id: u8,
    socket: Arc<UdpSocket>,
    pop: SocketAddr,
) -> io::Result<bool> {
    let socket = handle.add_socket(socket).await?;
    let binding = PathBinding {
        socket,
        remote: Some(pop),
        learn: false,
    };
    // Carrier unknown: a phone's operator is not visible from here.
    match handle
        .add_path(
            id,
            binding,
            PathMeta {
                carrier: 0,
                backup: false,
            },
        )
        .await?
    {
        Ok(()) => Ok(true),
        Err(e) => {
            tracing::warn!(path = id, error = ?e, "pooled path refused");
            handle.remove_path(id).await?;
            Ok(false)
        }
    }
}

/// Pool tethered phones while the client runs: a new interface becomes a
/// path; a vanished one is closed at once rather than waiting for silence.
async fn watch(
    cfg: UsbConfig,
    rule: Rule,
    pop: SocketAddr,
    mut ids: IdPool,
    handle: DriverHandle,
    pooled: Pooled,
) -> io::Result<()> {
    let mut tick = tokio::time::interval(Duration::from_millis(cfg.scan_ms));
    loop {
        tick.tick().await;
        let now = usable(&rule).await;
        let gone: Vec<(String, u8)> = lock(&pooled)
            .iter()
            .filter(|(name, _)| !now.contains(name))
            .map(|(n, id)| (n.clone(), *id))
            .collect();
        for (name, id) in gone {
            tracing::info!(interface = %name, path = id, "tethered interface gone");
            handle.remove_path(id).await?;
            lock(&pooled).remove(&name);
        }
        for name in now {
            let (known, count, in_use) = {
                let p = lock(&pooled);
                (
                    p.contains_key(&name),
                    p.len(),
                    p.values().copied().collect::<Vec<_>>(),
                )
            };
            if known || count >= cfg.max_paths {
                continue;
            }
            let socket = match bind_to(Some(name.clone()), pop) {
                Ok(s) => Arc::new(s),
                Err(e) => {
                    tracing::warn!(interface = %name, error = %e, "bind failed");
                    continue;
                }
            };
            let Some(id) = ids.take(&in_use) else {
                continue;
            };
            if add_bound(&handle, id, socket, pop).await? {
                tracing::info!(interface = %name, path = id, "tethered interface pooled");
                lock(&pooled).insert(name, id);
            }
        }
    }
}

async fn add_route(prefix: &str, dev: &str) -> io::Result<()> {
    let status = tokio::process::Command::new("ip")
        .args(["route", "replace", prefix, "dev", dev])
        .status()
        .await?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "ip route replace {prefix} dev {dev}: {status}"
        )))
    }
}

async fn serve_control(
    path: std::path::PathBuf,
    session_id: u32,
    handle: DriverHandle,
    pooled: Pooled,
) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path)?;
    loop {
        let (stream, _) = listener.accept().await?;
        let handle = handle.clone();
        let pooled = Arc::clone(&pooled);
        tokio::spawn(async move {
            let (r, mut w) = stream.into_split();
            let mut line = String::new();
            if BufReader::new(r).read_line(&mut line).await.is_err() {
                return;
            }
            let answer = match line.trim() {
                "status" => match handle.stats().await {
                    Ok(s) => {
                        let mut out = format_status(session_id, &s);
                        for (name, id) in lock(&pooled).iter() {
                            out.push_str(&format!("usb {name} path {id}\n"));
                        }
                        out
                    }
                    Err(e) => format!("error: {e}\n"),
                },
                other => format!("unknown command: {other}\n"),
            };
            let _ = w.write_all(answer.as_bytes()).await;
        });
    }
}
