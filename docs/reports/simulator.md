# The simulator: first results

Date: 2026-12-15. PR 10f4, ADR 0020.

`tresse-sim` runs a client and a PoP relay engine over seeded links in
simulated time. The scenarios of the real-time quality tests (FEC,
striping, many flows) now run there, on several seeds each. Every number
below replays exactly:
`cargo test --release -p tresse-sim -- --include-ignored --nocapture`.

## What runs where

| Test | Simulator (exact) | Real time (smoke) |
|---|---|---|
| Unmarked video, mobile loss, FEC | 8 seeds, plus a 32-seed sweep | Loose: FEC helps, > 95 % up |
| Marked call, both copies lost | 8 seeds, ≥ 99.3 % each way | > 97 % |
| Link cut, protected or not | 2 seeds, ≥ 99.5 % | > 98 % |
| Striped flow over two capped paths | 4 seeds, jitter 0 to 1 ms | > 85 %, beats one path by 10 points |
| 256 flows at once | Clean links: all delivered, table bound held | Unchanged (release, proxy flow table) |

The real-time tests still check that the real pieces fit (capture, flow
detection, drivers, egress, sockets). A loaded CPU moves their numbers by
a few percent, so they no longer judge quality.

## Finding 1: the video target is missed on some seeds

Scenario: 1000-byte datagrams at 300 a second for 3 s, echoed, striped
over two paths (10 and 20 ms) with 5 % random loss and bursts (about 8 %
in all each way).

32 seeds, protected:

| | min | p10 | median | mean | runs under 98.5 % |
|---|---|---|---|---|---|
| Up | 97.5 % | 99.1 % | 100 % | 99.71 % | 1 of 32 |
| Round trip | 96.8 % | 98.1 % | 99.7 % | 99.37 % | 5 of 32 |

Repairs: 32.5 % of protected frames.

**Target not met.** The target is more than 98.5 % each way on every run.
The real-time test's failures were therefore not only CPU noise.

On the worst seed, 22 frames are lost between 633 and 873 ms: a cluster of
bursts on the 10 ms path, which carries three quarters of the flow (12 %
loss there). No repair was skipped for lack of room. The rate was too low:

- it follows the receiver's reports, one per 64 frames (about 213 ms);
- a cluster that lasts about as long is over before the rate rises.

Ways out, to weigh against overhead, which is already a third:

- reports more often while losses rise;
- a higher floor while the last reports showed bursts;
- repairs kept off the path that is losing.

Acceptance test: `known_video_meets_its_target_on_every_seed`.

## Finding 2: a protected striped flow can collapse with jitter

Scenario: two paths of 4 Mbit/s each way, 60 ms of buffer, 5 and 25 ms one
way; 6 Mbit/s offered, echoed and protected.

| Jitter | Seeds that hold (protected) | Without protection |
|---|---|---|
| 0 ms | 3 of 3 | 3 of 3 |
| 1 ms | 3 of 3 | 3 of 3 |
| 3 ms | 2 of 3 (seed 1: 91.4 % up, 77.2 % round trip) | 3 of 3 |
| 5 ms | 2 of 3 (seed 2: 90.9 % / 75.1 %) | 3 of 3 |

The failing runs send few repairs (121 in 3 s), yet each path tail-drops
about 370 datagrams.

A timeline of path states, sampled every 100 ms, shows the mechanism:

1. At 75 % load with jitter, a path's queue reaches its buffer (about
   60 ms).
2. The path is declared suspect on delay, and the striped flow moves to
   the other path.
3. That path overflows and is declared suspect in turn.
4. The ping-pong goes on until the end, with inversions.

Striped datagrams are not held back by the congestion window, so the
queues fill. The repairs only tip a system that is at its edge. This is
the likely cause of the striped test's failures in CI.

**This is a stability defect of the core.** Its fix belongs to path
judgement and striping, for example:

- not taking a self-inflicted queue for a failing path;
- holding striped traffic to the paths' windows.

It is not a threshold to tune in FEC. Acceptance test:
`known_striped_flow_collapses_with_jitter`.

## Finding 3: slow interactive flows pay one repair per frame

In the 256-flow scenario, each flow sends 20 datagrams a second. Their
frames are 50 ms apart, longer than `TAIL_REPAIR` (30 ms), so each frame
is a "tail" and gets its own repair: 640 repairs for 640 protected frames.

For such a flow (a game's state at 20 Hz, telemetry), protection doubles
the bytes. Voice at 50 packets a second (20 ms apart) is not affected.

Possible fix: a tail repair only when the flow's gap is unusual for it.

## Not covered by the simulator

- The proxy's capture and flow detection: scenarios set each datagram's
  mode and protection, as the proxy would.
- The driver's batching, flushes and offloads: next step, on paused tokio
  time.
- The CPU.
