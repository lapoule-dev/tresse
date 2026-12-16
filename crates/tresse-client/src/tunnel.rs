//! The portable part of the client: sockets bound per path, the handshake,
//! and the driver with its captures over any [`PacketDevice`]. The Linux
//! daemon runs it over a TUN; the iOS and Android shells run it, through
//! `tresse-ffi`, over the packets their tunnel API hands them.

use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use tokio::net::UdpSocket;
use tokio::task::JoinHandle;
use tresse_adapt::Policy;
use tresse_core::{PathMeta, Role, SessionConfig};
use tresse_crypto::{
    AnyModule, Established, NullModule, StaticKeypair, StreamCipher, WgEmbedded, from_hex, random,
};
use tresse_io::{
    BindSpec, ConnectOptions, Datagram, Driver, DriverConfig, DriverHandle, Interface,
    PacketDevice, PathBinding, StreamSetup, bind_udp, connect,
};
use tresse_proxy::{ProxyRules, UdpConfig, UdpSplit, UdpStats};
use tresse_stream::Side;
use tresse_usertcp::{Config as UserConfig, SplitDevice, Stack};

use crate::config::{Capture, ClientConfig, CryptoChoice, PathConfig};

pub(crate) fn bad(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg.into())
}

/// The device's key pair and the PoP's public key, from the configuration.
pub fn keys(cfg: &ClientConfig) -> io::Result<(StaticKeypair, [u8; 32])> {
    let keypair = StaticKeypair::from_private(
        from_hex(&cfg.private_key).ok_or_else(|| bad("private_key: 64 hex digits"))?,
    );
    let pop_public =
        from_hex(&cfg.pop_public_key).ok_or_else(|| bad("pop_public_key: 64 hex digits"))?;
    Ok((keypair, pop_public))
}

/// The interface a path binds to: by name on Linux and Android
/// (`interface`), by index on Apple systems (`interface_index`, or else
/// the index of `interface`).
#[cfg(any(target_os = "linux", target_os = "android"))]
fn interface_of(p: &PathConfig) -> io::Result<Option<Interface>> {
    Ok(p.interface.clone().map(Interface::Name))
}

#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "tvos",
    target_os = "watchos"
))]
fn interface_of(p: &PathConfig) -> io::Result<Option<Interface>> {
    let index = match (p.interface_index, &p.interface) {
        (Some(i), _) => {
            Some(std::num::NonZeroU32::new(i).ok_or_else(|| bad("interface_index: not 0"))?)
        }
        (None, Some(name)) => Some(tresse_io::interface_index(name)?),
        (None, None) => None,
    };
    Ok(index.map(Interface::Index))
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios",
    target_os = "tvos",
    target_os = "watchos"
)))]
fn interface_of(_: &PathConfig) -> io::Result<Option<Interface>> {
    Ok(None)
}

/// A UDP socket for path `p`, bound to its interface (or following the
/// routing table), of the address family of its PoP address.
pub fn bind_path(p: &PathConfig) -> io::Result<UdpSocket> {
    bind_interface(interface_of(p)?, p.pop)
}

pub(crate) fn bind_interface(
    interface: Option<Interface>,
    pop: SocketAddr,
) -> io::Result<UdpSocket> {
    let local = if pop.is_ipv6() { "[::]:0" } else { "0.0.0.0:0" };
    let spec = BindSpec {
        interface,
        ..BindSpec::any(local.parse().map_err(|_| bad("local address"))?)
    };
    bind_udp(&spec)
}

/// One handshake (ADR 0002) on `socket`.
pub async fn handshake(
    socket: &UdpSocket,
    pop: SocketAddr,
    keypair: &StaticKeypair,
    pop_public: &[u8; 32],
    path_id: u8,
) -> io::Result<Established> {
    connect(
        socket,
        pop,
        keypair,
        pop_public,
        path_id,
        ConnectOptions::default(),
    )
    .await
}

