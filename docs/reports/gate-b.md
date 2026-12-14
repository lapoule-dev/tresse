# Gate B — rerouting under netem (PR 9)

Produced by `sudo bench/run.sh <bin-dir> <out-dir>` (one command), in CI on every pull request (job `bench`, report in the job summary and as an artifact).

## CI under netem (reference)

GitHub runner ubuntu-24.04. Links A 15 ± 2 ms, B 25 ± 3 ms one way. Background
bulk: one TCP flow at 20 Mbit/s. Probe: 160 B at 50 Hz, DSCP EF. 10 s per run.

| Scenario | Mode | Interactive loss | Longest burst | Perceived outage | Delay p50 / p99 | Bulk min / mean (Mbit/s) |
|---|---|---|---|---|---|---|
| burst-loss | tresse-null | 0.00 % | 0 | 14 ms | 15.4 / 27.2 ms | 5 / 14 |
| burst-loss | tresse-wg | 0.00 % | 0 | 15 ms | 15.4 / 27.9 ms | 3 / 12 |
| burst-loss | wg-only | 7.60 % | 12 | 240 ms | 15.4 / 17.5 ms | 0 / 20 |
| cut-a | tresse-null | 0.00 % | 0 | 6 ms | 23.9 / 28.0 ms | 16 / 20 |
| cut-a | tresse-wg | 0.00 % | 0 | 11 ms | 23.8 / 28.3 ms | 19 / 20 |
| cut-a | wg-only | 70.00 % | 350 | 7000 ms | 15.5 / 17.8 ms | 0 / 6 |
| delay-jump | tresse-null | 0.00 % | 0 | 13 ms | 23.9 / 28.0 ms | 20 / 20 |
| delay-jump | tresse-wg | 0.00 % | 0 | 8 ms | 24.1 / 28.2 ms | 19 / 20 |
| delay-jump | wg-only | 1.80 % | 3 | 285 ms | 297.8 / 304.9 ms | 0 / 16 |
| flap | tresse-null | 0.00 % | 0 | 13 ms | 16.8 / 28.0 ms | 19 / 20 |
| flap | tresse-wg | 0.00 % | 0 | 14 ms | 16.8 / 27.9 ms | 19 / 20 |
| flap | wg-only | 36.40 % | 26 | 520 ms | 15.3 / 17.5 ms | 0 / 6 |
| shared-cut | tresse-null | 10.40 % | 52 | 1052 ms | 15.0 / 17.1 ms | 0 / 20 |
| shared-cut | tresse-wg | 10.40 % | 52 | 1055 ms | 15.2 / 17.1 ms | 0 / 20 |
| shared-cut | wg-only | 10.20 % | 51 | 1019 ms | 15.4 / 18.0 ms | 5 / 20 |
| steady | tresse-null | 0.00 % | 0 | 4 ms | 15.0 / 17.0 ms | 20 / 20 |
| steady | tresse-wg | 0.00 % | 0 | 4 ms | 14.9 / 17.1 ms | 20 / 20 |
| steady | wg-only | 0.00 % | 0 | 5 ms | 15.3 / 17.5 ms | 20 / 20 |
| trace-train | tresse-null | 0.00 % | 0 | 8 ms | 23.6 / 27.9 ms | 20 / 20 |
| trace-train | tresse-wg | 0.00 % | 0 | 7 ms | 24.1 / 28.0 ms | 20 / 20 |
| trace-train | wg-only | 9.40 % | 42 | 840 ms | 31.6 / 250.3 ms | 4 / 12 |

**Gate B met**: perceived outage when link A is cut, 6 ms (null) and 11 ms
(WireGuard); no interactive packet lost in any single-link scenario.

- Interactive traffic: no loss in burst loss, delay jump, flapping or the
  train trace, where plain WireGuard loses up to 36 % and stalls up to
  840 ms. Its delay follows the better link (p50 15 ms with both links,
  24 ms on link B alone).
- **Not met — bulk under burst loss**: the bulk flow stays pinned on link A
  while it loses ~25 % in bursts (the path is not declared suspect: packets
  still arrive). Mean 12–14 Mbit/s of the 20 asked, minimum 3–5. Rerouting
  bulk on loss, not only on silence, belongs to PR 9b (rate control).
- Shared outage of both links (1 s): tresse resumes ~35 ms after plain
  WireGuard, and the bulk flow drops to 0 for one interval.

## Development container (no netem: no link delay; netem scenarios skipped)

