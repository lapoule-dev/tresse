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
//! ```

use std::net::{Ipv4Addr, SocketAddr};

use serde::Deserialize;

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
    #[serde(default = "default_mtu")]
    pub mtu: u16,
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
}

impl PopConfig {
    pub fn from_toml(s: &str) -> Result<Self, String> {
        toml::from_str(s).map_err(|e| e.to_string())
    }
}