type Running = (
    JoinHandle<io::Result<()>>,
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

/// Start the session `est` over `dev`: the driver, and in front of it the
/// captures the configuration asks for (user-space TCP, UDP relay). The
/// session has no path yet: see [`add_path`].
pub fn start_session<T: PacketDevice>(
    cfg: &ClientConfig,
    keypair: &StaticKeypair,
    pop_public: [u8; 32],
    est: &Established,
    dev: Arc<T>,
) -> io::Result<(JoinHandle<io::Result<()>>, DriverHandle)> {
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
    match udp {
        None => {
            let (d, h, _) = start_capturing(
                dcfg,
                Arc::clone(&dev),
                dev,
                mtu,
                user,
                crypto,
                streams,
                false,
            )?;
            Ok((d, h))
        }
        Some((rules, stripe, fec)) => {
            let stats = Arc::new(UdpStats::default());
            let (split, captured) = UdpSplit::new(Arc::clone(&dev), rules, Arc::clone(&stats));
            let (d, h, down) = start_capturing(
                dcfg,
                Arc::new(split),
                Arc::clone(&dev),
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
                    mtu: usize::from(mtu),
                    ..UdpConfig::default()
                },
                captured,
                down,
                h.clone(),
                dev,
                stats,
            ));
            tracing::info!("UDP relay on");
            Ok((d, h))
        }
    }
}

/// Hand a bound socket to the driver as path `id` towards `pop`. False if
/// the session refused the path (no free slot): it is then removed.
pub async fn add_path(
    handle: &DriverHandle,
    id: u8,
    socket: Arc<UdpSocket>,
    pop: SocketAddr,
    meta: PathMeta,
) -> io::Result<bool> {
    let socket = handle.add_socket(socket).await?;
    let binding = PathBinding {
        socket,
        remote: Some(pop),
        learn: false,
    };
    match handle.add_path(id, binding, meta).await? {
        Ok(()) => Ok(true),
        Err(e) => {
            tracing::warn!(path = id, error = ?e, "path refused");
            handle.remove_path(id).await?;
            Ok(false)
        }
    }
}

/// A running session over a device that is not a TUN of this process.
#[derive(Debug)]
pub struct Tunnel {
    pub session_id: u32,
    pub handle: DriverHandle,
    pub driver: JoinHandle<io::Result<()>>,
}

/// Bring a session up over `dev` with the configured paths: bind each,
/// handshake on the first that answers, start the driver and captures, add
/// every path. Paths whose interface is absent are skipped; they can be
/// added later with [`bind_path`] and [`add_path`].
pub async fn open<T: PacketDevice>(cfg: &ClientConfig, dev: Arc<T>) -> io::Result<Tunnel> {
    let (keypair, pop_public) = keys(cfg)?;
    let mut sockets = Vec::new();
    for p in &cfg.paths {
        match bind_path(p) {
            Ok(s) => sockets.push((p, Arc::new(s))),
            Err(e) => tracing::warn!(path = p.id, error = %e, "bind failed"),
        }
    }
    let mut established = None;
    for (p, s) in &sockets {
        match handshake(s, p.pop, &keypair, &pop_public, p.id).await {
            Ok(e) => {
                tracing::info!(path = p.id, session = e.session_id, "handshake done");
                established = Some(e);
                break;
            }
            Err(e) => tracing::warn!(path = p.id, error = %e, "handshake failed"),
        }
    }
    let est =
        established.ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "no PoP answer"))?;
    let (driver, handle) = start_session(cfg, &keypair, pop_public, &est, dev)?;
    for (p, s) in sockets {
        let meta = PathMeta {
            carrier: p.carrier,
            backup: p.metered,
        };
        add_path(&handle, p.id, s, p.pop, meta).await?;
    }
    Ok(Tunnel {
        session_id: est.session_id,
        handle,
        driver,
    })
}
