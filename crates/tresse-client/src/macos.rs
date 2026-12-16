//! Which interfaces of a Mac are uplinks (macOS only).
//!
//! An uplink is a physical interface (Wi-Fi, Ethernet, a phone tethered over
//! USB-C, a Thunderbolt or USB adapter) that can carry traffic to the PoP:
//! it has an address of the PoP's family and a default route of its own,
//! with a gateway. Virtual interfaces (`utun`, `bridge`, `awdl`, `llw`, VMs)
//! and links that only reach their own segment are not. Whether the PoP then
//! answers on one is the path's business: a path that never answers is
//! dropped by the daemon and tried again later.

use std::collections::BTreeSet;
use std::net::SocketAddr;

use tokio::process::Command;

/// Devices macOS lists as hardware ports, minus its bridges.
async fn physical() -> BTreeSet<String> {
    let Ok(o) = Command::new("/usr/sbin/networksetup")
        .arg("-listallhardwareports")
        .output()
        .await
    else {
        return BTreeSet::new();
    };
    hardware_devices(&String::from_utf8_lossy(&o.stdout))
}

/// The `Device:` lines of `networksetup -listallhardwareports`.
pub(crate) fn hardware_devices(listing: &str) -> BTreeSet<String> {
    listing
        .lines()
        .filter_map(|l| l.trim().strip_prefix("Device:"))
        .map(|d| d.trim().to_owned())
        .filter(|d| !d.is_empty() && !d.starts_with("bridge"))
        .collect()
}

/// An active link with an address of the right family: IPv4 not link-local
/// (169.254/16 is what a link without DHCP gets), or IPv6 global (not
/// `fe80::`, not unique-local-less loopback).
pub(crate) fn has_address(ifconfig: &str, v6: bool) -> bool {
    if ifconfig.contains("status: inactive") {
        return false;
    }
    ifconfig.lines().any(|l| {
        let l = l.trim();
        if v6 {
            l.strip_prefix("inet6 ")
                .and_then(|r| r.split_whitespace().next())
                .is_some_and(|a| !a.starts_with("fe80") && a != "::1")
        } else {
            l.strip_prefix("inet ")
                .and_then(|r| r.split_whitespace().next())
                .is_some_and(|a| !a.starts_with("169.254."))
        }
    })
}

/// The `ether` line of `ifconfig <name>`.
pub(crate) fn ether(ifconfig: &str) -> Option<String> {
    ifconfig
        .lines()
        .find_map(|l| l.trim().strip_prefix("ether "))
        .and_then(|r| r.split_whitespace().next())
        .map(str::to_owned)
}

/// Whether the interface has a default route of its own, with a gateway.
async fn has_default_route(name: &str, v6: bool) -> bool {
    let mut args = vec!["-n", "get"];
    if v6 {
        args.push("-inet6");
    }
    args.extend(["default", "-ifscope", name]);
    Command::new("/sbin/route")
        .args(&args)
        .output()
        .await
        .is_ok_and(|o| {
            o.status.success() && String::from_utf8_lossy(&o.stdout).contains("gateway:")
        })
}

/// The uplinks, sorted by name. `prefixes`, when not empty, narrows them
/// to interfaces whose name starts with one of them; `exclude` are the
/// interfaces of configured paths.
pub(crate) async fn uplinks(
    pop: SocketAddr,
    prefixes: &[String],
    exclude: &[String],
) -> Vec<(String, String)> {
    let v6 = pop.is_ipv6();
    let mut out = Vec::new();
    for name in physical().await {
        if exclude.contains(&name)
            || (!prefixes.is_empty() && !prefixes.iter().any(|p| name.starts_with(p.as_str())))
        {
            continue;
        }
        let Ok(o) = Command::new("/sbin/ifconfig").arg(&name).output().await else {
            continue;
        };
        let text = String::from_utf8_lossy(&o.stdout);
        if has_address(&text, v6) && has_default_route(&name, v6).await {
            // The hardware address names the link when its name changes.
            let id = ether(&text).unwrap_or_else(|| name.clone());
            out.push((name, id));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{ether, hardware_devices, has_address};

    #[test]
    fn the_hardware_address_is_read() {
        assert_eq!(
            ether("en5:\n\tether 6a:11:22:33:44:55\n\tinet 1.2.3.4 netmask 0xff\n").as_deref(),
            Some("6a:11:22:33:44:55")
        );
        assert_eq!(ether("utun1:\n\tinet 10.0.0.1\n"), None);
    }

    #[test]
    fn only_physical_non_bridge_devices_are_listed() {
        let listing = "Hardware Port: Wi-Fi\nDevice: en0\nEthernet Address: aa\n\n\
            Hardware Port: Thunderbolt Bridge\nDevice: bridge0\n\n\
            Hardware Port: iPhone USB\nDevice: en5\n";
        let d = hardware_devices(listing);
        assert_eq!(d.into_iter().collect::<Vec<_>>(), ["en0", "en5"]);
    }

    #[test]
    fn the_address_must_be_of_the_pops_family_and_the_link_active() {
        let v4 = "en5:\n\tinet 172.20.10.2 netmask 0xfffffff0\n\tstatus: active\n";
        let ll = "en5:\n\tinet 169.254.9.9 netmask 0xffff0000\n\tstatus: active\n";
        let v6 = "en0:\n\tinet6 fe80::1%en0 prefixlen 64\n\tinet6 2001:db8::2 prefixlen 64\n\tstatus: active\n";
        let v6ll = "en0:\n\tinet6 fe80::1%en0 prefixlen 64\n\tstatus: active\n";
        assert!(has_address(v4, false) && !has_address(v4, true));
        assert!(!has_address(ll, false));
        assert!(has_address(v6, true) && !has_address(v6, false));
        assert!(!has_address(v6ll, true));
        assert!(!has_address(
            "en1:\n\tinet 10.0.0.2 netmask 0xff000000\n\tstatus: inactive\n",
            false
        ));
    }
}
