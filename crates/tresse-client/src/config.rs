//! Client configuration (TOML).
//!
//! ```toml
//! private_key = "<64 hex digits>"
//! pop_public_key = "<64 hex digits>"
//! crypto = "wireguard"                 # or "null"
//! control = "/run/tresse/client.sock"
//! pop = "203.0.113.10:51820"           # the PoP, for every path and [usb]
//! state = "/usr/local/var/tresse/links-off"   # links switched off (default shown: macOS)
//! routes = ["0.0.0.0/1", "128.0.0.0/1", "::/1", "8000::/1"]
//!
//! [tun]
//! name = "tresse0"
//! address = "10.77.0.2"
//! prefix = 24
//! address6 = "fd77::2"                 # optional: IPv6 in the tunnel
//! prefix6 = 64
//! mtu = 1380
//! dns = ["1.1.1.1"]                    # iOS and Android only
//!
//! [[path]]
//! id = 0
//! interface = "wlan0"                 # "en0", "pdp_ip0" on an iPhone
//! pop = "203.0.113.10:51820"           # optional: the top-level `pop` by default
//! carrier = 0                          # MCC*1000+MNC of a cellular path
//! metered = false                      # true: backup only (ADR 0015)
//!
//! [usb]                                # optional: pool tethered phones
//! pop = "203.0.113.10:51820"           # default: the first path's PoP
//! drivers = ["rndis_host", "cdc_ncm", "cdc_ether", "ipheth"]
//! names = []                           # extra interface name prefixes
//! scan_ms = 1000
//! max_paths = 4
//!
//! [proxy]                              # optional: split TCP proxy (ADR 0011)
//! capture = "tproxy"                   # or "user": smoltcp on the TUN (ADR 0012)
//! listen = ["0.0.0.0:7071", "[::]:7071"]  # TPROXY listeners
//! ports = [443, 80]                    # empty: every port
//! destinations = []                    # prefixes; empty: everywhere
//! exclude = ["10.0.0.0/8"]
//!
//! [udp]                                # optional: UDP relay (ADR 0014)
//! ports = [443, 3478, 19302]           # empty: every port
//! destinations = []                    # prefixes; empty: everywhere
//! exclude = []
//! stripe = true                        # spread each flow over every path (ADR 0016)
//! fec = true                           # protect interactive flows (ADR 0018)
//! ```
//!
//! With `[usb]`, `[[path]]` may be empty: the client waits for a phone.
//! On macOS, with neither `[[path]]` nor `[usb]`, every active `en*`
//! interface (Wi-Fi, Ethernet, a phone tethered over USB-C) becomes a path
//! while it is up, and ceases to be one when it goes: nothing to configure
//! but `pop`.
//! With `[proxy]`, the TCP connections that `scripts/client-tproxy.sh`
//! redirects are terminated locally and carried in tresse streams; the PoP
//! opens the real connections. With `[udp]`, the UDP datagrams it selects
//! are taken from the TUN and leave from the PoP as plain UDP, one PoP
//! socket per application socket.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::PathBuf;

use serde::Deserialize;
use tresse_proxy::{Cidr, ProxyRules};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum CryptoChoice {
    #[default]
    Wireguard,
    Null,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct TunConfig {
    pub name: Option<String>,
    pub address: Ipv4Addr,
    pub prefix: u8,
    /// IPv6 address of the tunnel, if it carries IPv6 (`prefix6`).
    #[serde(default)]
    pub address6: Option<Ipv6Addr>,
    #[serde(default = "default_prefix6")]
    pub prefix6: u8,
    #[serde(default = "default_mtu")]
    pub mtu: u16,
    /// Resolvers the tunnel hands to the system, on the platforms whose
    /// tunnel API sets them (iOS, Android). Linux leaves DNS alone.
    #[serde(default)]
    pub dns: Vec<IpAddr>,
}

fn default_prefix6() -> u8 {
    64
}

fn default_mtu() -> u16 {
    1380
}

fn default_state() -> PathBuf {
    PathBuf::from(if cfg!(target_os = "macos") {
        "/usr/local/var/tresse/links-off"
    } else {
        "/var/lib/tresse/links-off"
    })
}

fn default_control() -> PathBuf {
    PathBuf::from("/run/tresse/client.sock")
}

/// One path: an interface and the PoP address reached through it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct PathConfig {
    pub id: u8,
    /// Interface to bind to; absent follows the routing table.
    #[serde(default)]
    pub interface: Option<String>,
    /// The same by index, for Apple systems, where sockets bind by index
    /// (`IP_BOUND_IF`); the shell resolves it (`if_nametoindex`).
    #[serde(default)]
    pub interface_index: Option<u32>,
    /// The PoP reached through this path; absent: the top-level `pop`.
    #[serde(default = "unset_pop")]
    pub pop: SocketAddr,
    /// Mobile network (MCC × 1000 + MNC), 0 if not cellular or unknown.
    #[serde(default)]
    pub carrier: u32,
    /// Keep this path for backup: it carries data only when no other path
    /// is in service, and the PoP is told to do the same (ADR 0015).
    #[serde(default)]
    pub metered: bool,
}

