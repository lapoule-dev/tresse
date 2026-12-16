//! The client daemon (Linux and macOS).

use std::collections::BTreeMap;
use std::io;
use std::net::SocketAddr;
#[cfg(target_os = "linux")]
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UdpSocket;
use tokio::net::UnixListener;
use tresse_core::{PathMeta, PathState};
use tresse_io::{DriverHandle, Interface, TunSpec, open_tun};

#[cfg(target_os = "linux")]
use crate::config::Capture;
use crate::config::{ClientConfig, UsbConfig};
use crate::control::{format_metrics, format_status};
use crate::tunnel::{add_path, bad, bind_interface, bind_path, handshake, keys, start_session};
#[cfg(target_os = "linux")]
use crate::usb::scan;
use crate::usb::{IdPool, Rule};

#[cfg(target_os = "linux")]
const SYS_NET: &str = "/sys/class/net";

/// Pooled interfaces and their path ids, shared with the control socket.
type Pooled = Arc<Mutex<BTreeMap<String, u8>>>;

use crate::links::{Live, Switches, Uplink};

/// How long a link whose path never answered is left alone.
const RETRY_AFTER: Duration = Duration::from_secs(30);

type Control = Arc<Mutex<Switches>>;

fn switches(c: &Control) -> std::sync::MutexGuard<'_, Switches> {
    c.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Run the client until Ctrl-C or a fatal error.
pub async fn run(cfg: ClientConfig) -> io::Result<()> {
    let (keypair, pop_public) = keys(&cfg)?;
    let ctl: Control = Arc::new(Mutex::new(Switches::load(cfg.state.clone())));
    #[cfg(not(target_os = "linux"))]
    if cfg.proxy.is_some() {
        return Err(bad(
            "[proxy] needs Linux (TPROXY): remove it on this platform",
        ));
    }

    // One socket per path, bound to its interface.
    let mut sockets = Vec::new();
    for p in &cfg.paths {
        sockets.push(Arc::new(bind_path(p)?));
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
        async move { handshake(&socket, pop, &keypair, &pop_public, path_id).await }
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
            for Uplink { name, id, .. } in usable(rule, pop).await {
                if switches(&ctl).is_off(&id) {
                    continue;
                }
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
    // Before the tunnel takes the default routes: keep the PoP reachable.
    #[cfg(not(target_os = "linux"))]
    let mut pinned = pin_pop_routes(&cfg).await;
    #[cfg(not(target_os = "linux"))]
    if let Some((name, _, _)) = &first_usb
        && let Some(pop) = cfg.usb.as_ref().and_then(|u| u.pop(&cfg.paths))
        && pin_one(pop.ip(), Some(name)).await
    {
        pinned.push(Pinned {
            pop: pop.ip(),
            interface: Some(name.clone()),
        });
    }
    for r in &cfg.routes {
        add_route(r, &tun_name).await?;
    }

    let (driver, handle) = start_session(&cfg, &keypair, pop_public, &est, tun)?;
    for (p, s) in cfg.paths.iter().zip(sockets) {
        let meta = PathMeta {
            carrier: p.carrier,
            backup: p.metered,
        };
        if !add_path(&handle, p.id, s, p.pop, meta).await? {
            return Err(io::Error::other(format!("path {} refused", p.id)));
        }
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
                Arc::clone(&ctl),
            )))
        }
        None => None,
    };

    let control = tokio::spawn(serve_control(
        cfg.control.clone(),
        est.session_id,
        handle.clone(),
        Arc::clone(&pooled),
        Arc::clone(&ctl),
    ));
    #[cfg_attr(not(target_os = "linux"), allow(unused_mut))]
    let mut proxies: Vec<tokio::task::JoinHandle<io::Result<()>>> = Vec::new();
    #[cfg(target_os = "linux")]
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
    #[cfg(not(target_os = "linux"))]
    unpin_pop_routes(&pinned).await;
    #[cfg(not(target_os = "linux"))]
    if let Some(pop) = cfg.usb.as_ref().and_then(|u| u.pop(&cfg.paths)) {
        let names: Vec<String> = lock(&pooled).keys().cloned().collect();
        for n in names {
            unpin_one(pop.ip(), Some(&n)).await;
        }
    }
    r
}

