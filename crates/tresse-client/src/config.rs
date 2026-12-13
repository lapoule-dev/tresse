//! Client configuration (TOML).
//!
//! ```toml
//! private_key = "<64 hex digits>"
//! pop_public_key = "<64 hex digits>"
//! crypto = "wireguard"                 # or "null"
//! control = "/run/tresse/client.sock"
//! routes = ["0.0.0.0/1", "128.0.0.0/1"]
//!
//! [tun]
//! name = "tresse0"
//! address = "10.77.0.2"
//! prefix = 24
//! mtu = 1380
//!
//! [[path]]
//! id = 0
//! interface = "wlan0"
//! pop = "203.0.113.10:51820"
//! carrier = 0                          # MCC*1000+MNC of a cellular path
//! ```

use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;

use serde::Deserialize;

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
    #[serde(default = "default_mtu")]
    pub mtu: u16,
}

fn default_mtu() -> u16 {
    1380
}

fn default_control() -> PathBuf {
    PathBuf::from("/run/tresse/client.sock")
}

/// One path: an interface and the PoP address reached through it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct PathConfig {
    pub id: u8,
    /// Interface to bind to; absent follows the routing table.
    pub interface: Option<String>,
    pub pop: SocketAddr,
    /// Mobile network (MCC × 1000 + MNC), 0 if not cellular or unknown.
    #[serde(default)]
    pub carrier: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ClientConfig {
    pub private_key: String,
    pub pop_public_key: String,
    #[serde(default)]
    pub crypto: CryptoChoice,
    #[serde(default = "default_control")]
    pub control: PathBuf,
    /// IPv4 prefixes routed into the tunnel.
    #[serde(default)]
    pub routes: Vec<String>,
    pub tun: TunConfig,
    #[serde(rename = "path")]
    pub paths: Vec<PathConfig>,
}

impl ClientConfig {
    pub fn from_toml(s: &str) -> Result<Self, String> {
        let c: Self = toml::from_str(s).map_err(|e| e.to_string())?;
        if c.paths.is_empty() {
            return Err("at least one [[path]] is needed".into());
        }
        let mut ids: Vec<u8> = c.paths.iter().map(|p| p.id).collect();
        ids.sort_unstable();
        ids.dedup();
        if ids.len() != c.paths.len() {
            return Err("path ids must be distinct".into());
        }
        for r in &c.routes {
            parse_prefix(r).ok_or_else(|| format!("route {r}: expected a.b.c.d/len"))?;
        }
        Ok(c)
    }
}

/// Parse `a.b.c.d/len`.
pub fn parse_prefix(s: &str) -> Option<(Ipv4Addr, u8)> {
    let (a, l) = s.split_once('/')?;
    let len: u8 = l.parse().ok()?;
    (len <= 32).then_some(())?;
    Some((a.parse().ok()?, len))
}
