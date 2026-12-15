//! PoP configuration (TOML).
//!
//! ```toml
//! listen = "0.0.0.0:51820"
//! private_key = "<64 hex digits>"   # `tresse-pop keygen`
//! crypto = "wireguard"              # or "null" (bench, trusted networks)
//!
//! [tun]
//! name = "tresse0"
//! address = "10.77.0.1"
//! prefix = 24
//! mtu = 1380
//!
//! [[device]]
//! name = "laptop"
//! public_key = "<64 hex digits>"
//! address = "10.77.0.2"
//!
//! [egress]                          # the split TCP proxy (ADR 0011) and UDP relay (ADR 0014)
//! enabled = true                    # default
//! allow = []                        # exceptions to the deny list
//! deny = []                         # prefixes refused besides the defaults
//! ```
//!
//! The PoP opens TCP connections for the streams devices open, and sends
//! the UDP datagrams they relay, except to its own networks: private, loopback, link-local (cloud metadata),
//! shared, multicast and reserved ranges, and port 25.

use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};

use serde::Deserialize;
use tresse_proxy::{Cidr, EgressPolicy};

/// Crypto module of every session.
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
    /// IPv6 address of the tunnel, with `prefix6`: carries the devices'
    /// IPv6 traffic.
    #[serde(default)]
    pub address6: Option<Ipv6Addr>,
    #[serde(default = "default_prefix6")]
    pub prefix6: u8,
    #[serde(default = "default_mtu")]
    pub mtu: u16,
}

fn default_prefix6() -> u8 {
    64
}

/// Inner MTU: 1500 minus IP, UDP, the tresse header and WireGuard's overhead,
/// rounded down.
fn default_mtu() -> u16 {
    1380
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct DeviceConfig {
    pub name: String,
    pub public_key: String,
    /// The device's inner address: packets to it go to its session, and its
    /// session may only send from it.
    pub address: Ipv4Addr,
    /// The device's inner IPv6 address, if it has one: same rules.
    #[serde(default)]
    pub address6: Option<Ipv6Addr>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct PopConfig {
    pub listen: SocketAddr,
    pub private_key: String,
    #[serde(default)]
    pub crypto: CryptoChoice,
    pub tun: TunConfig,
    #[serde(default, rename = "device")]
    pub devices: Vec<DeviceConfig>,
    #[serde(default)]
    pub egress: EgressConfig,
    /// Threads serving sessions, each with its socket and TUN queue
    /// (ADR 0019); 0: one per core. Linux only; elsewhere one.
    #[serde(default)]
    pub shards: usize,
}

impl PopConfig {
    /// The number of shards to run.
    pub fn shard_count(&self) -> usize {
        match self.shards {
            0 => std::thread::available_parallelism().map_or(1, usize::from),
            n => n,
        }
    }
}

/// Egress for the split TCP proxy and the UDP relay.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct EgressConfig {
    #[serde(default = "yes")]
    pub enabled: bool,
    #[serde(default)]
    pub allow: Vec<String>,
    #[serde(default)]
    pub deny: Vec<String>,
}

fn yes() -> bool {
    true
}

impl Default for EgressConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            allow: Vec::new(),
            deny: Vec::new(),
        }
    }
}

impl EgressConfig {
    /// The policy, or which prefix does not parse.
    pub fn policy(&self) -> Result<EgressPolicy, String> {
        let parse = |v: &[String]| {
            v.iter()
                .map(|c| c.parse::<Cidr>().map_err(|e| format!("[egress] {c}: {e}")))
                .collect::<Result<Vec<_>, _>>()
        };
        let mut p = EgressPolicy {
            allow: parse(&self.allow)?,
            ..EgressPolicy::default()
        };
        p.deny.extend(parse(&self.deny)?);
        Ok(p)
    }
}

impl PopConfig {
    pub fn from_toml(s: &str) -> Result<Self, String> {
        let c: Self = toml::from_str(s).map_err(|e| e.to_string())?;
        c.egress.policy()?;
        Ok(c)
    }
}