| Scenario | Mode | Interactive loss | Longest burst | Perceived outage | Delay p50 / p99 | Bulk min / mean (Mbit/s) |
|---|---|---|---|---|---|---|
| cut-a | tresse-null | 0.00 % | 0 | 12 ms | 0.1 / 4.5 ms | 20 / 20 |
| cut-a | tresse-wg | 0.00 % | 0 | 10 ms | 0.1 / 5.8 ms | 20 / 20 |
| cut-a | wg-only | 69.80 % | 349 | 6980 ms | 0.2 / 0.7 ms | 0 / 7 |
| flap | tresse-null | 0.00 % | 0 | 2 ms | 0.1 / 0.4 ms | 20 / 20 |
| flap | tresse-wg | 0.00 % | 0 | 4 ms | 0.2 / 0.8 ms | 20 / 20 |
| flap | wg-only | 37.40 % | 27 | 540 ms | 0.2 / 1.4 ms | 20 / 20 |
| shared-cut | tresse-null | 10.60 % | 53 | 1065 ms | 0.2 / 0.3 ms | 5 / 20 |
| shared-cut | tresse-wg | 10.20 % | 51 | 1020 ms | 0.1 / 3.0 ms | 5 / 20 |
| shared-cut | wg-only | 10.40 % | 51 | 1020 ms | 0.2 / 1.1 ms | 6 / 20 |
| steady | tresse-null | 0.00 % | 0 | 1 ms | 0.1 / 0.4 ms | 20 / 20 |
| steady | tresse-wg | 0.00 % | 0 | 1 ms | 0.1 / 0.3 ms | 20 / 20 |
| steady | wg-only | 0.20 % | 1 | 20 ms | 0.2 / 0.7 ms | 20 / 20 |

Scenarios:

- `cut-a`: link A cut (all packets dropped both ways) at 3 s, for good
- `flap`: link A down 0.5 s in every second from 3 s
- `shared-cut`: both links cut for 1 s at 3 s (outage of a shared carrier), then restored
- `steady`: no event: reference

**Gate B** (perceived outage of interactive traffic under 50 ms when one link is cut, `cut-a`): met
- tresse-null: 12 ms
- tresse-wg: 10 ms

## Reading

- **Gate B met** in this run: cutting link A costs interactive traffic 10–12 ms
  of silence, no packet lost (duplicated on both links); the 20 Mbit/s bulk
  flow does not dip. Plain WireGuard over link A loses everything after the
  cut (7 s of silence until the end of the run, bulk at 0).
- **Flapping link**: tresse loses nothing; plain WireGuard loses 37 % of the
  interactive packets.
- **Shared outage of both links for 1 s**: nothing can carry traffic; tresse
  resumes 20–65 ms after the links return, like plain WireGuard. Expected:
  path diversity does not help against a common cut (BRIEF section 5).

## After rate control (PR 9b)

Same CI bench, same netem scenarios, bulk offered at 20 Mbit/s. Bulk min /
mean in Mbit/s; interactive loss and perceived outage of the 50 Hz probe.

| Scenario | Mode | PR 9 bulk min / mean | PR 9b bulk min / mean | PR 9b interactive loss | PR 9b outage |
|---|---|---|---|---|---|
| burst-loss | tresse-null | 3–5 / 12–14 | 20 / 20 | 0.00 % | 13 ms |
| burst-loss | tresse-wg | 3–5 / 12–14 | 20 / 20 | 0.00 % | 15 ms |
| cut-a | tresse-null | — | 20 / 20 | 0.00 % | 15 ms |
| cut-a | tresse-wg | — | 20 / 20 | 0.00 % | 12 ms |
| trace-train | tresse-null | — | 17 / 20 | 0.00 % | 10 ms |
| trace-train | tresse-wg | — | 5 / 18 | 0.00 % | 10 ms |

Gate B still met (cut-a outage 12–15 ms). Steady, delay-jump and flap: 20 / 20.

**Not met: unbounded throughput.** In the namespace end-to-end test
(`tests/e2e/netns.sh`, 15/25 ms netem links, iperf3 unbounded) bulk reaches
41–43 Mbit/s against 101–117 Mbit/s at PR 9, and 7–29 Mbit/s after the
cut against 34–58. The window (2 × measured rate × (min RTT + 20 ms))
drops packets that PR 9 queued in the links; an inner TCP then grows more
slowly than the window can follow. Interactive traffic lost nothing under
that load (0 %, longest gap 0), where PR 9 had isolated losses. Next step
if this matters on real links: a BBR-style start-up gain until the
measured rate plateaus, measured with traces of real cellular links rather
than netem alone.
