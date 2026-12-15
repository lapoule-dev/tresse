//! The client daemon (Linux).

use std::io;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;
use tresse_adapt::Policy;
use tresse_core::{PathMeta, Role, SessionConfig};
use tresse_crypto::{AnyModule, NullModule, StaticKeypair, WgEmbedded, from_hex, random};
use tresse_io::{
    BindSpec, ConnectOptions, Driver, DriverConfig, DriverHandle, Interface, PathBinding, TunSpec,
    bind_udp, connect, open_tun,
};

use crate::config::{ClientConfig, CryptoChoice};
use crate::control::format_status;

fn bad(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg.into())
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
        let local = if p.pop.is_ipv6() {
            "[::]:0"
        } else {
            "0.0.0.0:0"
        };
        let spec = BindSpec {
            interface: p.interface.clone().map(Interface::Name),
            ..BindSpec::any(local.parse().map_err(|_| bad("local address"))?)
        };
        sockets.push(Arc::new(bind_udp(&spec)?));
    }

    // Handshake on the first path that answers.
    let mut established = None;
    for (p, s) in cfg.paths.iter().zip(&sockets) {
        match connect(
            s,
            p.pop,
            &keypair,
            &pop_public,
            p.id,
            ConnectOptions::default(),
        )
        .await
        {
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

    let tun = Arc::new(open_tun(&TunSpec {
        name: cfg.tun.name.clone(),
        ipv4: (cfg.tun.address, cfg.tun.prefix),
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
    let (driver, handle) = Driver::new(dcfg, tun, crypto);
    let driver = tokio::spawn(driver.run());
    for (p, s) in cfg.paths.iter().zip(sockets) {
        let socket = handle.add_socket(s).await?;
        let binding = PathBinding {
            socket,
            remote: Some(p.pop),
            learn: false,
        };
        handle
            .add_path(p.id, binding, PathMeta { carrier: p.carrier })
            .await?
            .map_err(|e| io::Error::other(format!("path {}: {e:?}", p.id)))?;
    }

    let control = tokio::spawn(serve_control(
        cfg.control.clone(),
        est.session_id,
        handle.clone(),
    ));
    tracing::info!(tun = %tun_name, "tresse-client up");
    let r = tokio::select! {
        r = driver => r.map_err(io::Error::other).and_then(|r| r),
        _ = tokio::signal::ctrl_c() => Ok(()),
    };
    handle.shutdown().await;
    control.abort();
    let _ = std::fs::remove_file(&cfg.control);
    r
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
) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path)?;
    loop {
        let (stream, _) = listener.accept().await?;
        let handle = handle.clone();
        tokio::spawn(async move {
            let (r, mut w) = stream.into_split();
            let mut line = String::new();
            if BufReader::new(r).read_line(&mut line).await.is_err() {
                return;
            }
            let answer = match line.trim() {
                "status" => match handle.stats().await {
                    Ok(s) => format_status(session_id, &s),
                    Err(e) => format!("error: {e}\n"),
                },
                other => format!("unknown command: {other}\n"),
            };
            let _ = w.write_all(answer.as_bytes()).await;
        });
    }
}
