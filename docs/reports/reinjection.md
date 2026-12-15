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

## Not measured yet

- End to end: a TCP download in the IP tunnel across a cut in the netem
  bench (gate B), with and without the stash. CI runs the bench on this
  branch; the comparison needs a run with the stash off.
- A 3-path mobile run with unreliable bulk (only streams are simulated
  there today).
