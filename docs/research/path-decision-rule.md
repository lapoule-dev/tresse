# A probabilistic rule to copy, move and probe

Date: 2026-12-18. Decision: its judgement of silences and its probes are
in the core (ADR 0034); the rest is not.

## Question

Can the choice of path rest on what was observed on each one, for any
number of paths, instead of on fixed durations, and what is it worth?

## Method

Two steps.

**A model.** `crates/tresse-sim/examples/path_decision/decide.rs` (the
rule) and `main.rs` (a packet-level model of one sender, 1 to 10 links,
not the engine). For each path the rule keeps two histograms: time to an
acknowledgement, and length of silences. Its properties, each tested:

- **P1** The estimated probability of lasting longer never rises with the
  duration and is never 0.
- **P2** A copy goes at the instant and to the path where `risk × chance`
  less its expected price is the largest, and never if none is positive.
- **P3** Nothing is sent beyond the budget.
- **P4** A silent path is probed each time the probability of an ordinary
  silence has halved, so probes per silence are bounded.
- **P5** The price never falls when the size or the load grows.

A multi-objective optimiser tuned the rule, and as many trials the fixed
thresholds it competes with. `crates/tresse-sim/tests/optimum.rs` compares
the copy rule with the best policy found by enumeration, with known laws.

**The engine.** Each decision of the rule was then put in `tresse-core`
in place of the rule it competes with, switched on and off one at a time
on `cargo run --release -p tresse-sim --example engine` (144 runs on
tuning seeds, then 288 on unseen ones), and against the core's tests.

Sources: Chou and Miao 2006; Chakareski and Girod 2003; Lorenz et al.
arXiv 1709.10405; Joshi et al. arXiv 1510.04731; Liu and Zhao
arXiv 0810.4658; SingleR, SPAA 2017 (abstract only).

## Result

Model, seeds 301–320, both with the same shared settings:

| | Audio / video / SSH, ms | Download, % of capacity | Extra, kB/s |
|---|---|---|---|
| Plain thresholds | 48 / 68 / 51 | 96 | 45 |
| The rule | 45 / 64 / 48 | 95 | 50 |

- A first comparison looked like a landslide for the rule (124 of 125
  points of the thresholds' front beaten). The optimiser had tuned the
  thresholds badly; with shared settings 3 to 5 ms are left.
- The instant of the copy hardly matters (210 or 600 ms); second and third
  copies make things worse; Whittle-index probes bring nothing.
- What counted in the model was not filling the links. The model wrongly
  duplicated video and ignored the window the download and the video share:
  only the real engine showed the fault ADR 0034 corrects.

Engine, two links and more, tuning seeds 41–46 (audio / video / SSH mean
in ms, download in % of capacity):

| | Mean, ms | Download |
|---|---|---|
| Three reports, probes every 100 ms | 16 / 79 / 17 | 73.1 |
| Every decision of the rule | 16 / 83 / 17 | 73.0 |
| Silences and probes only (adopted) | 17 / 83 / 17 | 73.1 |

The adopted row is 1 ms of audio and 4 ms of video behind the fixed
rule on these seeds, within the noise between two settings (video moves
from 80 to 86 ms with the prior from a quarter to four observations, the
probability from 30 to 90 %), but never ahead. These rows were measured
before two corrections the trial led to: a path back from standby now
reports at the fast cadence, and probes are closer (one chance in 256).
With them, on the unseen seeds, three reports give 14 / 117 / 15 ms and
the learnt silences 15 / 119 / 16 (`docs/reports/unstable-links.md`).
What decided:

| Decision | In the engine | Kept |
|---|---|---|
| Suspect on the law of silences | Left in 22 ms instead of 61 ms once a path has failed seven times; one false alarm instead of 40 on an irregular path | yes |
| Probes on the law of silences | Audio in tunnels 25 ms instead of 29 ms on the tuning seeds, with the fast return of a standby path | yes |
| Copy before the path is suspect | Nothing for audio and SSH, already on two paths; video copies burst on the other path (86 % delivered where the test asks 94 %) | no |
| Paths chosen by the wait for an acknowledgement | Same figures; ranks a 12 ms path before a 10 ms one, and breaks "the copy goes to another carrier" | no |
| Paths that fail together | Same figures to the unit | no |

Three errors of the first wiring, each found by a test that existed:

- Judging a silence on "one report more" left a path with irregular
  reports on its ordinary silences. The horizon is now what leaving
  costs: a return to service.
- A silence of every path at once (the peer paused) was learnt as an
  outage of each, and the paths then left on the next late report.
- Paths with different thresholds were compared with one another's: a
  path that had learnt to wait 70 ms counted as heard when another was
  suspect at 60 ms. Silences are now compared in report intervals, by
  half.

## Decision

The law of silences replaces the three reports and the probe interval
(ADR 0034): no duration left there, the same results on the bench, and a
better detection where it can be measured. Copies, the choice of paths
and correlated failures stay as they were; the model's code stays here
as an experiment.
