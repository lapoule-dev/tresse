//! Which interfaces of a Mac are uplinks, from the Mac's own network
//! database (`tresse-netdb`).
//!
//! An uplink is a physical interface of a kind that carries traffic out
//! (Wi-Fi, Ethernet, a phone tethered over USB, cellular) whose network
//! service is up with an address of the PoP's family and a router of its
//! own. Bridges, VLANs, VPNs and VMs are not. Whether the PoP then answers
//! on one is the path's business: a path that never answers is dropped by
//! the daemon and tried again later.

use std::net::SocketAddr;

use tokio::process::Command;
use tresse_netdb::{Interface, Kind, Service};

use crate::links::Uplink;

/// What the menu shows an uplink as: a phone is told from an adapter by the
/// name of its service ("iPhone USB").
fn kind_name(kind: Kind, service: &str) -> &'static str {
    let s = service.to_lowercase();
    match kind {
        Kind::Wifi => "wifi",
        Kind::Cellular => "cellular",
        Kind::Ethernet if ["iphone", "ipad", "android"].iter().any(|p| s.contains(p)) => "phone",
        Kind::Ethernet => "ethernet",
        Kind::Other => "other",
    }
}

/// The uplinks among `interfaces`, given the services that are up.
fn pick(
    interfaces: &[Interface],
    services: &[Service],
    prefixes: &[String],
    exclude: &[String],
) -> Vec<Uplink> {
    let mut out = Vec::new();
    for i in interfaces {
        if i.kind == Kind::Other
            || exclude.contains(&i.name)
            || (!prefixes.is_empty() && !prefixes.iter().any(|p| i.name.starts_with(p.as_str())))
        {
            continue;
        }
        let Some(s) = services.iter().find(|s| s.interface == i.name) else {
            continue;
        };
        let label = if s.name.is_empty() {
            &i.display
        } else {
            &s.name
        };
        out.push(Uplink {
            kind: kind_name(i.kind, label).to_owned(),
            id: i.name.clone(),
            name: i.name.clone(),
            label: label.clone(),
            address: s.address.clone(),
            router: s.router.clone(),
        });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// The `ether` line of `ifconfig <name>`.
pub(crate) fn ether(ifconfig: &str) -> Option<String> {
    ifconfig
        .lines()
        .find_map(|l| l.trim().strip_prefix("ether "))
        .and_then(|r| r.split_whitespace().next())
        .map(str::to_owned)
}

/// The uplinks, sorted by name. `prefixes`, when not empty, narrows them
/// to interfaces whose name starts with one of them; `exclude` are the
/// interfaces of configured paths. Each is given its hardware address as
/// identity, which survives a change of name.
pub(crate) async fn uplinks(
    pop: SocketAddr,
    prefixes: &[String],
    exclude: &[String],
) -> Vec<Uplink> {
    let mut out = pick(
        &tresse_netdb::interfaces(),
        &tresse_netdb::services(pop.is_ipv6()),
        prefixes,
        exclude,
    );
    for u in &mut out {
        if let Ok(o) = Command::new("/sbin/ifconfig").arg(&u.name).output().await
            && let Some(mac) = ether(&String::from_utf8_lossy(&o.stdout))
        {
            u.id = mac;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use tresse_netdb::{Interface, Kind, Service};

    use super::{ether, kind_name, pick};

    fn iface(name: &str, kind: Kind, display: &str) -> Interface {
        Interface {
            name: name.into(),
            kind,
            display: display.into(),
        }
    }

    fn up(interface: &str, name: &str) -> Service {
        Service {
            interface: interface.into(),
            name: name.into(),
            address: "192.168.1.5".into(),
            router: "192.168.1.1".into(),
        }
    }

    #[test]
    fn the_hardware_address_is_read() {
        assert_eq!(
            ether("en5:\n\tether 6a:11:22:33:44:55\n\tinet 1.2.3.4 netmask 0xff\n").as_deref(),
            Some("6a:11:22:33:44:55")
        );
        assert_eq!(ether("utun1:\n\tinet 10.0.0.1\n"), None);
    }

    #[test]
    fn a_tethered_phone_is_told_from_an_adapter() {
        assert_eq!(kind_name(Kind::Ethernet, "iPhone USB"), "phone");
        assert_eq!(kind_name(Kind::Ethernet, "USB 10/100/1000 LAN"), "ethernet");
        assert_eq!(kind_name(Kind::Wifi, "Wi-Fi"), "wifi");
    }

    #[test]
    fn only_physical_links_with_a_service_up_are_uplinks() {
        let ifs = [
            iface("en0", Kind::Wifi, "Wi-Fi"),
            iface("en1", Kind::Ethernet, "Thunderbolt 1"),
            iface("en5", Kind::Ethernet, "iPhone USB"),
            iface("bridge0", Kind::Other, "Thunderbolt Bridge"),
        ];
        // en1 has no service up, bridge0 is not a physical link.
        let svc = [
            up("en0", "Wi-Fi"),
            up("en5", "iPhone USB"),
            up("bridge0", "Bridge"),
        ];
        let got = pick(&ifs, &svc, &[], &[]);
        let names: Vec<_> = got
            .iter()
            .map(|u| (u.name.as_str(), u.kind.as_str()))
            .collect();
        assert_eq!(names, [("en0", "wifi"), ("en5", "phone")]);
        // A configured path's interface is left to it.
        let got = pick(&ifs, &svc, &[], &["en0".to_owned()]);
        assert_eq!(got.len(), 1);
    }
}
