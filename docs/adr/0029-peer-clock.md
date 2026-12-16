# 0029 — The peer's clock, read from the packets

Status: accepted. Follows the "next" of ADR 0023.

## Context

Delays one way are measured between two clocks that are not synchronised
and drift apart (ADR 0023). The question was whether control messages
should carry each device's clock so that the offset and the drift can be
known rather than only bounded.

## Finding

They already do. Every header carries its sender's time (`ts_tx_us`), and
`PATH_STATUS` echoes our timestamp with the time the peer held it
(`echo_ts_us`, `echo_delay_us`). A status that comes back on the path it
describes therefore gives the four timestamps of an NTP exchange (RFC 5905
section 8): `t1` ours at sending, `t2 = t3 - held` the peer's at
reception, `t3` the peer's at answering (the header of the status), `t4`
ours at hearing. No change to the wire format.

## Decision

- `tresse_core::clock::PeerClock`, one per session, fed by those
  exchanges. Offset: `t2 - t1` less half the round trip.
- **Clock filter** (RFC 5905 section 10): of each 10 s period, only the
  exchange with the shortest round trip is kept; it carries the least
  queueing, which is what makes the two directions unequal.
- **Skew**: the slope between two kept points 5 to 10 minutes apart,
  in parts per billion. Moon, Skelly and Towsley (INFOCOM 1999) fit a
  line under every sample by linear programming; two filtered points are
  the version that fits a fixed memory, integers only.
- **It measures; it corrects nothing.** Trace record `CLOCK` (kind 10)
  every 10 s, decoded by `tools/wireshark/tresse.lua`; `clock_skew_ppb`
  in `tresse_status`; `tresse_peer_clock_skew_ppb` in `tresse-ctl
  metrics`. The offset lets a reader put the two ends' traces on one
  time axis.

Statuses that waited through a host pause, or that describe another path
than the one they came on, are left out.

## Measurements

`crates/tresse-sim/tests/delay.rs`, two paths (10 and 20 ms), striped
traffic and a call:

| Skew set | Run | Skew read |
|---|---|---|
| +500 ppm | 5 min | 500 000 ppb |
| −500 ppm | 5 min | −499 996 ppb |
| +50 ppm | 45 min | 50 000 ppb |
| −100 ppm | 45 min | −100 000 ppb |

Unit tests: offset found within 50 µs through queues on the way out; the
32-bit timestamps' wrap (71 minutes) followed.

## Limits

- The offset is wrong by half the difference between the two directions'
  shortest trips: a cellular link slower up than down by 20 ms gives
  10 ms of error. The skew does not suffer from it as long as that
  difference stays put; a route change between the two points shows as
  skew until the baseline moves past it (10 minutes at most).
- Over a baseline of 5 minutes, 1 ms of change in asymmetry reads as
  3.3 ppm.
- The simulator's links are symmetric and its queues short at the
  filter's scale: the table above is the best case. Real figures are to
  come from devices.

## Why no correction yet

The 10 s floor of ADR 0023 already bounds the error of a 100 ppm crystal
to 1 ms, against a guard of 30 ms, and the drift tests pass at 500 ppm.
Removing the skew would allow a longer floor window (a standing queue
older than 10 s is forgotten today); whether that is worth a dependence
on this estimate is to be decided on skews and asymmetries measured in
the field, which this record makes visible.
