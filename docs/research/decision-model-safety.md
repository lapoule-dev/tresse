# A safer decision model

Date: 2026-12-16. Status: **framing**, nothing run. The per-path congestion model itself (one budget
per path, BBR-style) is treated in `network-core-architecture.md` section 4; this sheet covers how
decisions are taken from it and how they are kept safe.

## Question

Today each mechanism keeps its own view of a path (window, stripe room, suspect timer, delay
baseline, FEC rate) and decides with a hand-set threshold. Two views of the same path can disagree,
and a threshold crossed by noise flips a decision back and forth. How should decisions rest on a
model that is explicit, shared and bounded?

## Hypotheses

H-DEC-1. **One estimator per path**, read by every mechanism, removes the disagreements. Its state:
delivery rate with a confidence band, minimum RTT, delay above minimum, loss process, and a link
state (good, degraded, outage) with its probability.

H-DEC-2. **A two-state loss model** (Gilbert-Elliott) predicts burst losses better than a loss rate,
and so sizes FEC and duplication better. Its parameters fit online from the loss sequence.

H-DEC-3. **Change detection** (CUSUM or Page-Hinkley on delay and rate) separates a lasting step
(handover, reconfiguration) from noise faster and with fewer false alarms than a fixed threshold.
It is the right tool for the delay steps of H7.

H-DEC-4. **Loss declared on evidence only** (packet threshold and time threshold, as in QUIC and
RACK-TLP), never on delay alone.

H-DEC-5. **Hysteresis and minimum dwell time** on every state change (path state, class placement,
FEC on/off) bound the number of changes per second. No decision may flip faster than its evidence
can change.

H-DEC-6. **A global redundancy budget**: duplication, shadow copies, probes, FEC repairs and
reinjections draw from one budget, a fraction of the measured aggregate rate. They cannot together
add more than, say, 30 % to the load.

H-DEC-7. **A never-worse supervisor** (simplex architecture): a small, verified fallback policy
(best single path, plain failover) runs in parallel in shadow. If the full scheduler delivers less
than the fallback would for a sustained window, the session switches to the fallback and logs it.

## Method

1. **Specify the estimator** as a pure function in `tresse-core`: input = the feedback frames and
   send events of one path; output = the state above. Integer arithmetic only (ADR 0003). Kalman
   filter on rate in fixed point; Gilbert-Elliott parameters by counting transitions; CUSUM on delay
   with drift and threshold in configuration.
2. **Replay**: run it offline on the recorded traces of the simulator scenarios and on real device
   traces (`bench-statistics-baselines.md`). Compare detection delay and false alarm rate against
   today's thresholds (`suspect_intervals`, `delay_shift`, `delay_rebase`).
3. **Invariants**, checked at run time in debug builds and in the simulator:
   - bytes in flight on a path ≤ its window;
   - redundancy bytes ≤ budget over every window of one second;
   - bytes sent to an unvalidated address ≤ 3 × bytes received;
   - every queue ≤ its cap;
   - no path state changes twice within its dwell time.
4. **Formal checks**: a TLA+ model of path states, validation and abandonment (ADR 0015), checked
   with TLC for safety (no data on an abandoned path, no amplification) and liveness (a path that
   delivers comes back). Kani proofs on the pure functions of `tresse-proto` and the estimator
   (no overflow, no panic, bounds respected).
5. **Supervisor**: implement the fallback as a second scheduler fed the same estimates; compare
   delivered bytes over a 5 s window; switch on a sustained deficit of more than 10 %.

## Success criteria

- On the simulator scenario set, the new decisions are never worse than today on any scenario
  (p95 of 20 seeds), and better on the delay-step and clock-skew scenarios of H6 and H7.
- State changes per path per minute drop by at least half with no loss of goodput.
- The invariants never fire on the scenario set; the TLC model finds no violation; Kani proves the
  chosen functions.

## Decision

Pending. Order proposed: invariants first (cheap, catch regressions), then the redundancy budget,
then change detection on delay (fixes H7), then the shared estimator, then the supervisor. Formal
checks run alongside the ADR 0015 point 4 design.

## Sources

Cited from prior knowledge, not re-read for this sheet.

- E. N. Gilbert, *Capacity of a burst-noise channel*, Bell System Technical Journal, 1960;
  E. O. Elliott, *Estimates of error rates for codes on burst-noise channels*, BSTJ, 1963.
- E. S. Page, *Continuous inspection schemes*, Biometrika, 1954 (CUSUM); D. V. Hinkley,
  *Inference about the change-point from cumulative sum tests*, Biometrika, 1971.
- M. Basseville, I. Nikiforov, *Detection of Abrupt Changes: Theory and Application*, 1993.
- R. E. Kalman, *A new approach to linear filtering and prediction problems*, 1960.
- K. Winstein, A. Sivaraman, H. Balakrishnan, *Stochastic forecasts achieve high throughput and low
  delay over cellular networks* (Sprout), NSDI 2013.
- RFC 9002 (QUIC loss detection), RFC 8985 (RACK-TLP).
- L. Sha, *Using simplicity to control complexity*, IEEE Software, 2001 (simplex architecture).
- L. Lamport, *Specifying Systems*, 2002 (TLA+); the Kani Rust model checker (model-checking.github.io).
