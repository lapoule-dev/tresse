#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::time::Duration;

use tresse_client::ClientConfig;
use tresse_client::config::{parse_any_prefix, parse_prefix};
use tresse_client::control::{format_metrics, format_status};
use tresse_core::PathState;
use tresse_io::{PathInfo, Stats};

const BASE: &str = r#"
private_key = "00"
pop_public_key = "00"
routes = ["0.0.0.0/1", "128.0.0.0/1"]
[tun]
address = "10.77.0.2"
prefix = 24
"#;

#[test]
fn parses_paths_and_defaults() {
    let c = ClientConfig::from_toml(&format!(
        "{BASE}[[path]]\nid = 0\ninterface = \"wlan0\"\npop = \"203.0.113.10:51820\"\n\
         [[path]]\nid = 1\npop = \"203.0.113.10:51820\"\ncarrier = 208001\nmetered = true\n"
    ))
    .unwrap();
    assert_eq!(c.paths.len(), 2);
    assert_eq!(c.paths[1].carrier, 208_001);
    assert!(!c.paths[0].metered);
    assert!(c.paths[1].metered);
    assert_eq!(c.paths[1].interface, None);
    assert_eq!(c.tun.mtu, 1380);
    assert_eq!(c.control.to_str(), Some("/run/tresse/client.sock"));
}

#[test]
fn rejects_bad_configs() {
    assert!(ClientConfig::from_toml(BASE).is_err(), "no path");
    let dup = format!(
        "{BASE}[[path]]\nid = 0\npop = \"1.2.3.4:1\"\n[[path]]\nid = 0\npop = \"1.2.3.4:1\"\n"
    );
    assert!(ClientConfig::from_toml(&dup).is_err(), "duplicate ids");
    let route = BASE.replace("0.0.0.0/1", "0.0.0.0/33") + "[[path]]\nid = 0\npop = \"1.2.3.4:1\"\n";
    assert!(ClientConfig::from_toml(&route).is_err(), "bad route");
    assert_eq!(
        parse_prefix("10.0.0.0/8"),
        Some(("10.0.0.0".parse().unwrap(), 8))
    );
    assert_eq!(
        parse_any_prefix("2001:db8::/32"),
        Some(("2001:db8::".parse().unwrap(), 32))
    );
    assert!(parse_any_prefix("::/129").is_none());
    let path = "[[path]]\nid = 0\npop = \"[2001:db8::1]:51820\"\n";
    let v6 = BASE.replace("\"0.0.0.0/1\"", "\"0.0.0.0/1\", \"::/1\"") + path;
    assert!(
        ClientConfig::from_toml(&v6).is_err(),
        "IPv6 route without address6"
    );
    let v6 = v6.replace("[tun]\n", "[tun]\naddress6 = \"fd77::2\"\n");
    let c = ClientConfig::from_toml(&v6).unwrap();
    assert_eq!(c.tun.address6, Some("fd77::2".parse().unwrap()));
    assert_eq!(c.tun.prefix6, 64);
    assert!(c.paths[0].pop.is_ipv6(), "a PoP reached over IPv6");
}

#[test]
fn parses_the_udp_relay() {
    let path = "[[path]]\nid = 0\npop = \"1.2.3.4:1\"\n";
    let c = ClientConfig::from_toml(&format!(
        "{BASE}{path}[udp]\nports = [443, 3478]\nexclude = [\"10.0.0.0/8\"]\n"
    ))
    .unwrap();
    let udp = c.udp.unwrap();
    assert!(udp.stripe, "striped by default");
    assert!(udp.fec, "interactive flows protected by default");
    let rules = udp.rules().unwrap();
    assert!(rules.matches("142.250.1.1".parse().unwrap(), 3478));
    assert!(!rules.matches("142.250.1.1".parse().unwrap(), 53));
    assert!(!rules.matches("10.1.1.1".parse().unwrap(), 443));
    let bad = format!("{BASE}{path}[udp]\ndestinations = [\"nope\"]\n");
    assert!(ClientConfig::from_toml(&bad).is_err(), "bad prefix");
    assert!(
        ClientConfig::from_toml(&format!("{BASE}{path}"))
            .unwrap()
            .udp
            .is_none()
    );
}

