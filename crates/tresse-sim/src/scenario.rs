//! Unstable networks, drawn from a seed: what each link of a train, a car
//! or a busy Wi-Fi goes through. Every policy meets the same weather under
//! the same seed.

use std::time::Duration;

use crate::{LinkSpec, Rng};

/// What may happen to a link for a while.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    /// Everything sent is lost.
    Cut,
    /// Everything sent waits for the end.
    Hold,
    /// Extra one-way delay, ms.
    Slow(u64),
    /// Losses, per thousand.
    Lossy(u64),
    /// Rate left, per cent.
    Rate(u64),
}

/// Faults of one link: from, to (ms), what.
pub type Faults = Vec<(u64, u64, Fault)>;

/// The scenarios [`faults`] knows, by name.
pub const NAMES: [&str; 9] = [
    "tgv",
    "tunnels",
    "same-operator",
    "car",
    "wifi",
    "lossy",
    "leo",
    "mixed",
    "stable",
];

/// About `mean` ms, exponential.
pub fn gap(r: &mut Rng, mean: u64) -> u64 {
    let u = (r.below(1_000_000) + 1) as f64 / 1_000_000.0;
    (-u.ln() * mean as f64) as u64 + 1
}

fn handovers(r: &mut Rng, end: u64, every: u64, fail: u64, out: &mut Faults) {
    let mut t = gap(r, every);
    while t < end {
        // Another cell, another share of it.
        let next = t + gap(r, every);
        out.push((t, next, Fault::Rate(20 + r.below(80))));
        if r.chance(fail) {
            // A failed handover: 1 to 10 s without anything (Polycorn).
            out.push((t, t + 1000 + r.below(9000), Fault::Cut));
        } else {
            out.push((t, t + 20 + r.below(80), Fault::Hold));
        }
        t = next;
    }
}

/// What link `i` goes through in scenario `name` until `end` ms. `r` is the
/// link's own generator; `shared` starts alike for every link, for what
/// happens to all of them.
pub fn faults(name: &str, i: usize, r: &mut Rng, shared: &mut Rng, end: u64) -> Faults {
    let mut f = Vec::new();
    match name {
        "tgv" => handovers(r, end, 8000, 60, &mut f),
        "tunnels" => {
            // The same tunnels for all; the edges differ by operator.
            let mut t = gap(shared, 30_000);
            while t < end {
                let len = 2000 + shared.below(15_000);
                if r.chance(850) {
                    f.push((t + r.below(800), t + len - r.below(800), Fault::Cut));
                }
                t += len + gap(shared, 30_000);
            }
            handovers(r, end, 15_000, 30, &mut f);
        }
        "same-operator" => {
            // Links go by pairs on one operator: their failures are common.
            let mut pair = Rng::new(shared.next_u64() ^ (i as u64 / 2 + 1));
            handovers(&mut pair, end, 9000, 150, &mut f);
        }
        "car" => {
            handovers(r, end, 25_000, 20, &mut f);
            let mut t = gap(r, 9000);
            while t < end {
                let len = 300 + r.below(2500);
                f.push((t, t + len, Fault::Slow(60 + r.below(300))));
                t += len + gap(r, 9000);
            }
        }
        "wifi" => {
            let mut t = gap(r, 1500);
            while t < end {
                let len = 20 + gap(r, 80).min(1500);
                f.push((t, t + len, Fault::Hold));
                t += len + gap(r, 1500);
            }
        }
        "lossy" => {
            let mut t = gap(r, 6000);
            while t < end {
                let len = 500 + r.below(4000);
                f.push((t, t + len, Fault::Lossy(100 + r.below(500))));
                t += len + gap(r, 6000);
            }
        }
        "leo" => {
            let mut t = r.below(15_000);
            while t < end {
                f.push((t, t + 60 + r.below(100), Fault::Hold));
                if r.chance(100) {
                    f.push((t + 200, t + 200 + gap(r, 1000), Fault::Cut));
                }
                t += 15_000;
            }
        }
        "mixed" => {
            let name = ["tgv", "wifi", "car", "leo", "lossy"][i % 5];
            return faults(name, i, r, shared, end);
        }
        _ => {}
    }
    f.sort_by_key(|x| x.0);
    f
}

/// `n` links of scenario `name`: 2 to 10 Mbit/s, 12 to 51 ms one way, 60 to
/// 260 ms of queue, 0.2 % of random loss, and their faults over `secs`.
pub fn links(name: &str, n: usize, seed: u64, secs: u64) -> Vec<LinkSpec> {
    let end = secs * 1000;
    let shared = Rng::new(seed * 7919 + 1).next_u64();
    (0..n)
        .map(|i| {
            let mut r = Rng::new(seed * 1000 + i as u64 * 17 + 3);
            let f = faults(name, i, &mut r, &mut Rng::new(shared), end);
            let owd = 12 + r.below(40);
            let jitter = 2 + r.below(8);
            let kbps = 2000 + r.below(8000);
            let buffer = 60 + r.below(200);
            let mut l = LinkSpec::new(owd).rate(kbps, buffer).jitter(jitter);
            l.loss.random = 2;
            let ms = Duration::from_millis;
            for &(a, b, what) in &f {
                match what {
                    Fault::Cut => l.cuts.push((ms(a), ms(b))),
                    Fault::Hold => l.holds.push((ms(a), ms(b))),
                    Fault::Lossy(p) => l.lossy.push((ms(a), ms(b), p)),
                    Fault::Slow(_) | Fault::Rate(_) => {}
                }
            }
            // Rate and delay change together: one step at every boundary.
            let mut at: Vec<u64> = f
                .iter()
                .filter(|x| matches!(x.2, Fault::Slow(_) | Fault::Rate(_)))
                .flat_map(|x| [x.0, x.1])
                .collect();
            at.sort_unstable();
            at.dedup();
            for t in at {
                let (mut rate, mut delay) = (kbps, owd);
                for &(_, _, what) in f.iter().filter(|x| x.0 <= t && t < x.1) {
                    match what {
                        Fault::Slow(extra) => delay += extra,
                        Fault::Rate(pct) => rate = (rate * pct / 100).max(50),
                        _ => {}
                    }
                }
                l = l.step(ms(t), Some(rate), delay);
            }
            l
        })
        .collect()
}
