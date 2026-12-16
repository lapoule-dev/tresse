//! The uplinks the user switched off, remembered by identity.
//!
//! An interface's name is not stable (`en5` may be `en6` the next time a
//! phone is plugged in), its hardware address is: a link switched off stays
//! off when it comes back, and after a restart of the daemon. The state is a
//! small file, one `identity<TAB>last name` line per link.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Instant;

#[derive(Default)]
pub(crate) struct Switches {
    /// Uplinks seen by the last scan: name to identity.
    pub seen: BTreeMap<String, String>,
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
        let id = self.seen.get(name).cloned().or_else(|| {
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
        for (name, id) in &self.seen {
            if let Some(n) = self.off.get_mut(id)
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

    /// `name on|off path|-` per link: those seen, those pooled, and the
    /// switched-off ones that are not plugged in.
    pub(crate) fn list(&self, pooled: &BTreeMap<String, u8>) -> String {
        let mut names: BTreeMap<&str, bool> = BTreeMap::new();
        for (name, id) in &self.seen {
            names.insert(name, self.is_off(id));
        }
        for name in pooled.keys() {
            names.entry(name).or_insert(false);
        }
        for name in self.off.values() {
            names.entry(name).or_insert(true);
        }
        let mut out = String::new();
        for (name, off) in names {
            let state = if off { "off" } else { "on" };
            let path = pooled
                .get(name)
                .map_or_else(|| "-".to_owned(), u8::to_string);
            out.push_str(&format!("{name} {state} {path}\n"));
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

    use super::Switches;

    fn file(tag: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("tresse-links-{tag}-{}", std::process::id()))
    }

    #[test]
    fn a_switched_off_link_stays_off_under_another_name_and_after_a_restart() {
        let f = file("restart");
        let _ = std::fs::remove_file(&f);
        let mut s = Switches::load(f.clone());
        s.seen.insert("en5".into(), "aa:bb:cc".into());
        assert!(s.set("en5", false));
        assert!(s.is_off("aa:bb:cc"));

        // The phone comes back as en6 after a restart of the daemon.
        let mut s = Switches::load(f.clone());
        s.seen.insert("en6".into(), "aa:bb:cc".into());
        assert!(s.is_off("aa:bb:cc"));
        s.rename_off();
        let listed = s.list(&BTreeMap::new());
        assert_eq!(listed, "en6 off -\n");

        assert!(s.set("en6", true));
        assert!(!Switches::load(f.clone()).is_off("aa:bb:cc"));
        let _ = std::fs::remove_file(&f);
    }

    #[test]
    fn an_unplugged_switched_off_link_is_still_listed() {
        let f = file("ghost");
        let _ = std::fs::remove_file(&f);
        let mut s = Switches::load(f.clone());
        s.seen.insert("en5".into(), "aa".into());
        s.set("en5", false);
        s.seen.clear();
        assert_eq!(s.list(&BTreeMap::new()), "en5 off -\n");
        assert!(s.set("en5", true));
        assert_eq!(s.list(&BTreeMap::new()), "");
        let _ = std::fs::remove_file(&f);
    }

    #[test]
    fn an_unknown_link_cannot_be_switched() {
        assert!(!Switches::default().set("en9", false));
    }
}
