//! How far the copy rule of the experiment `docs/research/path-decision-rule.md` is from the best possible one.
//!
//! One packet with a deadline, sent at 0 on path 0. Copies may follow at any
//! millisecond, on any path, until it is acknowledged. The only news is "no
//! acknowledgement yet", so a policy is a list of (instant, path), and with
//! known laws its cost is exact (Chou and Miao, 2006; Chakareski and Girod,
//! 2003):
//!
//! ```text
//! P(no copy there by the deadline) + price × E[copies sent]
//! ```
//!
//! The best policies with one and with up to two copies are found by
//! enumeration. The rule knows the laws only from what it observed.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::time::Duration;

use tresse_core::Instant;
use tresse_sim::Rng;

#[allow(dead_code)]
#[path = "../examples/path_decision/decide.rs"]
mod decide;
use decide::{Budget, DecideConfig, Decider, ONE, Verdict};

const DEADLINE: usize = 150;
const PATHS: usize = 3;
const SPAN: usize = 3000;

/// One path: how long a packet takes one way, in ms, and the way back.
struct Law {
    /// `late[x]`: probability that it takes more than `x`.
    late: Vec<f64>,
    back: usize,
}

impl Law {
    fn new(r: &mut Rng) -> Self {
        let base = 10 + r.below(50) as usize;
        let jitter = 1.0 + r.below(15) as f64;
        let spikes = r.below(100) as f64 / 1000.0;
        let spike = 50.0 + r.below(400) as f64;
        let loss = [0.0, 0.01, 0.05, 0.2][r.below(4) as usize];
        let late = (0..SPAN)
            .map(|x| {
                if x < base {
                    return 1.0;
                }
                let y = (x - base) as f64;
                // A body, and spikes whose tail is a power law.
                let there =
                    (1.0 - spikes) * (-y / jitter).exp() + spikes * (1.0 + y / spike).powf(-1.5);
                loss + (1.0 - loss) * there
            })
            .collect();
        Self { late, back: base }
    }

    fn over(&self, x: usize) -> f64 {
        self.late[x.min(SPAN - 1)]
    }

    /// Probability that no acknowledgement came `x` after sending.
    fn unheard(&self, x: usize) -> f64 {
        if x < self.back {
            1.0
        } else {
            self.over(x - self.back)
        }
    }

    fn draw(&self, r: &mut Rng) -> Option<usize> {
        let u = r.below(1 << 40) as f64 / (1u64 << 40) as f64;
        (u >= self.late[SPAN - 1]).then(|| self.late.partition_point(|&l| l > u))
    }
}

fn cost(laws: &[Law], copies: &[(usize, usize)], price: f64) -> f64 {
    let mut sent = vec![(0, 0)];
    let (mut miss, mut spent) = (laws[0].over(DEADLINE), 0.0);
    for &(t, path) in copies {
        spent += sent
            .iter()
            .map(|&(u, j): &(usize, usize)| laws[j].unheard(t - u))
            .product::<f64>();
        miss *= laws[path].over(DEADLINE - t);
        sent.push((t, path));
    }
    miss + price * spent
}

/// Best costs with no copy, at most one, at most two (every 5 ms).
fn best(laws: &[Law], price: f64) -> [f64; 3] {
    let none = cost(laws, &[], price);
    let (mut one, mut two) = (none, none);
    for t in 0..DEADLINE {
        for j in 0..PATHS {
            one = one.min(cost(laws, &[(t, j)], price));
            if t % 5 != 0 {
                continue;
            }
            for u in (t..DEADLINE).step_by(5) {
                for k in 0..PATHS {
                    two = two.min(cost(laws, &[(t, j), (u, k)], price));
                }
            }
        }
    }
    [none, one, two.min(one)]
}

/// What the rule does, after `seen` packets on each path.
fn rule(laws: &[Law], price: f64, seen: u64, r: &mut Rng) -> Vec<(usize, usize)> {
    let at = |ms: u64| Instant::from_micros(ms * 1000);
    let ms = |n: usize| Duration::from_millis(n as u64);
    let mut d: Decider<PATHS> = Decider::new(DecideConfig {
        memory: 1 << 20,
        ..DecideConfig::default()
    });
    let budget = Budget {
        per_kib: (price * f64::from(ONE)) as u32,
        ..Budget::FREE
    };
    for i in 0..PATHS {
        d.open(i, at(0), budget);
    }
    // One packet at a time on each path, far apart.
    for k in 0..seen {
        let t = k * 5000;
        for (i, law) in laws.iter().enumerate() {
            d.on_sent(i, at(t));
            match law.draw(r) {
                Some(x) => d.on_ack(i, at(t + (x + law.back) as u64), at(t), false),
                None => {
                    d.on_lost(i);
                    // The next answer, whatever asks for it, ends the silence.
                    d.on_ack(i, at(t + 4000), at(t + 4000 - 2 * law.back as u64), false);
                }
            }
        }
    }
    let start = seen * 5000;
    d.on_sent(0, at(start));
    let mut t = 0;
    while t < DEADLINE {
        match d.copy_to(
            at(start + t as u64),
            0,
            ms(t),
            ms(DEADLINE - t),
            1024,
            false,
        ) {
            Verdict::Copy(to) => return vec![(t, to)],
            Verdict::Wait(w) => t += (w.as_millis() as usize).max(1),
            Verdict::Never => t += 1,
        }
    }
    Vec::new()
}

#[test]
fn the_rule_is_close_to_the_best_policy() {
    let mut r = Rng::new(34);
    for seen in [30, 300, 3000] {
        // Costs above the best one-copy policy's, as shares of what that
        // policy saves over doing nothing.
        let (mut lost, mut worst, mut two_gain, mut cases) = (0.0, 0.0f64, 0.0, 0);
        let (mut sums, mut at_once) = ([0.0; 5], 0.0);
        while cases < 300 {
            let laws: Vec<Law> = (0..PATHS).map(|_| Law::new(&mut r)).collect();
            let price = 10f64.powf(-3.0 + r.below(2500) as f64 / 1000.0);
            let [none, one, two] = best(&laws, price);
            if none - one < 1e-4 {
                continue;
            }
            let got = cost(&laws, &rule(&laws, price, seen, &mut r), price);
            let now = (1..PATHS)
                .map(|j| cost(&laws, &[(0, j)], price))
                .fold(f64::MAX, f64::min);
            for (s, x) in sums.iter_mut().zip([none, now, got, one, two]) {
                *s += x / 300.0;
            }
            at_once += (now - one) / 300.0;
            lost += (got - one) / 300.0;
            worst = worst.max(got - one);
            two_gain += (one - two) / 300.0;
            cases += 1;
        }
        println!(
            "{seen:5} packets seen: cost none {:.4}, at once {:.4}, rule {:.4}, best one copy {:.4}, best two {:.4}; rule above best {lost:.4} (worst {worst:.4}), copying at once {at_once:.4}, second copy would save {two_gain:.4}",
            sums[0], sums[1], sums[2], sums[3], sums[4]
        );
        assert!(sums[2] < sums[0] && sums[2] < sums[1]);
    }
}
