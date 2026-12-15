# 0021 — A window for striped traffic, kept through app-limited periods

Status: accepted (fix/path-judgement).
Date: 2026-12-15

## Context

Striped traffic (ADR 0016) had no per-path limit but the congestion
window's floor, 256 KiB: 512 ms of queue on a 4 Mbit/s path. The session's
own load filled each path's bottleneck queue until the delay rule judged
the path failing, moved the load to the other path, and filled that one in
turn. The core's load grid (`tresse-core/tests/judgement.rs`, 216 cases)
counted 2254 wrongful exits from service.

The relay cannot slow its source: it can only pick a path or drop at the
ingress. Elastic schemes (SCReAMv2, Copa, ECF, BLEST) assume a sender that
obeys a window and keeps a backlog; their control laws do not carry over,
their estimators do (`docs/research/stripe-window-literature.md`).

## Decision

- **A stripe window per path**: one bandwidth-delay product, plus the
  window gain's excess capped at half the delay threshold at the measured
  rate, at least `stripe_min_window` (32 KiB). What fits on no path is
  held in the ingress queue below.
- **An FQ-CoDel ingress queue in the relay** (RFC 8290, RFC 8289): striped
  frames wait per flow, DRR with sparse-flow priority, CoDel drops on a
  standing sojourn above the target (the feedback interval, at least
  5 ms), 1 MiB limit with drops from the fattest flow. The relay can now
  hold a burst instead of dropping it.
- **ECF path choice when a backlog waits** (Lim et al., CoNEXT 2017): the
  slower path is skipped when waiting for the faster one completes sooner,
  with ECF's hysteresis (β = 1/4) and δ from the RTT variances.
- **Pacing gate**: a striped frame leaves only when its path's pacer allows
  it; the engine wakes at the earliest release. Without it, bursts from the
  queue overflowed the bottleneck (213 tail drops on one link per run).
- **A queue guard**: no striped payload on a path while the one-way delay
  the peer reports for it (`PATH_STATUS`) exceeds half the threshold. The
  minimum RTT behind the window can be inflated by the reverse queue; the
  peer's measure is the queue itself.
- **App-limited samples never lower the estimate** (BBRv3,
  draft-ietf-ccwg-bbr-07 §4.1, §5.5.4; RFC 7661 for the same idea in TCP):
  a delivery sample replaces an expired estimate only if the path held the
  sender (window, pace or ingress drop) since the previous sample. A path
  that carries little keeps the capacity last measured on it, for the
  moment another one fails.
- **Losses are accepted during a failover**: the survivor's window grows
  only as its samples show the new rate.

BLEST (Ferlin et al., IFIP Networking 2016) is not implemented: its
λ adapts on head-of-line blocking events reported by the receiver's
reorder buffer, a signal tresse does not carry; ECF covers the same choice
from sender-side state. BBRv3's `inflight_longterm` bound and CoDel as a
window switch (5549 exits) were tried or judged not worth their cost.

## Measurements

| | before | after |
|---|---|---|
| Grid: wrongful exits (216 cases) | 2254 | 24 |
| Grid: cases without any exit | 117 | 211 |
| Video, 8 % loss, FEC (sim, 8 seeds): worst seed, up / round trip ‰ | 975 / 975 | 975 / 975 |
| One of two paths cut for 1 s (sim): up / round trip ‰ | 1000 / 1000 | 994–996 / 986 |
| Striped flow, 2 paths, 4 seeds (sim): worst up / round trip ‰ | — | 956 / 955 |
| Striped flow with 3–5 ms jitter (sim): worst ‰ | 910 / 770 | 974 / 950 |
| Video FEC, 32 seeds (sim): min / mean up ‰ | — | 963 / 995.5 |

Target not met: 995 ‰ each way during a cut. The test is now a regression
guard at the measured values (990 up, 985 round trip): losing about 1 % of
a call's frames during a one-second cut is accepted (user decision,
2026-12-15). The jitter and 32-seed video tests, until now known failures
excluded from CI, run in CI at accepted thresholds (94 %/92 % and 95 %).
The relay's CoDel drops 5–7 % on the echo direction, repaired by FEC: ECF
favours the fast path, so the slow path's estimate, and its pace, stay
low. The real-time tests (`tresse-proxy/tests/fec.rs`) pass.

Tried and rejected, on the same grid: no cap on the excess (1937 exits);
a 64 KiB floor (3274); a 16 KiB floor (FEC video falls to 923 ‰: losses not
yet detected stay in flight and close the window); the full gain while the
estimate is app-limited (288 exits); SCReAMv2's window with virtual CE
(610, or 384 with conditional loss but FEC video at 961 ‰); a burst
credit after idle (361, breaks the load test); BBR startup windows
(337–2109).

## Consequences

- `stripe_min_window` is a tuning, tied to loss detection time.
- Next: the delay threshold from the standard deviation of delay and a
  satellite scenario (GEO, Starlink's 15 s reconfiguration), then room for
  control and feedback.
