//! Flow pinning for bulk traffic: a flow stays on one path, and may move
//! only between flowlets or when its path becomes unusable (BRIEF section 4).

use crate::time::Instant;

#[derive(Debug, Clone, Copy, Default)]
struct Entry {
    label: u16,
    path_id: u8,
    last: Instant,
    used: bool,
}

/// Fixed table of `F` flows, direct-mapped by flow label with one probe; the
/// least recently used of the two candidate slots is replaced.
#[derive(Debug, Clone)]
pub struct FlowTable<const F: usize = 256> {
    slots: [Entry; F],
}

impl<const F: usize> Default for FlowTable<F> {
    fn default() -> Self {
        Self {
            slots: [Entry::default(); F],
        }
    }
}

impl<const F: usize> FlowTable<F> {
    fn candidates(label: u16) -> [usize; 2] {
        let n = F.max(1);
        let a = usize::from(label) % n;
        [a, (a + 1) % n]
    }

    /// Path the flow is pinned to, and when it last sent.
    pub fn get(&self, label: u16) -> Option<(u8, Instant)> {
        Self::candidates(label)
            .iter()
            .filter_map(|&i| self.slots.get(i))
            .find(|e| e.used && e.label == label)
            .map(|e| (e.path_id, e.last))
    }

    /// Pin `label` to `path_id` as of `now`.
    pub fn pin(&mut self, label: u16, path_id: u8, now: Instant) {
        let [a, b] = Self::candidates(label);
        let pick = {
            let ea = self.slots.get(a).copied().unwrap_or_default();
            let eb = self.slots.get(b).copied().unwrap_or_default();
            if ea.used && ea.label == label || !ea.used {
                a
            } else if eb.used && eb.label == label || !eb.used {
                b
            } else if ea.last <= eb.last {
                a
            } else {
                b
            }
        };
        if let Some(e) = self.slots.get_mut(pick) {
            *e = Entry {
                label,
                path_id,
                last: now,
                used: true,
            };
        }
    }

    /// Forget every flow pinned to `path_id`.
    pub fn unpin_path(&mut self, path_id: u8) {
        for e in self.slots.iter_mut().filter(|e| e.path_id == path_id) {
            e.used = false;
        }
    }
}