/// A host route to a PoP, kept outside the tunnel.
#[cfg(not(target_os = "linux"))]
struct Pinned {
    pop: std::net::IpAddr,
    interface: Option<String>,
}

/// On macOS a socket bound to an interface (`IP_BOUND_IF`) still fails with
/// "Network is unreachable" once `0.0.0.0/1` and `128.0.0.0/1` point into the
/// tunnel. As `wg-quick` does, give each PoP a host route through the
/// gateway of the path's interface, scoped to it so that two paths to one
/// PoP do not collide.
#[cfg(not(target_os = "linux"))]
async fn pin_pop_routes(cfg: &ClientConfig) -> Vec<Pinned> {
    let mut out = Vec::new();
    for p in &cfg.paths {
        let ip = p.pop.ip();
        if ip.is_ipv6() {
            tracing::warn!(%ip, "IPv6 PoP: no host route added");
            continue;
        }
        if pin_one(ip, p.interface.as_deref()).await {
            out.push(Pinned {
                pop: ip,
                interface: p.interface.clone(),
            });
        }
    }
    out
}

/// The host route of one PoP through the gateway of `interface`.
#[cfg(not(target_os = "linux"))]
async fn pin_one(ip: std::net::IpAddr, interface: Option<&str>) -> bool {
    if ip.is_ipv6() {
        return false;
    }
    let mut get = vec!["-n", "get", "default"];
    if let Some(i) = interface {
        get.extend(["-ifscope", i]);
    }
    let Some(gateway) = route_output(&get).await.and_then(|o| gateway_of(&o)) else {
        tracing::warn!(%ip, ?interface, "no gateway found: PoP route not pinned");
        return false;
    };
    let ip_s = ip.to_string();
    let mut add = vec!["-n", "add", "-host", ip_s.as_str(), gateway.as_str()];
    if let Some(i) = interface {
        add.extend(["-ifscope", i]);
    }
    let mut del = vec!["-n", "delete", "-host", ip_s.as_str()];
    if let Some(i) = interface {
        del.extend(["-ifscope", i]);
    }
    let _ = route_output(&del).await;
    let ok = route_output(&add).await.is_some();
    if !ok {
        tracing::warn!(%ip, ?interface, "PoP host route refused");
    }
    ok
}

#[cfg(not(target_os = "linux"))]
async fn unpin_one(ip: std::net::IpAddr, interface: Option<&str>) {
    let ip_s = ip.to_string();
    let mut args = vec!["-n", "delete", "-host", ip_s.as_str()];
    if let Some(i) = interface {
        args.extend(["-ifscope", i]);
    }
    let _ = route_output(&args).await;
}

#[cfg(not(target_os = "linux"))]
async fn unpin_pop_routes(pinned: &[Pinned]) {
    for p in pinned {
        let ip = p.pop.to_string();
        let mut args = vec!["-n", "delete", "-host", ip.as_str()];
        if let Some(i) = &p.interface {
            args.extend(["-ifscope", i]);
        }
        let _ = route_output(&args).await;
    }
}

/// Standard output of `/sbin/route`, if it succeeded.
#[cfg(not(target_os = "linux"))]
async fn route_output(args: &[&str]) -> Option<String> {
    let o = tokio::process::Command::new("/sbin/route")
        .args(args)
        .output()
        .await
        .ok()?;
    o.status
        .success()
        .then(|| String::from_utf8_lossy(&o.stdout).into_owned())
}

/// The `gateway:` line of `route get`.
#[cfg(not(target_os = "linux"))]
fn gateway_of(output: &str) -> Option<String> {
    output
        .lines()
        .find_map(|l| l.trim().strip_prefix("gateway:"))
        .map(|g| g.trim().to_string())
}

