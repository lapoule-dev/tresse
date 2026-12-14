//! What the device proxies, and where the PoP may connect.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::str::FromStr;

/// An address prefix, `10.0.0.0/8` or `2001:db8::/32`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cidr {
    pub addr: IpAddr,
    pub len: u8,
}

impl Cidr {
    pub fn contains(&self, ip: IpAddr) -> bool {
        let ip = match ip {
            IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(ip, IpAddr::V4),
            v4 => v4,
        };
        match (self.addr, ip) {
            (IpAddr::V4(net), IpAddr::V4(ip)) => {
                let len = u32::from(self.len.min(32));
                let mask = u32::MAX.checked_shl(32 - len).unwrap_or(0);
                u32::from(net) & mask == u32::from(ip) & mask
            }
            (IpAddr::V6(net), IpAddr::V6(ip)) => {
                let len = u32::from(self.len.min(128));
                let mask = u128::MAX.checked_shl(128 - len).unwrap_or(0);
                u128::from(net) & mask == u128::from(ip) & mask
            }
            _ => false,
        }
    }
}

impl FromStr for Cidr {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        let (a, l) = s.split_once('/').unwrap_or((s, ""));
        let addr: IpAddr = a.parse().map_err(|_| format!("bad address in {s}"))?;
        let max = if addr.is_ipv4() { 32 } else { 128 };
        let len = if l.is_empty() {
            max
        } else {
            l.parse().map_err(|_| format!("bad prefix length in {s}"))?
        };
        if len > max {
            return Err(format!("prefix too long in {s}"));
        }
        Ok(Self { addr, len })
    }
}

/// Which TCP connections the device proxies: opt-in (BRIEF section 4c).
/// A connection is proxied if its port is listed (or the list is empty)
/// and its destination is in a listed prefix (or the list is empty), and
/// it is not excluded.
#[derive(Debug, Clone, Default)]
pub struct ProxyRules {
    pub ports: Vec<u16>,
    pub destinations: Vec<Cidr>,
    pub exclude: Vec<Cidr>,
}

impl ProxyRules {
    pub fn matches(&self, ip: IpAddr, port: u16) -> bool {
        (self.ports.is_empty() || self.ports.contains(&port))
            && (self.destinations.is_empty() || self.destinations.iter().any(|c| c.contains(ip)))
            && !self.exclude.iter().any(|c| c.contains(ip))
    }
}

/// Where the PoP refuses to connect on a device's behalf: its own host, its
/// private networks and the cloud metadata service must not become
/// reachable through it.
#[derive(Debug, Clone)]
pub struct EgressPolicy {
    pub deny: Vec<Cidr>,
    /// Exceptions to `deny` (an operator's own service, say).
    pub allow: Vec<Cidr>,
    /// Ports refused whatever the address (SMTP by default: no open relay).
    pub deny_ports: Vec<u16>,
}

fn cidr(a: IpAddr, len: u8) -> Cidr {
    Cidr { addr: a, len }
}

impl Default for EgressPolicy {
    fn default() -> Self {
        let v4 = |a, b, c, d, len| cidr(IpAddr::V4(Ipv4Addr::new(a, b, c, d)), len);
        let v6 = |s: &str, len| cidr(IpAddr::V6(s.parse().unwrap_or(Ipv6Addr::UNSPECIFIED)), len);
        Self {
            deny: vec![
                v4(0, 0, 0, 0, 8),      // "this network"
                v4(10, 0, 0, 0, 8),     // private
                v4(100, 64, 0, 0, 10),  // shared address space (CGNAT)
                v4(127, 0, 0, 0, 8),    // loopback
                v4(169, 254, 0, 0, 16), // link-local, cloud metadata
                v4(172, 16, 0, 0, 12),  // private
                v4(192, 0, 0, 0, 24),   // IETF protocol assignments
                v4(192, 168, 0, 0, 16), // private
                v4(198, 18, 0, 0, 15),  // benchmarking
                v4(224, 0, 0, 0, 4),    // multicast
                v4(240, 0, 0, 0, 4),    // reserved, broadcast
                v6("::", 128),          // unspecified
                v6("::1", 128),         // loopback
                v6("64:ff9b:1::", 48),  // local-use NAT64
                v6("fc00::", 7),        // unique local
                v6("fe80::", 10),       // link-local
                v6("ff00::", 8),        // multicast
            ],
            allow: Vec::new(),
            deny_ports: vec![25],
        }
    }
}

impl EgressPolicy {
    pub fn permits(&self, ip: IpAddr, port: u16) -> bool {
        if port == 0 || self.deny_ports.contains(&port) {
            return false;
        }
        self.allow.iter().any(|c| c.contains(ip)) || !self.deny.iter().any(|c| c.contains(ip))
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn prefixes() {
        let c: Cidr = "10.1.0.0/16".parse().unwrap();
        assert!(c.contains(ip("10.1.2.3")));
        assert!(!c.contains(ip("10.2.0.1")));
        assert!(c.contains(ip("::ffff:10.1.9.9")), "mapped IPv4");
        let all: Cidr = "0.0.0.0/0".parse().unwrap();
        assert!(all.contains(ip("8.8.8.8")));
        let v6: Cidr = "2001:db8::/32".parse().unwrap();
        assert!(v6.contains(ip("2001:db8::1")) && !v6.contains(ip("2001:db9::1")));
        assert!("10.0.0.0/33".parse::<Cidr>().is_err());
        assert_eq!("1.2.3.4".parse::<Cidr>().unwrap().len, 32);
    }

    #[test]
    fn pop_refuses_its_own_networks() {
        let p = EgressPolicy::default();
        for bad in [
            "127.0.0.1",
            "10.0.0.5",
            "169.254.169.254",
            "192.168.1.1",
            "172.20.0.1",
            "100.64.0.1",
            "::1",
            "fd00::1",
            "fe80::1",
            "::ffff:127.0.0.1",
            "0.0.0.0",
        ] {
            assert!(!p.permits(ip(bad), 443), "{bad} must be refused");
        }
        assert!(p.permits(ip("93.184.216.34"), 443));
        assert!(p.permits(ip("2606:4700::1111"), 443));
        assert!(!p.permits(ip("93.184.216.34"), 25), "no open SMTP relay");
        assert!(!p.permits(ip("93.184.216.34"), 0));
        let mut q = EgressPolicy::default();
        q.allow.push("10.9.0.0/24".parse().unwrap());
        assert!(q.permits(ip("10.9.0.7"), 80) && !q.permits(ip("10.8.0.7"), 80));
    }

    #[test]
    fn device_rules_are_opt_in() {
        let r = ProxyRules {
            ports: vec![80, 443],
            destinations: vec![],
            exclude: vec!["192.168.0.0/16".parse().unwrap()],
        };
        assert!(r.matches(ip("1.1.1.1"), 443));
        assert!(!r.matches(ip("1.1.1.1"), 22));
        assert!(!r.matches(ip("192.168.1.1"), 443));
    }
}
