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
| Download, 2 s blackout at 25 s | 17697 kbit/s | 25076 kbit/s | 70 % | 13665 kbit/s | 439 ms |
| Upload, 3 s blackout at 20 s | 19649 kbit/s | 25786 kbit/s | 76 % | 16530 kbit/s | 549 ms |

First version of this PR: 17758 and 19804 kbit/s, with longest stalls of
532 and 1053 ms.

**Test criteria.**

| Criterion | Status |
|---|---|
| Goodput above the best single link | Met in both scenarios: +30 % and +19 % |
| Efficiency of at least 60 % | Met |
| Longest stall of at most 1.5 s | Met |

After the tunnel, delivery resumes about one second after the links come
back.

## Re-evaluation ablation

**First version (8 runs: both directions, four seeds).** Each variant turns
one mechanism off.

| Variant | Mean efficiency | Longest stall |
|---|---|---|
| All on, aggressive drop following | 75 % | 610 ms |
| No drop following | 80 % | 1137 ms |
| No probing or shadow copies | 62 % | 4807 ms |
| **Gentle drop following (kept)** | 77 % | 847 ms |
| Probing cycle of 4 phases instead of 8 | 76 % | 720 ms |

- **Probing and shadow copies.** These matter most. Without them, a path
  coming back from an outage sees only the idle feedback cadence of one
  second. It stays out of service for seconds, and the stall reaches 4.8 s.
- **Drop following.** This trades a few points of efficiency for fewer
  stalls. The gentle version, at most a quarter down per sample and only
  while a queue builds, is the compromise kept.
- **4-phase cycle.** The difference is within run-to-run noise. The 8-phase
  cycle is kept.

**After evaluating the alternatives review (16 runs: 8 seeds × 2
directions).** The details are in
`docs/research/alternatives-evaluation.md`. The longest stall alone is too
noisy, so this matrix also counts the stalls of more than 200 ms.

| Variant | Efficiency (mean / min) | Stalls > 200 ms per run | Stalled per run |
|---|---|---|---|
| First version of this PR | 75 % / 69 % | 25.4 | 7159 ms |
| **Current** | 76 % / 71 % | 22.6 | 6176 ms |
| Current, without urgent copies | 76 % / 72 % | 25.1 | 7333 ms |
| Current, bandwidth window 2 s | 76 % / 71 % | 23.0 | 6457 ms |
| Current, no drop following | 79 % / 75 % | 27.4 | 7666 ms |
| Current, no probing | 73 % / 67 % | 23.7 | 6763 ms |

"Current" includes three changes:
- resends of a stream's head are copied on a second path;
- the bandwidth window is 1 s;
- stale in-flight records are dropped when a path returns, and a path back
  in service always gets its probe.

## Stall after a cut (found with the proxy, PR 10c)

On real sockets, a proxied transfer stopped for good after one link was
cut under full load. The sender's other path had become suspect too: the
moved load raised its delay. Two defects kept it there:

- **A lasting delay rise was never accepted.** The minimum one-way delay
  only fell, so a path whose delay rose for good (a deeper queue, another
  cell) stayed suspect, flapping through standby, and carried almost
  nothing. Now a shift that lasts `delay_rebase` (2 s) while packets keep
  arriving becomes the path's new minimum.
- **Nothing was sent when no path was in service.** With every path
  suspect, no tagged payload left, so no fresh measurement could come back.
  Now a suspect path carries a probe of real data (`probe_bytes`) when no
  path is in service. Payloads a suspect path carries are given back when
  it goes to standby; before, only leaving service gave them back, and one
  payload in 20,000 was never accounted for.

Simulated (`tests/tagged.rs`): a cut with a 150 ms delay rise on the other
path delivered 3148 of 20000 payloads in 20 s; now all of them. The
re-evaluation matrix is unchanged within its noise: efficiency 76 %, stalls
over 200 ms 6330 ms per run (6176 before).

## Flapping at the delay threshold (found with the proxy, PR 10c)

The stall came back on real sockets, in 2 to 5 runs out of 10 of a
24 MiB transfer each way with one link cut under load
(`tresse-io/tests/streams.rs`). The remaining path flapped between active
and suspect about 250 times a second. Its one-way delay hovered at the
shift threshold (60 ms above its floor), and the same threshold took it
out of service and back. Each exit gave back everything in flight; the
sender resent it at once, which kept the queue full and the delay at the
threshold. The PoP built 16,000 payloads a second and none was
acknowledged.

Fixes:
- **Hysteresis.** A suspect path returns to service only once its delay
  is under half the threshold.
- **The rebase clock runs until the delay settles.** Before, it restarted
  at every dip under the threshold, so a delay hovering there was never
  taken as the new floor.
- **Leaving service forgets every record in flight**, untagged copies
  included. Left counted, they filled the probe budget, and the path could
  not be judged again.
- **Asking whether a payload may be sent arms the wake-up**, as a refused
  send does. Without this, a caller that asked first waited for a pacing
  release that never came.

Results:
- Simulated (`tests/tagged.rs`): a delay switching between 55 and 66 ms
  above its floor every 30 ms gave back 16,784 payloads in 5 s; now fewer
  than 2,000. A tail of lost payloads followed by silence is declared lost.
- Real sockets: 0 stalls in 20 runs.
- Re-evaluation matrix, all on:
  - efficiency 76 % (unchanged);
  - longest stall 717 ms, from 1094 ms;
  - stalls over 200 ms: 25.1 per run totalling 6913 ms, from 22.8 and
    6330 ms. A suspect path now waits longer before it returns; this costs
    about 9 % more stall time in the matrix.

## Not met, or not yet measured

- **Efficiency is 70–77 %, not 90 %.** Two causes:
  - Each payload carries 32 bytes of tresse header plus stream framing.
  - After each handover or outage, a path restarts from a fresh
    measurement and probes its way back up.
- **Frequent short stalls.** About 23 stalls of more than 200 ms per 40 s
  run add up to about 6 s, mostly 200–300 ms each. One lost payload at the
  head of a stream blocks the bytes behind it for about one round trip.
  - Copying head resends on a second path removed a share of them.
  - Redundancy sent before the loss (cross-path parity, PR 10f) is the next
    lever. It costs capacity, to be weighed against efficiency.
  - Whether this matters depends on the application. For a download it
    does not; for video it does.
- **All of the above is simulated.** The real-network test comes with the
  TCP proxy (PR 10c) in the namespace test bench.
