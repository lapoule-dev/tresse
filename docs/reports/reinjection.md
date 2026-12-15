# Reinjection

Branch `feat/reinjection`, ADR 0013.

## In simulation

`tresse-core/tests/reroute.rs::bulk_in_flight_on_a_cut_path_is_reinjected`:
one bulk flow of 1 000-byte payloads every millisecond over two paths (10
and 30 ms one way); path 0 is cut after 2 s, then 2 s more.

| Stash | Reinjected | Missing among the 100 sent in the 100 ms after the cut | Delivered twice |
|---|---|---|---|
| none | 0 | 79 | 0 |
| `HOST_STASH` (1 MiB) | 80 | 0 | 0 |

Every payload sent more than 500 ms before the end arrived. The receiver
dropped the second copy of each reinjected payload whose first copy had
crossed after all.

The mobile matrix (`tresse-stream`) does not change: streams carry tagged
payloads, which the streams layer already resends itself.

## Cost per packet

`bench/profile.sh --check bench/profile-baseline.json`, with the stash on
as the hosts run it:

| Case | Before (PR 17) | Reinjection, first version | Final |
|---|---|---|---|
| core/bulk-1400-1path | 2 774 | 3 135 | 3 012 |
| core/bulk-1400-2paths | 2 848 | 3 214 | 3 092 |
| core/rt-160-dup | 5 244 | 5 542 | 5 266 |

The first version zeroed a 1 500-byte buffer at every flush, even with
nothing to reinject; it now returns at once. What remains on bulk is the
copy of the payload into the stash, about 240 instructions for 1 400
bytes.

Against the old baseline (2 615 for one path) this is +15 %, at the CI's
threshold. Against a full packet it is about 1 %: sealing a 1 400-byte
packet with WireGuard alone costs 18 372 instructions. The copy is the
design (the core cannot keep the caller's buffer), so the baseline is
updated to these figures rather than the copy removed.

## End to end (netem bench, CI)

The `bench` job of PR 17 (without the stash) and of PR 18 (with it), mode
`tresse-wg` (IP tunnel with WireGuard, where reinjection applies). Bulk
min / mean, Mbit/s:

| Scenario | Without | With |
|---|---|---|
| cap-cut-a | 3 / 12 | 4 / 12 |
| cut-a | 20 / 20 | 20 / 20 |
| flap | 20 / 20 | 20 / 20 |
| loss-both | 1 / 2 | 2 / 3 |

No measurable difference. The same two runs differ as much on scenarios
reinjection does not touch: `cap`, `tresse-null` went from 13 / 14 to
24 / 28.

These scenarios do not isolate what reinjection fixes:
- `cut-a` is not capped, and the bulk flow stays at the bench's 20 Mbit/s;
- `cap-cut-a` is limited by the tunnel's TCP over a single remaining
  capped link;
- `loss-both` loses packets on paths that stay in service, where only
  NACK-driven retransmission would help.

A scenario that does isolate it needs a cut under a flow that fills both
links, with the receiver's TCP retransmissions counted. That is left for
the bench work on aggregated QUIC and RTP flows.

## Not measured yet

- A 3-path mobile run with unreliable bulk (only streams are simulated
  there today).
