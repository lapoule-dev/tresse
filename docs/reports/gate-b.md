# Gate B — rerouting under netem (PR 9)

Produced by `sudo bench/run.sh <bin-dir> <out-dir>` (one command), in CI on every pull request (job `bench`, report in the job summary and as an artifact).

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
- The CI run under netem (15 and 25 ms links, burst loss, delay jump, train
  trace) is the reference for gate B; its table is added below once merged.
