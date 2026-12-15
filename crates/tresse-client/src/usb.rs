//! Detection of tethered phones (roadmap PR 10).
//!
//! A phone sharing its connection over USB shows up as a network interface
//! driven by one of a few USB class drivers: `rndis_host` (Android),
//! `cdc_ncm` / `cdc_ether` (Android, recent phones), `ipheth` (iPhone).
//! The scan reads `/sys/class/net`: an interface qualifies when it is up
//! and its driver is in the list, or its name starts with one of the
//! configured prefixes. Whether it has an IPv4 address is checked by the
//! caller, once DHCP is done.

use std::fs;
use std::path::Path;

/// Default drivers of USB tethering.
pub const TETHER_DRIVERS: [&str; 4] = ["rndis_host", "cdc_ncm", "cdc_ether", "ipheth"];

/// What makes an interface a pooled path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rule {
    pub drivers: Vec<String>,
    /// Interface name prefixes accepted whatever their driver.
    pub name_prefixes: Vec<String>,
    /// Interfaces never pooled (those of `[[path]]`).
    pub exclude: Vec<String>,
}

/// Interfaces under `root` (normally `/sys/class/net`) that `rule`
/// accepts, sorted by name.
pub fn scan(root: &Path, rule: &Rule) -> Vec<String> {
    let Ok(entries) = fs::read_dir(root) else {
        return Vec::new();
    };
    let mut found: Vec<String> = entries
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|name| !rule.exclude.iter().any(|x| x == name))
        .filter(|name| is_up(&root.join(name)))
        .filter(|name| {
            rule.name_prefixes
                .iter()
                .any(|p| name.starts_with(p.as_str()))
                || driver(&root.join(name)).is_some_and(|d| rule.drivers.contains(&d))
        })
        .collect();
    found.sort();
    found
}

/// Operational state "up", or "unknown" as some USB drivers report.
fn is_up(dir: &Path) -> bool {
    fs::read_to_string(dir.join("operstate")).is_ok_and(|s| matches!(s.trim(), "up" | "unknown"))
}

/// Name of the kernel driver behind an interface, if it has a device.
fn driver(dir: &Path) -> Option<String> {
    let target = fs::read_link(dir.join("device").join("driver")).ok()?;
    Some(target.file_name()?.to_str()?.to_owned())
}

/// Allocates path ids for pooled interfaces, in turn over all 256. An id
/// comes back after the others; by then it is retired on both ends and
/// used under a new generation of header key (ADR 0015). One not retired
/// yet is refused by the session and the next is tried.
#[derive(Debug, Clone)]
pub struct IdPool {
    reserved: Vec<u8>,
    next: u8,
}

impl IdPool {
    /// `reserved`: ids of configured paths.
    pub fn new(reserved: Vec<u8>) -> Self {
        let next = reserved.iter().max().map_or(0, |m| m.wrapping_add(1));
        Self { reserved, next }
    }

    /// Next id, skipping reserved ids and those in `in_use`.
    pub fn take(&mut self, in_use: &[u8]) -> Option<u8> {
        for _ in 0..=u8::MAX {
            let id = self.next;
            self.next = self.next.wrapping_add(1);
            if !self.reserved.contains(&id) && !in_use.contains(&id) {
                return Some(id);
            }
        }
        None
    }
}