/// A socket bound to the named interface; where sockets bind by index
/// (Apple systems), the name is resolved first.
fn bind_to(interface: Option<String>, pop: SocketAddr) -> io::Result<UdpSocket> {
    #[cfg(target_os = "linux")]
    let interface = interface.map(Interface::Name);
    #[cfg(not(target_os = "linux"))]
    let interface = interface
        .map(|n| tresse_io::interface_index(&n).map(Interface::Index))
        .transpose()?;
    bind_interface(interface, pop)
}

fn lock(p: &Pooled) -> std::sync::MutexGuard<'_, BTreeMap<String, u8>> {
    p.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Tethered interfaces that are up and have an IPv4 address.
#[cfg(target_os = "linux")]
async fn usable(rule: &Rule, _pop: SocketAddr) -> Vec<Uplink> {
    let mut out = Vec::new();
    for name in scan(Path::new(SYS_NET), rule) {
        if has_ipv4(&name).await {
            let id = std::fs::read_to_string(Path::new(SYS_NET).join(&name).join("address"))
                .map_or_else(|_| name.clone(), |a| a.trim().to_owned());
            out.push(Uplink {
                kind: "usb".to_owned(),
                label: name.clone(),
                name,
                id,
                ..Uplink::default()
            });
        }
    }
    out
}

/// Uplinks of this Mac that can reach the PoP (see `macos`).
#[cfg(target_os = "macos")]
async fn usable(rule: &Rule, pop: SocketAddr) -> Vec<Uplink> {
    crate::macos::uplinks(pop, &rule.name_prefixes, &rule.exclude).await
}

#[cfg(target_os = "linux")]
async fn has_ipv4(name: &str) -> bool {
    tokio::process::Command::new("ip")
        .args(["-4", "-o", "addr", "show", "dev", name])
        .output()
        .await
        .is_ok_and(|o| o.status.success() && !o.stdout.is_empty())
}

/// Pool a tethered phone's socket as path `id`. Carrier unknown: a
/// phone's operator is not visible from here.
async fn add_bound(
    handle: &DriverHandle,
    id: u8,
    socket: Arc<UdpSocket>,
    pop: SocketAddr,
) -> io::Result<bool> {
    let meta = PathMeta {
        carrier: 0,
        backup: false,
    };
    add_path(handle, id, socket, pop, meta).await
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
    ctl: Control,
) -> io::Result<()> {
    let mut tick = tokio::time::interval(Duration::from_millis(cfg.scan_ms));
    loop {
        tick.tick().await;
        let seen = usable(&rule, pop).await;
        {
            let mut sw = switches(&ctl);
            sw.seen = seen.iter().map(|u| (u.name.clone(), u.clone())).collect();
            sw.rename_off();
        }
        // A path that stayed closed does not reach the PoP: release it, try later.
        if let Ok(stats) = handle.stats().await {
            let dead: Vec<(String, u8)> = lock(&pooled)
                .iter()
                .filter(|(_, id)| {
                    stats
                        .paths
                        .iter()
                        .any(|p| p.path_id == **id && p.state == PathState::Closed)
                })
                .map(|(n, id)| (n.clone(), *id))
                .collect();
            for (name, id) in dead {
                tracing::warn!(interface = %name, path = id, "no answer from the PoP: path released");
                handle.remove_path(id).await?;
                lock(&pooled).remove(&name);
                {
                    let mut sw = switches(&ctl);
                    let id = sw
                        .seen
                        .get(&name)
                        .map_or_else(|| name.clone(), |u| u.id.clone());
                    sw.retry.insert(id, std::time::Instant::now() + RETRY_AFTER);
                }
                #[cfg(not(target_os = "linux"))]
                unpin_one(pop.ip(), Some(&name)).await;
            }
        }
        let now: Vec<String> = {
            let mut sw = switches(&ctl);
            let t = std::time::Instant::now();
            sw.retry.retain(|_, at| *at > t);
            seen.into_iter()
                .filter(|u| !sw.is_off(&u.id) && !sw.retry.contains_key(&u.id))
                .map(|u| u.name)
                .collect()
        };
        let gone: Vec<(String, u8)> = lock(&pooled)
            .iter()
            .filter(|(name, _)| !now.contains(name))
            .map(|(n, id)| (n.clone(), *id))
            .collect();
        for (name, id) in gone {
            tracing::info!(interface = %name, path = id, "tethered interface gone");
            handle.remove_path(id).await?;
            lock(&pooled).remove(&name);
            #[cfg(not(target_os = "linux"))]
            unpin_one(pop.ip(), Some(&name)).await;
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
            #[cfg(not(target_os = "linux"))]
            pin_one(pop.ip(), Some(&name)).await;
            if add_bound(&handle, id, socket, pop).await? {
                tracing::info!(interface = %name, path = id, "tethered interface pooled");
                lock(&pooled).insert(name, id);
            }
        }
    }
}

