//! The uplinks the user switched off, remembered by identity.
//!
//! An interface's name is not stable (`en5` may be `en6` the next time a
//! phone is plugged in), its hardware address is: a link switched off stays
//! off when it comes back, and after a restart of the daemon. The state is a
//! small file, one `identity<TAB>last name` line per link.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Instant;

/// One uplink as the last scan saw it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Uplink {
    /// Interface name, `en0`.
    pub name: String,
    /// Stable identity (hardware address), kept when the name changes.
    pub id: String,
    /// `wifi`, `ethernet`, `phone`, `cellular` or `usb`.
    pub kind: String,
    /// What the system calls the network service: "Wi-Fi", "iPhone USB".
    pub label: String,
    pub address: String,
    pub router: String,
}

/// What a pooled path measures.
pub(crate) struct Live {
    pub state: String,
    pub rtt_ms: f64,
    pub loss_pct: u32,
    pub kbps: u32,
}

#[derive(Default)]
pub(crate) struct Switches {
    /// Uplinks seen by the last scan, by name.
    pub seen: BTreeMap<String, Uplink>,
    /// Links switched off: identity to the name they had last.
    off: BTreeMap<String, String>,
    /// Identities whose path never answered, and when to try them again.
    pub retry: BTreeMap<String, Instant>,
    file: Option<PathBuf>,
}

impl Switches {
    /// The switches stored in `file`, if there are any.
    pub(crate) fn load(file: PathBuf) -> Self {
        let off = std::fs::read_to_string(&file)
            .unwrap_or_default()
            .lines()
            .filter_map(|l| l.split_once('\t'))
            .map(|(id, name)| (id.to_owned(), name.to_owned()))
            .collect();
        Self {
            off,
            file: Some(file),
            ..Self::default()
        }
    }

    pub(crate) fn is_off(&self, id: &str) -> bool {
        self.off.contains_key(id)
    }

    /// Switch the link currently called `name` on or off; false if no link
    /// of that name is known.
    pub(crate) fn set(&mut self, name: &str, on: bool) -> bool {
        let id = self.seen.get(name).map(|u| u.id.clone()).or_else(|| {
            self.off
                .iter()
                .find(|(_, n)| n.as_str() == name)
                .map(|(id, _)| id.clone())
        });
        let Some(id) = id else {
            return false;
        };
        if on {
            self.off.remove(&id);
        } else {
            self.off.insert(id, name.to_owned());
        }
        self.save();
        true
    }

    /// Keep the name a switched-off link has now.
    pub(crate) fn rename_off(&mut self) {
        let mut changed = false;
        for (name, u) in &self.seen {
            if let Some(n) = self.off.get_mut(&u.id)
                && n != name
            {
                *n = name.clone();
                changed = true;
            }
        }
        if changed {
            self.save();
        }
    }

    /// One line per link, fields separated by tabs: name, kind, label,
    /// address, router, `on`|`off`, path id or `-`, then what the path
    /// measures (state, round trip in ms, loss in %, rate in kbit/s) and a
    /// note (`unplugged`, `retrying`). Those seen, those pooled, and the
    /// switched-off ones that are not plugged in.
    pub(crate) fn list(
        &self,
        pooled: &BTreeMap<String, u8>,
        live: &dyn Fn(u8) -> Option<Live>,
    ) -> String {
        let mut rows: BTreeMap<String, Uplink> = self.seen.clone();
        for name in pooled.keys() {
            rows.entry(name.clone()).or_insert_with(|| Uplink {
                name: name.clone(),
                label: name.clone(),
                kind: "usb".into(),
                ..Uplink::default()
            });
        }
        let mut unplugged = Vec::new();
        for name in self.off.values() {
            if !rows.contains_key(name) {
                unplugged.push(name.clone());
                rows.insert(
                    name.clone(),
                    Uplink {
                        name: name.clone(),
                        id: String::new(),
                        label: name.clone(),
                        kind: "unknown".into(),
                        ..Uplink::default()
                    },
                );
            }
        }
        let mut out = String::new();
        for (name, u) in rows {
            let off = self.is_off(&u.id) || unplugged.contains(&name);
            let path = pooled.get(&name).copied();
            let l = path.and_then(live);
            let note = if unplugged.contains(&name) {
                "unplugged"
            } else if self.retry.contains_key(&u.id) {
                "retrying"
            } else {
                ""
            };
            out.push_str(&format!(
                "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\n",
                name,
                u.kind,
                u.label,
                u.address,
                u.router,
                if off { "off" } else { "on" },
                path.map_or_else(|| "-".to_owned(), |p| p.to_string()),
                l.as_ref().map_or("-", |l| l.state.as_str()),
                l.as_ref().map_or(0.0, |l| l.rtt_ms),
                l.as_ref().map_or(0, |l| l.loss_pct),
                l.as_ref().map_or(0, |l| l.kbps),
                note
            ));
        }
        out
    }

    fn save(&self) {
        let Some(file) = &self.file else {
            return;
        };
        if let Some(dir) = file.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let body: String = self
            .off
            .iter()
            .map(|(id, name)| format!("{id}\t{name}\n"))
            .collect();
        if let Err(e) = std::fs::write(file, body) {
            tracing::warn!(file = %file.display(), error = %e, "cannot store the switched-off links");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::{Switches, Uplink};

    fn up(name: &str, id: &str) -> Uplink {
        Uplink {
            name: name.into(),
            id: id.into(),
            kind: "phone".into(),
            label: "iPhone USB".into(),
            ..Uplink::default()
        }
    }

    fn none(_: u8) -> Option<super::Live> {
        None
    }

    fn file(tag: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("tresse-links-{tag}-{}", std::process::id()))
    }

    #[test]
    fn a_switched_off_link_stays_off_under_another_name_and_after_a_restart() {
        let f = file("restart");
        let _ = std::fs::remove_file(&f);
        let mut s = Switches::load(f.clone());
        s.seen.insert("en5".into(), up("en5", "aa:bb:cc"));
        assert!(s.set("en5", false));
        assert!(s.is_off("aa:bb:cc"));

        // The phone comes back as en6 after a restart of the daemon.
        let mut s = Switches::load(f.clone());
        s.seen.insert("en6".into(), up("en6", "aa:bb:cc"));
        assert!(s.is_off("aa:bb:cc"));
        s.rename_off();
        let listed = s.list(&BTreeMap::new(), &none);
        assert!(
            listed.starts_with("en6\tphone\tiPhone USB\t\t\toff\t-"),
            "{listed}"
        );

        assert!(s.set("en6", true));
        assert!(!Switches::load(f.clone()).is_off("aa:bb:cc"));
        let _ = std::fs::remove_file(&f);
    }

    #[test]
    fn an_unplugged_switched_off_link_is_still_listed() {
        let f = file("ghost");
        let _ = std::fs::remove_file(&f);
        let mut s = Switches::load(f.clone());
        s.seen.insert("en5".into(), up("en5", "aa"));
        s.set("en5", false);
        s.seen.clear();
        assert!(
            s.list(&BTreeMap::new(), &none)
                .contains("en5\tunknown\ten5\t\t\toff\t-\t-\t0\t0\t0\tunplugged")
        );
        assert!(s.set("en5", true));
        assert_eq!(s.list(&BTreeMap::new(), &none), "");
        let _ = std::fs::remove_file(&f);
    }

    #[test]
    fn an_unknown_link_cannot_be_switched() {
        assert!(!Switches::default().set("en9", false));
    }
}
