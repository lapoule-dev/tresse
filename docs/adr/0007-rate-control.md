# 0007 — Per-path rate control of bulk traffic

Status: accepted (PR 9b).

## Context

Until PR 9 the scheduler sent bulk on the path of lowest completion time
without any limit. Two misses followed (`docs/reports/e2e-linux.md`,
`docs/reports/gate-b.md`):

- the sockets filled up under a saturating transfer, and interactive
  packets were lost in the same queues as bulk;
- a bulk flow stayed pinned on a link losing a burst of packets
  (bulk under `burst-loss` averaged 12–14 Mbit/s of 20).

The core must stay `no_std`, without allocation or floating point
(ADR 0003), and time is passed in.

## Decision

- **A window per path, for bulk only.** `cwnd = cwnd_gain × bandwidth ×
  (min RTT + feedback interval)`, at least `min_cwnd` (256 KiB). The
  bandwidth is the maximum of the delivery rates the peer reported in
  `PATH_STATUS` over `bandwidth_window` (2 s, 1 s since PR 10b: see ADR 0009); the min RTT is the minimum
  over `min_rtt_window` (10 s). The feedback interval is added because
  bytes are acknowledged by `PATH_STATUS`, not per packet. `cwnd_gain = 2`
  lets the rate exceed the last measure and find the capacity. This is the
  model of BBR without its phases.
- **Interactive and control traffic never ask the window.** They count in
  the bytes in flight, so they lower what bulk may send, never the reverse.
- **No queue in the core.** A bulk packet that fits no window is refused
  with `SessionError::Congested`; the driver drops it and counts it
  (`Stats.congested`, shown by `tresse-ctl`). The inner TCP sees a loss
  and slows down: the drop is the feedback. The flow stays pinned; it is
  not moved to a worse path because its own path is busy.
- **Acknowledgement every 16 data packets** (`ack_every`), besides the
  20 ms cadence. Without it, a path with a sub-millisecond RTT freed its
  window only every 20 ms and an inner TCP collapsed to 2–4 Mbit/s in the
  namespace test.
- **Bulk leaves a lossy path.** A pinned flow moves, whatever the flowlet
  gap, when its path loses more than `LOSS_MOVE` (10 %) and another usable
  path loses less than half as much; that path is then excluded from the
  choice. The completion time also divides by `1 − loss`.

- **Reordering is not loss.** A packet overtaken by later ones is declared
  lost only once it is also older than 9/8 of the smoothed RTT (QUIC's time
  threshold), besides the 3-packet threshold. Under netem with 2–3 ms of
  jitter, the packet threshold alone counted 20–28 % of reordered packets
  as lost on loss-free links; with loss-based rerouting, that sent bulk
  back and forth between paths and cut its rate to 14.5 Mbit/s in the CI
  namespace test (116 Mbit/s at PR 9).

- **Start-up.** The floor is 256 KiB, one bandwidth-delay product of
  35 Mbit/s at 60 ms, and the receiver measures its delivery rate over
  40 ms. With a 64 KiB floor and a 100 ms measure, the window lagged the
  inner TCP's slow start: TCP met a drop near 17 Mbit/s (64 KiB over a
  30 ms RTT) and Cubic took seconds to climb back; bulk averaged
  14.5 Mbit/s over 3 s in the CI namespace test.

- **Start-up gain (BBR's STARTUP, adapted).** tresse does not originate
  bulk: it relays an inner sender (TCP) that doubles its rate every RTT in
  slow start, while the delivery rate the peer measures arrives about two
  RTTs late. With a gain of 2 the window fell behind and refused packets,
  which TCP read as congestion. Each path therefore starts with a gain of
  4 (`startup_gain_pct`, BBR uses 2.89 for a sender it controls) and
  drops to 2 once the bandwidth estimate stops growing by 25 % over three
  rounds, or when loss exceeds 2 % (BBRv2). A round lasts min RTT + one
  feedback interval. Only rounds where bytes in flight reached half the
  window count: an idle or self-limited sender says nothing about the
  link. A path back in service, or whose estimate grows again by 25 %,
  re-enters start-up.

## Consequences

- Memory stays bounded: a few integers per path, no queue.
- During start-up a link's buffer can hold up to about three
  bandwidth-delay products of bulk before the plateau is detected: a
  short burst of queueing delay for bulk, never for interactive traffic,
  which is duplicated on the best paths.
- A path that bulk left is still measured by interactive duplicates and
  feedback; its loss estimate decays only through those. A path that
  carries nothing at all keeps its last loss estimate until it does.
- Dropping at the ingress is a tail drop with a queue of one window. An
  AQM (CoDel-like) over a driver-side queue is left for later if the bench
  shows bufferbloat or TCP oscillation.
- `ack_every` costs about one 40-byte frame per 16 packets of the reverse
  direction.
