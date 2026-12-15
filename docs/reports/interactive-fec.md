# Forward error correction of interactive flows

Branch `feat/interactive-fec`, ADR 0018.

## The code alone

`tresse-adapt` unit tests `random_losses_come_back_at_an_overhead_that_follows_them`
and `bursts_on_one_link_come_back_in_part`: 10 000 frames of 1 000 bytes
on one link, losses of frames and repairs alike (Gilbert-Elliott: random,
plus bursts lasting 3 packets on average), the sender following the
receiver's reports. Window 64 frames to send, 128 to receive.

| Losses on the link | Frames lost | Lost for good | Repairs per 100 frames |
|---|---|---|---|
| none | 0 | 0 | 6 (the floor) |
| 5 % random | 507 | 0 | 21 |
| 10 % random | 1 013 | 0 | 34 |
| 5 % random and bursts (about 10 % in all) | 996 | 38 | 37 |

What stays lost is bursts longer than the repairs a window holds. The
proptest `recovered_frames_are_exact` checks, for random seeds and losses
up to 20 %, that no frame is ever given back wrong or twice.

**CPU.** The 30 000 frames of the first test take 0.41 s in a release
build: about 14 µs per frame, encode, repairs and decode together.

## Over loopback, lossy paths

`tresse-proxy/tests/fec.rs`: client and PoP drivers, the UDP relay at both
ends, two loopback paths of 10 and 20 ms through an in-test link that
loses about 8 % each way (5 % random, bursts starting 1 % of the time,
3 packets long on average). The application sends for 3 s to an echo
server. "Round trip" counts the datagrams that came back, so it holds the
losses of both legs. Figures from five runs (debug build).

| Flow | FEC | Up | Round trip | Repairs per 100 frames |
|---|---|---|---|---|
| Video call: 1 000 bytes, 300/s each way, unmarked, random port | off | 89.5–93.2 % | 82.1–86.0 % | — |
| same | on | 99.3–100 % | 99.3–100 % | 25–39 |
| Call: 160 bytes, 50/s each way, DSCP 46 (duplicated on both paths) | off | 96.7–97.4 % | 95.4–96.7 % | — |
| same | on | 100 % | 100 % | 23–24 |
| Video call, one path cut from 1 s to 2 s, no other loss | off | 100 % | 100 % | — |
| same | on | 100 % | 100 % | — |

The unmarked flow was protected from its first datagram and kept it as
two-way and balanced. The losses left with protection were bursts in the
first 300 frames, before the first reports raised the repair rate.

**A link cut is repaired by reinjection, not by the code.** Striped
frames sent on the cut path before it is found suspect are reinjected on
the other (ADR 0013): the cut cost nothing with or without protection.

## Repairs give way on loaded links

`tresse-proxy/tests/stripe.rs`: two 4 Mbit/s paths (5 and 25 ms, 60 ms
tail-drop buffer), 6 Mbit/s of 1 200-byte datagrams echoed: two-way and
balanced, so protected.

| Repairs | Up | Round trip | Repairs sent | Repairs held |
|---|---|---|---|---|
| sent whenever due (first version, one run) | 72 % | 51 % | 997 | — |
| in spare room on any one path, or with the windows alone | 77–93 % | 56–65 % | 223–689 | 132–510 |
| in spare room only (no path queueing, half the windows together, 250 ms hold) | 100 % | 100 % | 28 | 507 |
| none (`fec = false`) | 100 % | 100 % | — | — |

Without the rules, the repairs pushed the links past their capacity; the
losses that followed raised the repair rate, which fed the losses: the
flow collapsed. With them, a flow near the capacity of the links gets
almost no repairs.

## Bench

**Criterion met in the loopback tests, not in the netem bench.** The
roadmap asks for the evidence "in the bench". The netem bench
(`bench/run.sh`) relays `iperf3 -u`, a one-way flow: judged one-sided, it
loses its protection after 32 datagrams. Measuring protection there needs
a two-way interactive source in the bench (an RTP-like echo), which the
next bench step (aggregated RTP flow) brings.

## Reproduce

```
cargo test --release -p tresse-adapt --lib fec -- --nocapture
cargo test -p tresse-proxy --test fec -- --nocapture
cargo test -p tresse-proxy --test stripe -- --nocapture
```
