# Gate A — rerouting in simulation

Date: 2026-12-13 · Measured at PR 4 (`feat/session`) · Reproduce: `cargo test -p tresse-core --test reroute -- --nocapture`

## Set-up

Two sessions (client and PoP) of `tresse-core`, joined by a deterministic simulator in 1 ms steps (`crates/tresse-core/tests/sim`). Real encoding, MAC sealing and authentication on every datagram.

| Path | One-way delay | Carrier |
|---|---|---|
| 0 ("Wi-Fi-like") | 10 ms | 208-01 |
| 1 ("cellular-like") | 30 ms | 208-10 |

Default path configuration: feedback every 20 ms while data flows, suspect after 3 feedback intervals of silence.

## Results

| Scenario | Measured | Target (BRIEF §1) | Met |
|---|---|---|---|
| Interactive (160 B every 20 ms, both directions), path 0 cut | Largest gap at the receiver 20 ms, the nominal interval: **0 ms added outage**; no interactive packet lost; each delivered once | Perceived outage < 200 ms; rerouting < 50 ms | Yes |
| Interactive duplicate with two paths on one carrier and one on another | Duplicate always on the other carrier | Never count two paths of one carrier as independent | Yes |
| Bulk (1,000 B every ms, one flow), path 0 cut, feedback 20 ms | Flow restored on path 1 **91 ms** after the cut; largest gap 82 ms | < 1 RTT of the replacement path (60 ms) after detection | Yes after detection; see below |
| Same, feedback 10 ms | Restored **71 ms** after the cut; largest gap 62 ms | as above | Yes after detection |
| Both paths cut for 5 s, then restored | Session alive; traffic delivered again **10 ms** (one delay) after the links return | Sessions alive; rate regained < 1 s | Yes |
| Amplification | A responder never sends more than 3× what it received before validation (property test over random histories) | No amplification possible | Yes |

## Reading the bulk figures

The 91 ms break down into: 10 ms of packets still in flight on the cut link, then 3 × 20 ms of silence before the path is declared suspect, then 30 ms for the first packet to cross the replacement path. The switch itself happens at the moment of suspicion, so the brief's bulk target, under one RTT of the replacement path after detection, is met.

Measured from the cut itself, bulk rerouting takes 71 to 91 ms, which is **above 50 ms**. Two more facts:

- Packets in flight on the dead path are lost: reinjection is out of the MVP (BRIEF §12, M2). The application's transport retransmits them.
- Detection time is set by the feedback cadence. Two levers, not applied yet:
  - feedback every 10 ms while active, which doubles feedback traffic;
  - sender-side detection from the age of unacknowledged packets (`Path::oldest_in_flight_age`), a research item.

For interactive traffic the question does not arise: duplication on two carriers masks the loss of a path entirely.

## Defects found by these simulations and fixed in this PR

- A dead path came back to `Active` once it became idle, because the silence threshold rose from 60 ms to 3 s. Now a path leaves `Suspect` or `Standby` only after receiving a packet.

## Decision

Gate A passes for interactive traffic and for the safety criteria. Bulk rerouting is bounded by the feedback cadence, as designed. Proceed to phase B, and re-measure under `netem` in PR 9 (gate B).
