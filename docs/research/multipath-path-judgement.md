# How other multipath protocols judge a path

Date: 2026-12-15. Question: tresse takes a path out of service when its
one-way delay rises 60 ms above its floor. In `tresse-sim` and in the core's
load grid (`tresse-core/tests/judgement.rs`), a queue filled by the
session's own striped traffic triggers it, and the load moved to the other
path fills that one in turn: a ping-pong. What do the others do?

## What they do

| Protocol | A path is failing when | Delay is used for | Unreliable traffic |
|---|---|---|---|
| MPTCP (Linux) | "Stale" after `stale_loss_cnt` (default 4) retransmission intervals without progress, data outstanding | Scheduling: minRTT, BLEST, ECF among subflows with room in their window | None (reliable only) |
| Multipath QUIC (RFC 10069) | QUIC's loss detection and PTO per path; a standby path is used on a PTO of the available one | Scheduling, left to implementations | Datagrams under each path's congestion control |
| MP-DCCP (RFC 9897), 3GPP ATSSS | Availability and RTT reported by the PMF; thresholds set by the operator per steering mode | Scheduling (SRTT scheduler: lowest RTT among available paths) | Congestion-controlled per path (CCID2, CCID5/BBR), which also estimates the path |
| Peplink SpeedFusion | Health checks unanswered; an optional latency cut-off, set by hand | Preference for low latency and loss | Redundancy ("WAN smoothing") recommended over cut-offs; a tight cut-off dropped healthy links |

## Lesson

- Failure is silence (no acknowledgement, no answer), never a delay rise
  alone. Where a latency cut-off exists it is a manual, conservative
  setting, and its known failure mode is ours.
- Delay steers the scheduler towards the faster path; it does not remove a
  path from service.
- Every path's sending is held to its congestion control, unreliable
  traffic included: the sender's own load does not fill the bottleneck
  buffer, so it does not read as a failing path.

## To measure for tresse (before choosing)

A. Suspect on silence only; a delay rise lowers the path's preference.
B. Striped traffic held to each path's window and pacing; the excess
   dropped at the ingress, as for bulk.
C. Room kept for control and feedback, so a full queue does not silence a
   healthy path.

Measured against the current rule on the load grid and the mobile model
(handovers raise the delay by 20 to 150 ms: the case the delay rule was
for).

## Sources

- MPTCP sysctl: <https://docs.kernel.org/6.16/networking/mptcp-sysctl.html>
- RFC 10069: <https://www.rfc-editor.org/rfc/rfc10069.html>;
  <https://github.com/quicwg/multipath/issues/293>
- RFC 9897: <https://www.rfc-editor.org/rfc/rfc9897.html>;
  <https://arxiv.org/pdf/1907.04567>; <https://arxiv.org/pdf/2106.15832>
- ATSSS: <https://arxiv.org/pdf/2302.05439>
- MPTCP schedulers: <https://arxiv.org/pdf/2511.14550>;
  <https://dl.ifip.org/db/conf/networking/networking2016/1570234725.pdf>
- Peplink: <https://forum.peplink.com/t/technical-notes-about-advanced-speedfusion-features-in-firmware-6-2-0/3205>;
  <https://forum.peplink.com/t/how-does-speedfusion-handle-intermittent-packet-loss-and-connection-flapping/4407>