/// Stands for "no `pop` in this table" until the top-level one is applied.
fn unset_pop() -> SocketAddr {
    SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0))
}

impl PathConfig {
    /// One path from the body of a `[[path]]` table, which names its PoP.
    pub fn from_toml(s: &str) -> Result<Self, String> {
        let p: Self = toml::from_str(s).map_err(|e| e.to_string())?;
        if p.pop == unset_pop() {
            return Err("path: pop is needed".into());
        }
        Ok(p)
    }
}

/// Pooling of phones tethered over USB.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UsbConfig {
    /// PoP address used on pooled interfaces; default: the first path's.
    pub pop: Option<SocketAddr>,
    #[serde(default = "default_drivers")]
    pub drivers: Vec<String>,
    /// Interface name prefixes pooled whatever their driver.
    #[serde(default)]
    pub names: Vec<String>,
    /// Interval between scans, milliseconds.
    #[serde(default = "default_scan_ms")]
    pub scan_ms: u64,
    /// Pooled paths at most at once.
    #[serde(default = "default_max_paths")]
    pub max_paths: usize,
}

fn default_drivers() -> Vec<String> {
    crate::usb::TETHER_DRIVERS
        .iter()
        .map(|s| (*s).to_owned())
        .collect()
}

fn default_scan_ms() -> u64 {
    1000
}

fn default_max_paths() -> usize {
    4
}

impl UsbConfig {
    /// Every uplink that reaches the top-level PoP (macOS).
    pub fn automatic() -> Self {
        Self {
            pop: None,
            drivers: Vec::new(),
            names: Vec::new(),
            scan_ms: default_scan_ms(),
            max_paths: default_max_paths(),
        }
    }

    /// The PoP address for pooled paths.
    pub fn pop(&self, paths: &[PathConfig]) -> Option<SocketAddr> {
        self.pop.or_else(|| paths.first().map(|p| p.pop))
    }
}

/// How the client takes TCP connections.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Capture {
    /// The kernel terminates them (`scripts/client-tproxy.sh`).
    #[default]
    Tproxy,
    /// A user-space stack terminates them on the TUN: the code path of
    /// platforms without TPROXY.
    User,
}

/// The split TCP proxy.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ProxyConfig {
    #[serde(default)]
    pub capture: Capture,
    #[serde(default = "default_proxy_listen")]
    pub listen: Vec<SocketAddr>,
    #[serde(default)]
    pub ports: Vec<u16>,
    #[serde(default)]
    pub destinations: Vec<String>,
    #[serde(default)]
    pub exclude: Vec<String>,
}

fn default_proxy_listen() -> Vec<SocketAddr> {
    let v4 = SocketAddr::from((Ipv4Addr::UNSPECIFIED, 7071));
    let v6 = SocketAddr::from((std::net::Ipv6Addr::UNSPECIFIED, 7071));
    vec![v4, v6]
}

impl ProxyConfig {
    /// The rules, or which prefix does not parse.
    pub fn rules(&self) -> Result<ProxyRules, String> {
        let parse = |v: &[String]| {
            v.iter()
                .map(|c| c.parse::<Cidr>().map_err(|e| format!("[proxy] {c}: {e}")))
                .collect::<Result<Vec<_>, _>>()
        };
        Ok(ProxyRules {
            ports: self.ports.clone(),
            destinations: parse(&self.destinations)?,
            exclude: parse(&self.exclude)?,
        })
    }
}

/// The UDP relay: which datagrams leave from the PoP as plain UDP.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct UdpRelayConfig {
    #[serde(default)]
    pub ports: Vec<u16>,
    /// Stripe flows that are not real-time over every path.
    #[serde(default = "yes")]
    pub stripe: bool,
    /// Protect interactive flows (calls, video, games) with forward error
    /// correction.
    #[serde(default = "yes")]
    pub fec: bool,
    #[serde(default)]
    pub destinations: Vec<String>,
    #[serde(default)]
    pub exclude: Vec<String>,
}

