# 0023 — A delay floor that follows the clocks, a queue guard that ranks

Status: accepted (fix/delay-baseline).
Date: 2026-12-15

## Context

A path's queue is read from its relative one-way delay: the receiver's
clock minus the sender's timestamp, above the lowest value seen. The two
clocks are not synchronised; only variations count. Two defects, found by
review and measured in simulation
(`docs/research/network-core-hypotheses.md`, H6 and H7):

- The lowest value was kept for ever. With clocks drifting apart by
  50 ppm the offset grows by 3 ms a minute with no queue anywhere; after
  ten minutes it reads as 30 ms of queue on every path at once.
- The stripe guard (ADR 0021) refused a path above half the delay
  threshold (30 ms); the floor was only moved after the delay had stayed
  above the whole threshold (60 ms) for 2 s. Between the two nothing
  recovered: striped traffic stopped for ten minutes out of twenty under
  drift, and for as long as a route change of +30 to +60 ms lasted.

## Decision

- **The floor is the lowest offset of the last 10 s** (`delay_base_window`),
  kept as two half-window buckets (no allocation). LEDBAT estimates its
  base delay from recent measurements only, for these very reasons: route
  changes (RFC 6817 §3.1.1) and clock skew, whose error "is limited to
  the amount of history maintained" (appendix A.2). LEDBAT keeps ten
  one-minute minima (§2.4.2, §2.5: `BASE_HISTORY` 10): too long here,
  where 30 ms is the guard's whole budget and a route change must be
  followed in seconds. The span is Copa's for its minimum RTT, 10 s (Arun
  and Balakrishnan, NSDI 2018, §2.1). At 500 ppm, ten times a crystal's
  tolerance, the floor is then off by 5 ms at most.
- **The queue guard holds a path for a bounded time.** A queue this
  sender fills drains within its own length once the path is passed
  over. A reading that stays high for 250 ms (an eighth of
  `delay_rebase`) while it is, is not such a queue: a longer route, or a
  floor not yet moved. The path is used again; windows, pacing and the
  ingress queue (FQ-CoDel, on sojourn time, which no clock offset
  affects) hold the load. Setting the guard aside whenever no path passed
  it was tried first: under a real overload of both paths it let the
  return queue build (round trip 955 to 927 per thousand on the stripe
  test).
- The 2 s move of the floor above the whole threshold stays: it is faster
  than the window for large steps.

## Measurements (`tresse-sim/tests/delay.rs`)

| Scenario | Before | After |
|---|---|---|
| ±500 ppm, 5 min: seconds under 90 % of the striped offer | 60 s outages | 0 |
| +50 ppm, 45 min: the same | 1199 s under 10 % | 0 |
| One path, +40 ms for 15 s: time under 10 %, share delivered | 14 s, 58.7 % | 300 ms, 95.1 % |
| One path, +80 ms for 15 s | 99.9 % | 99.7 % |
| Two paths, one stepping by +10 to +150 ms | — | 99.9 % at every size |

The targets of the bench (at most 500 ms under 10 %, 95 % delivered at
every step size) are met. Load grid of ADR 0021: 22 wrongful exits (25
before), 213 cases without any.

## Consequences

- A standing queue older than the window becomes the floor: the guard
  forgets it. The stripe window and the ingress queue bound it; the load
  grid of ADR 0021 is the regression test.
- Next (`PATH_STATUS` v2): the receiver's own timestamp in its status.
  With timestamps both ways the sender has the round trip and both
  one-way offsets; the forward queue cannot exceed the round trip's
  inflation, which bounds what drift can fake, and the drift rate itself
  can be estimated and removed (Moon, Skelly and Towsley, "Estimation and
  removal of clock skew from network delay measurements", INFOCOM 1999:
  to read before implementing).
