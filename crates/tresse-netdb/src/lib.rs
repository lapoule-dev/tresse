//! What the operating system knows of its network interfaces.
//!
//! On macOS the network database (SystemConfiguration) gives, for each
//! interface, its kind and the name of its network service ("Wi-Fi",
//! "iPhone USB"), and for each service that is up its address and router.
//! Other systems have nothing here: the Linux client reads sysfs.

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::{interfaces, services};

/// What an interface is, as far as an uplink is concerned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Wifi,
    Ethernet,
    Cellular,
    /// A bridge, a VLAN, a VPN, a tunnel: never an uplink.
    Other,
}

/// A network interface of the machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Interface {
    /// BSD name: `en0`.
    pub name: String,
    pub kind: Kind,
    /// The system's name for the interface: "Wi-Fi", "iPhone USB".
    pub display: String,
}

/// A network service that is up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Service {
    /// The interface it runs on.
    pub interface: String,
    /// The name the user knows it by.
    pub name: String,
    pub address: String,
    pub router: String,
}