impl UdpRelayConfig {
    /// The rules, or which prefix does not parse.
    pub fn rules(&self) -> Result<ProxyRules, String> {
        let parse = |v: &[String]| {
            v.iter()
                .map(|c| c.parse::<Cidr>().map_err(|e| format!("[udp] {c}: {e}")))
                .collect::<Result<Vec<_>, _>>()
        };
        Ok(ProxyRules {
            ports: self.ports.clone(),
            destinations: parse(&self.destinations)?,
            exclude: parse(&self.exclude)?,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ClientConfig {
    pub private_key: String,
    pub pop_public_key: String,
    #[serde(default)]
    pub crypto: CryptoChoice,
    #[serde(default = "default_control")]
    pub control: PathBuf,
    /// IPv4 and IPv6 prefixes routed into the tunnel.
    #[serde(default)]
    pub routes: Vec<String>,
    pub tun: TunConfig,
    /// Where the daemon remembers the links the user switched off.
    #[serde(default = "default_state")]
    pub state: PathBuf,
    /// The PoP, for every path that does not name its own and for `[usb]`.
    #[serde(default)]
    pub pop: Option<SocketAddr>,
    #[serde(rename = "path", default)]
    pub paths: Vec<PathConfig>,
    pub usb: Option<UsbConfig>,
    pub proxy: Option<ProxyConfig>,
    pub udp: Option<UdpRelayConfig>,
}

impl ClientConfig {
    pub fn from_toml(s: &str) -> Result<Self, String> {
        let mut c: Self = toml::from_str(s).map_err(|e| e.to_string())?;
        for p in &mut c.paths {
            if p.pop == unset_pop() {
                p.pop = c
                    .pop
                    .ok_or_else(|| format!("path {}: no pop, and no top-level pop", p.id))?;
            }
        }
        // macOS pools its interfaces by itself unless told which to use.
        #[cfg(target_os = "macos")]
        if c.paths.is_empty() && c.usb.is_none() && c.pop.is_some() {
            c.usb = Some(UsbConfig::automatic());
        }
        if let Some(u) = &mut c.usb
            && u.pop.is_none()
        {
            u.pop = c.pop.or_else(|| c.paths.first().map(|p| p.pop));
        }
        match &c.usb {
            None if c.paths.is_empty() => {
                return Err("at least one [[path]] or a [usb] section is needed".into());
            }
            Some(u) if u.pop(&c.paths).is_none() => {
                return Err("[usb] needs pop when there is no [[path]]".into());
            }
            Some(u) if u.max_paths == 0 || u.scan_ms == 0 => {
                return Err("[usb]: max_paths and scan_ms must be positive".into());
            }
            _ => {}
        }
        let mut ids: Vec<u8> = c.paths.iter().map(|p| p.id).collect();
        ids.sort_unstable();
        ids.dedup();
        if ids.len() != c.paths.len() {
            return Err("path ids must be distinct".into());
        }
        for r in &c.routes {
            match parse_any_prefix(r) {
                Some((IpAddr::V6(_), _)) if c.tun.address6.is_none() => {
                    return Err(format!("route {r}: IPv6 needs [tun] address6"));
                }
                Some(_) => {}
                None => return Err(format!("route {r}: expected an address/len")),
            }
        }
        if let Some(p) = &c.proxy {
            p.rules()?;
            if p.listen.is_empty() {
                return Err("[proxy] needs at least one listen address".into());
            }
        }
        if let Some(u) = &c.udp {
            u.rules()?;
        }
        Ok(c)
    }
}

/// Parse an IPv4 or IPv6 prefix, `address/len`.
pub fn parse_any_prefix(s: &str) -> Option<(IpAddr, u8)> {
    let (a, l) = s.split_once('/')?;
    let len: u8 = l.parse().ok()?;
    let a: IpAddr = a.parse().ok()?;
    (len <= if a.is_ipv4() { 32 } else { 128 }).then_some((a, len))
}

/// Parse `a.b.c.d/len`.
pub fn parse_prefix(s: &str) -> Option<(Ipv4Addr, u8)> {
    let (a, l) = s.split_once('/')?;
    let len: u8 = l.parse().ok()?;
    (len <= 32).then_some(())?;
    Some((a.parse().ok()?, len))
}

fn yes() -> bool {
    true
}