/// Route `prefix` into the tunnel interface `dev`.
async fn add_route(prefix: &str, dev: &str) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    let status = tokio::process::Command::new("ip")
        .args(["route", "replace", prefix, "dev", dev])
        .status()
        .await?;
    // `route` has no "replace": drop a stale entry first.
    #[cfg(not(target_os = "linux"))]
    let status = {
        let family: &[&str] = if prefix.contains(':') {
            &["-inet6"]
        } else {
            &[]
        };
        let _ = tokio::process::Command::new("/sbin/route")
            .args(["-n", "delete"])
            .args(family)
            .args(["-net", prefix])
            .output()
            .await;
        tokio::process::Command::new("/sbin/route")
            .args(["-n", "add"])
            .args(family)
            .args(["-net", prefix, "-interface", dev])
            .status()
            .await?
    };
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "route {prefix} dev {dev}: {status}"
        )))
    }
}

async fn serve_control(
    path: std::path::PathBuf,
    session_id: u32,
    handle: DriverHandle,
    pooled: Pooled,
    ctl: Control,
) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path)?;
    // The commands are read-only (status, metrics): on macOS the menu bar
    // app, which runs as the user, reads them from the daemon, which is root.
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o666))?;
    }
    loop {
        let (stream, _) = listener.accept().await?;
        let handle = handle.clone();
        let pooled = Arc::clone(&pooled);
        let ctl = Arc::clone(&ctl);
        tokio::spawn(async move {
            let (r, mut w) = stream.into_split();
            let mut line = String::new();
            if BufReader::new(r).read_line(&mut line).await.is_err() {
                return;
            }
            let line = line.trim();
            let answer = match line {
                "paths" => {
                    let infos = handle.stats().await.map(|s| s.paths).unwrap_or_default();
                    let lookup = |id: u8| {
                        infos.iter().find(|p| p.path_id == id).map(|p| Live {
                            state: format!("{:?}", p.state),
                            rtt_ms: p.srtt.as_micros() as f64 / 1000.0,
                            loss_pct: p.loss_q16.saturating_mul(100) >> 16,
                            kbps: p.bandwidth_kbps,
                        })
                    };
                    switches(&ctl).list(&lock(&pooled), &lookup)
                }
                l if l.starts_with("enable ") || l.starts_with("disable ") => {
                    let (verb, name) = l.split_once(' ').unwrap_or_default();
                    if switches(&ctl).set(name.trim(), verb == "enable") {
                        "ok\n".to_owned()
                    } else {
                        format!("error: no link {}\n", name.trim())
                    }
                }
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
                "metrics" => match handle.stats().await {
                    Ok(s) => format_metrics(session_id, &s),
                    Err(e) => format!("error: {e}\n"),
                },
                other => format!("unknown command: {other}\n"),
            };
            let _ = w.write_all(answer.as_bytes()).await;
        });
    }
}

#[cfg(all(test, not(target_os = "linux")))]
mod tests {
    use super::gateway_of;

    #[test]
    fn gateway_is_read_from_route_get() {
        let out = "   route to: default\ndestination: default\n    gateway: 192.168.1.254\n  interface: en0\n";
        assert_eq!(gateway_of(out).as_deref(), Some("192.168.1.254"));
        assert_eq!(gateway_of("no such route"), None);
    }
}