#[test]
fn status_lists_paths() {
    let s = Stats {
        paths: vec![PathInfo {
            path_id: 1,
            state: PathState::Active,
            srtt: Duration::from_micros(12_300),
            loss_q16: 655,
            acked: 10,
            lost: 0,
            relative_delay_us: 0,
            in_flight: 0,
            bandwidth_kbps: 0,
            stripe_window: 0,
            rttvar: Duration::from_micros(900),
            queue_delay_us: 1500,
            pacing_kbps: 4000,
            mtu: 1452,
            mtu_black_holes: 0,
            remote: Some("203.0.113.10:51820".parse().unwrap()),
        }],
        ..Stats::default()
    };
    let out = format_status(0xab, &s);
    assert!(out.contains("session 000000ab"));
    assert!(out.contains("Active"));
    assert!(out.contains("12.3"));
    assert!(out.contains("203.0.113.10:51820"));
    let m = format_metrics(0xab, &s);
    assert!(m.contains("# TYPE tresse_path_srtt_seconds gauge"));
    assert!(m.contains("tresse_path_srtt_seconds{session=\"000000ab\",path=\"1\"} 0.012300"));
    assert!(
        m.contains("tresse_path_queue_delay_seconds{session=\"000000ab\",path=\"1\"} 0.001500")
    );
    assert!(m.contains("tresse_path_state{session=\"000000ab\",path=\"1\",state=\"Active\"} 1"));
    assert!(
        m.contains("tresse_path_pacing_bits_per_second{session=\"000000ab\",path=\"1\"} 4000000")
    );
    assert!(m.contains("tresse_udp_rx_datagrams_total{session=\"000000ab\"} 0"));
}

/// The configuration shipped in the package parses once its keys are set.
#[test]
fn the_packaged_example_is_a_valid_configuration() {
    let example = include_str!("../../../packaging/client/client.toml.example");
    let cfg =
        ClientConfig::from_toml(&example.replace("<64 hex digits>", &"ab".repeat(32))).unwrap();
    assert_eq!(cfg.paths.len(), 1);
    assert!(cfg.usb.is_some() && cfg.udp.is_some());
}

const KEYS: &str = r#"
private_key = "00"
pop_public_key = "00"
"#;

#[test]
fn a_path_takes_the_top_level_pop() {
    let c = ClientConfig::from_toml(&format!(
        "{KEYS}pop = \"203.0.113.10:51820\"\n[tun]\naddress = \"10.77.0.2\"\nprefix = 24\n\
         [[path]]\nid = 0\ninterface = \"en0\"\n\
         [[path]]\nid = 1\ninterface = \"en5\"\npop = \"198.51.100.1:51820\"\n"
    ))
    .unwrap();
    assert_eq!(c.paths[0].pop.to_string(), "203.0.113.10:51820");
    assert_eq!(c.paths[1].pop.to_string(), "198.51.100.1:51820");
}

#[test]
fn a_path_without_any_pop_is_refused() {
    let e = ClientConfig::from_toml(&format!(
        "{KEYS}[tun]\naddress = \"10.77.0.2\"\nprefix = 24\n[[path]]\nid = 0\ninterface = \"en0\"\n"
    ))
    .unwrap_err();
    assert!(e.contains("no pop"), "{e}");
}

#[cfg(target_os = "macos")]
#[test]
fn macos_pools_its_interfaces_when_no_path_is_given() {
    let c = ClientConfig::from_toml(&format!(
        "{KEYS}pop = \"203.0.113.10:51820\"\n[tun]\naddress = \"10.77.0.2\"\nprefix = 24\n"
    ))
    .unwrap();
    let u = c.usb.unwrap();
    assert!(u.names.is_empty());
    assert_eq!(u.pop.unwrap().to_string(), "203.0.113.10:51820");
}
