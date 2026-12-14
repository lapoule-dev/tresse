#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use tresse_client::ClientConfig;
use tresse_client::usb::{IdPool, Rule, TETHER_DRIVERS, scan};

/// A fake `/sys/class/net` in a fresh directory.
fn fake_sys(tag: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("tresse-usb-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(root.join("drivers")).unwrap();
    fs::create_dir_all(root.join("net")).unwrap();
    root
}

fn iface(root: &Path, name: &str, driver: Option<&str>, state: &str) {
    let dir = root.join("net").join(name);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("operstate"), format!("{state}\n")).unwrap();
    if let Some(d) = driver {
        let target = root.join("drivers").join(d);
        fs::create_dir_all(&target).unwrap();
        fs::create_dir_all(dir.join("device")).unwrap();
        symlink(&target, dir.join("device").join("driver")).unwrap();
    }
}

fn default_rule() -> Rule {
    Rule {
        drivers: TETHER_DRIVERS.iter().map(|s| (*s).to_owned()).collect(),
        name_prefixes: Vec::new(),
        exclude: Vec::new(),
    }
}

#[test]
fn finds_tethered_phones_only() {
    let root = fake_sys("find");
    iface(&root, "eth0", Some("virtio_net"), "up");
    iface(&root, "wlan0", Some("iwlwifi"), "up");
    iface(&root, "lo", None, "unknown");
    iface(&root, "enx0a1b2c3d4e5f", Some("cdc_ncm"), "up"); // Android
    iface(&root, "usb0", Some("rndis_host"), "up"); // older Android
    iface(&root, "eth1", Some("ipheth"), "unknown"); // iPhone
    iface(&root, "usb1", Some("rndis_host"), "down"); // unplugged cable
    let found = scan(&root.join("net"), &default_rule());
    assert_eq!(found, ["enx0a1b2c3d4e5f", "eth1", "usb0"]);

    // Configured interfaces are excluded; name prefixes add others.
    let rule = Rule {
        name_prefixes: vec!["wlan".into()],
        exclude: vec!["usb0".into()],
        ..default_rule()
    };
    assert_eq!(
        scan(&root.join("net"), &rule),
        ["enx0a1b2c3d4e5f", "eth1", "wlan0"]
    );
    assert!(scan(&root.join("missing"), &rule).is_empty());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn ids_skip_configured_and_live_paths_and_are_not_reused_soon() {
    let mut ids = IdPool::new(vec![0, 1]);
    assert_eq!(ids.take(&[]), Some(2));
    assert_eq!(ids.take(&[2]), Some(3));
    // 2 is free again, but the next id is fresh.
    assert_eq!(ids.take(&[3]), Some(4));
    let mut full = IdPool::new((0..=u8::MAX).collect());
    assert_eq!(full.take(&[]), None);
    // Wraps past 255, skipping reserved ids.
    let mut w = IdPool::new(vec![0, 254]);
    assert_eq!(w.take(&[]), Some(255));
    assert_eq!(w.take(&[]), Some(1));
}

const BASE: &str = r#"
private_key = "00"
pop_public_key = "00"
[tun]
address = "10.77.0.2"
prefix = 24
"#;

#[test]
fn usb_section() {
    // Only phones: allowed, with an explicit PoP.
    let c =
        ClientConfig::from_toml(&format!("{BASE}[usb]\npop = \"203.0.113.10:51820\"\n")).unwrap();
    let u = c.usb.unwrap();
    assert_eq!(u.drivers.len(), 4);
    assert_eq!((u.scan_ms, u.max_paths), (1000, 4));
    assert!(
        ClientConfig::from_toml(&format!("{BASE}[usb]\n")).is_err(),
        "no PoP at all"
    );
    // The PoP defaults to the first path's.
    let c = ClientConfig::from_toml(&format!(
        "{BASE}[[path]]\nid = 0\npop = \"198.51.100.1:51820\"\n[usb]\nnames = [\"vb\"]\n"
    ))
    .unwrap();
    assert_eq!(
        c.usb.as_ref().unwrap().pop(&c.paths),
        Some("198.51.100.1:51820".parse().unwrap())
    );
    assert!(
        ClientConfig::from_toml(&format!(
            "{BASE}[usb]\npop = \"1.2.3.4:1\"\nmax_paths = 0\n"
        ))
        .is_err()
    );
    assert!(
        ClientConfig::from_toml(&format!("{BASE}[usb]\npop = \"1.2.3.4:1\"\nbogus = 1\n")).is_err()
    );
}
