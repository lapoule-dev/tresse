# Streams over unstable links (PR 10b)

Simulated measurements of `tresse-stream` over `tresse-core` tagged
payloads (ADR 0009). The simulator is deterministic and runs in virtual
time.

## How to reproduce

```
cargo test -p tresse-core --test tagged --release -- --nocapture
cargo test -p tresse-stream --test mobile --release -- --nocapture
cargo test -p tresse-stream --test mobile --release -- --ignored --nocapture reevaluation_matrix
TRACE=1 cargo test -p tresse-stream --test mobile --release -- --nocapture   # per-second trace
```

## Two stable links

The links are 30 Mbit/s and 15 Mbit/s. One sender, one tag per payload.

| Measure | Result | Target |
|---|---|---|
| Payload throughput | 43.8 Mbit/s of 45 | > 38 Mbit/s |
| Losses after start-up | 0 | < 50 |
| Smoothed RTT, fast / slow link | 46 / 77 ms | < 60 / 90 ms |
| One link cut | every payload acknowledged (20000 of 20000) | all |
| 2 % random loss | every stream byte delivered | all |

`tresse-stream` unit tests also cover a clean link, 5 % loss with
reordering, and 30 % loss. Every byte arrives, in order.

## Three unstable mobile links

**Link model.** Three operators:

| Link | Nominal capacity | Base delay |
|---|---|---|
| 1 | 20 Mbit/s | 30 ms |
| 2 | 10 Mbit/s | 45 ms |
| 3 | 6 Mbit/s | 60 ms |

Each link, independently:

- **Capacity drift.** Capacity is multiplied by 0.7–1.4 every 200 ms,
  clamped to 5–150 % of nominal.
- **Burst losses.** Two-state Gilbert-Elliott model: 0.5 % loss in the good
  state, 20 % in the bad state.
- **Handovers.** Every ~10 s: +20–150 ms of delay for 0.3–2 s, with 50 %
  loss during the first 200 ms.
- **Outages.** Every ~25 s, lasting 0.5–5 s.

On top of this, a common blackout of all three links simulates a tunnel.
The bottleneck buffer holds 80 ms. The stream window is 4 MiB.

**How each column is computed.**

- *Capacity*: the mean of the summed instantaneous capacities.
- *Best single link*: the mean capacity of the best link. Using that link
  perfectly would give this throughput, so it is an upper bound for one path.
- *Longest stall*: the longest time without any byte delivered in order to
  the application while at least one link works.

| Scenario | Goodput | Capacity | Efficiency | Best single link | Longest stall |
|---|---|---|---|---|---|
| Download, 2 s blackout at 25 s | 17758 kbit/s | 25076 kbit/s | 70 % | 13665 kbit/s | 532 ms |
| Upload, 3 s blackout at 20 s | 19804 kbit/s | 25786 kbit/s | 76 % | 16530 kbit/s | 1053 ms |

**Test criteria.**

| Criterion | Status |
|---|---|
| Goodput above the best single link | Met in both scenarios: +30 % and +20 % |
| Efficiency of at least 60 % | Met |
| Longest stall of at most 1.5 s | Met |

After the tunnel, delivery resumes about one second after the links come
back.

## Re-evaluation ablation

Eight runs (both directions, four seeds). Each variant turns one mechanism
off.

| Variant | Mean efficiency | Longest stall |
|---|---|---|
| All on, aggressive drop following | 75 % | 610 ms |
| No drop following | 80 % | 1137 ms |
| No probing or shadow copies | 62 % | 4807 ms |
| **Gentle drop following (kept)** | 77 % | 847 ms |
| Probing cycle of 4 phases instead of 8 | 76 % | 720 ms |

**Probing and shadow copies.** These matter most. Without them, a path
coming back from an outage sees only the idle feedback cadence of one
second. It stays out of service for seconds, and the stall reaches 4.8 s.

**Drop following.** This trades about 3 points of efficiency for stalls
halved. The gentle version, at most a quarter down per sample and only while
a queue builds, is the compromise kept.

**4-phase cycle.** The difference is within run-to-run noise. The 8-phase
cycle is kept.

## Not met, or not yet measured

- **Efficiency is 70–77 %, not 90 %.** Two causes:
  - Each payload carries 32 bytes of tresse header plus stream framing.
  - After each handover or outage, a path restarts from a fresh
    measurement and probes its way back up.
- **Stalls reach about 1 s during handovers.** One lost payload at the head
  of the stream blocks the bytes behind it until its retransmission
  arrives. Reinjecting the head-of-line bytes on a second path ahead of
  time, as MPTCP's opportunistic retransmission does, is the next
  candidate. It is not done here.
- **All of the above is simulated.** The real-network test comes with the
  TCP proxy (PR 10c) in the namespace test bench.
