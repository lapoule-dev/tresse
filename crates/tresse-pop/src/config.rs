//! PoP configuration (TOML).
//!
//! ```toml
//! listen = "0.0.0.0:51820"
//! private_key = "<64 hex digits>"   # `tresse-pop keygen`
//! crypto = "wireguard"              # or "null" (bench, trusted networks)
//! max_pps = 10000                   # datagrams per second per session, 0: no cap (ADR 0033)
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
//! # max_pps = 0                     # this device's own cap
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
    /// Cap on the datagrams this device's session sends per second,
    /// replacing the PoP's `max_pps`; 0 lifts it.
    #[serde(default)]
    pub max_pps: Option<u32>,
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
    /// Cap on the datagrams each session sends per second, about 110 Mbit/s
    /// of full packets by default; 0: none (ADR 0033).
    #[serde(default = "default_max_pps")]
    pub max_pps: u32,
}

/// Default of [`PopConfig::max_pps`].
pub const DEFAULT_MAX_PPS: u32 = 10_000;

fn default_max_pps() -> u32 {
    DEFAULT_MAX_PPS
}

impl PopConfig {
    /// The send cap of a device's session, in datagrams per second.
    pub fn max_pps_of(&self, device: &DeviceConfig) -> u32 {
        device.max_pps.unwrap_or(self.max_pps)
    }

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

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    const BASE: &str = r#"
listen = "127.0.0.1:51820"
private_key = "00"
[tun]
address = "10.77.0.1"
prefix = 24
"#;

    fn device(extra: &str) -> String {
        format!(
            "{BASE}{extra}\n[[device]]\nname = \"a\"\npublic_key = \"00\"\naddress = \"10.77.0.2\"\n[[device]]\nname = \"b\"\npublic_key = \"01\"\naddress = \"10.77.0.3\"\nmax_pps = 0\n"
        )
    }

    #[test]
    fn max_pps_defaults_to_10000_and_a_device_may_override_it() {
        let c = PopConfig::from_toml(&device("")).unwrap();
        assert_eq!(c.max_pps_of(&c.devices[0]), 10_000);
        assert_eq!(c.max_pps_of(&c.devices[1]), 0);
        let c = PopConfig::from_toml(&format!("max_pps = 500\n{}", device(""))).unwrap();
        assert_eq!(c.max_pps_of(&c.devices[0]), 500);
    }
}
