# 0009 — Reliable streams over tagged payloads

Status: accepted (PR 10b).
Date: 2026-12-14

Supersedes the bandwidth window of ADR 0007 (2 s): 1 s, see Decision.

## Context

Two things are true of tresse today.

First, one application TCP connection uses one path at a time: bulk is
pinned per flow (ADR 0007). Splitting its packets across paths of different
delays reorders them, and the end-to-end TCP takes the reordering for loss.
A receiver reorder buffer would have to hold packets for as long as the
paths' delays differ, and the end-to-end TCP would pay that wait.

Second, losses on the radio still reach the end-to-end TCP. tresse moves a
flow away from a lossy path, but it does not repair what was lost.

BRIEF section 4c plans the remedy: terminate TCP at the client and at the
PoP (split proxy), and carry the bytes between them in tresse streams built
for unstable links. The user asked for this before the iOS phase.

BRIEF question Q27 asks to evaluate an existing QUIC stack first.

## Decision

**A dedicated stream protocol, not QUIC.** This departs from Q27, decided
with the user, for these reasons:

- `quinn-proto` and the other Rust QUIC stacks run one path per connection.
  tresse chooses the path packet by packet and repairs losses on another
  path. Carrying QUIC over a tresse session would hide each packet's path
  from QUIC's loss detection and rate control.
- They need `std` and `alloc`. The core must stay embeddable (ADR 0003)
  and, where measurements justify it, loadable in a kernel.
- The freeze through outages and "a loss is not congestion" are per-path
  decisions. They belong where the paths are.

**Split of responsibilities.**

- `tresse-core` gains *tagged payloads*.
  - `Session::send_tagged` sends a payload on the path where it would
    arrive first, among the paths with room in their window, their pace and
    their history.
  - `Session::poll_outcome` reports the payload acknowledged or lost. The
    acknowledgements are the existing `PATH_STATUS` frames.
  - A path that leaves service gives back everything it carried, at once,
    without counting it as congestion.
- `tresse-stream`, a new crate, is `no_std` without `alloc`. It decides what
  each payload carries and repairs losses.
  - Byte streams are multiplexed, with `OPEN`, `DATA`, `CREDIT` and `RESET`
    frames.
  - Opening needs no round trip: `OPEN` travels with the first bytes, and in
    every payload of the stream until acknowledged.
  - Exact per-byte bitmaps record what was acknowledged, what must be sent
    again and what was received. No pattern of loss or reordering can make
    a stream forget a byte.
  - Flow control is by credit. Buffers come from the caller.
  - Order is restored by stream offset, so there is no reordering timer. A
    retransmission concerns only its own stream.
- The TCP proxy (PR 10c) and the UDP relay (PR 10d) sit above. On Linux,
  TCP is captured by kernel transparent redirection (TPROXY), and the
  kernel's own TCP terminates the connection. A user-space TCP stack
  (smoltcp) is used only where nothing but packets is available (iOS).

**Pacing of tagged payloads, BBR-style.**

- Start-up paces at 289 % of the bandwidth estimate. Until that estimate
  means anything, the floor is the window floor per RTT.
- Start-up is followed by a drain, then a cycle of eight phases of one
  minimum RTT each: 125 % once, 75 % once, 100 % six times.
- A timer that wakes the sender late does not lower the rate: a payload the
  pace had refused goes on from where the pace stood, for up to one
  feedback interval. Before, each late wake-up lost its time for good; the
  link then carried less than the pace, the shortfall became the next
  bandwidth estimate, and the rate ratcheted down on an idle link (137 to
  9 Mbit/s in 5 s over loopback; in simulated time, 1.9 of 50 Mbit/s with a
  sender woken every 5 ms, 48.7 with the catch-up). Striped datagrams
  (ADR 0021) do not catch up: tried, it made three simulator tests fail.
- Without pacing, the whole window left at once. The bottleneck queues
  overflowed, and the queueing delay made paths suspect.

**Re-evaluation of paths.**

- **Shadow copies.** A path back in service, or suspect, receives copies of
  tagged payloads also sent on another path. The receiver keeps the first
  copy by `global_seq`, so nothing waits on the copy. The path then gets
  feedback at the fast cadence and is re-evaluated in a few feedback
  intervals. Without data, its peer reports once per second (the idle
  cadence), and the path stayed out of service for seconds.
- **Real data as a probe.** When no path is proven, a warming path carries
  a small probe of real data (`probe_bytes`, 16 KiB).
- **Fresh measurements after an outage.** When a path returns to service,
  its loss rate, bandwidth and minimum RTT are measured again. They were
  measured on another cell or before a handover.
- **Following a fall of capacity.** When a queue builds (the last RTT
  exceeds the minimum by half the minimum, or by two feedback intervals)
  while the link delivers less than the estimate, the bandwidth estimate
  follows the delivery rate down. It falls by at most a quarter per sample.

**No `should_leave` for tagged payloads.** Losses of tagged payloads are
repaired, so a lossy path still adds capacity. The loss factor of the
completion time already weighs it down.

**Urgent head resends.** A payload that resends the head of a stream
blocks the receiver. The stream marks it urgent, and
`Session::send_tagged_urgent` sends a copy on the next best path with room.
One more loss then does not cost another round trip. Redundancy stays
limited to those resends.

**Bandwidth window of 1 s** instead of 2 s, for every path: cellular
capacity moves within a second.

**Rejected: keeping a path that is suspect only because its delay jumped.**
Such a path still delivers, but it holds the head of the stream for its
whole delay jump. Giving its payloads back measured faster: 13 % less stall
time. The evaluation and its measurements are in
`docs/research/alternatives-evaluation.md`.

## Consequences

- One stream uses every path at once. Simulation results:
  - links of 30 and 15 Mbit/s: 43.8 Mbit/s of payload, no loss after
    start-up;
  - three unstable mobile links: more than the best single link would give
    even if used perfectly. Stalls stay under about a second while a link
    works, but there are frequent ones of 200–300 ms: about one round trip
    per lost head of stream (`docs/reports/streams.md`).
- End-to-end semantics change for proxied TCP. The client acknowledges data
  before the server has it. This is opt-in per destination and documented
  with the proxy (PR 10c).
- The pacing and re-evaluation rules apply to tagged payloads only. Bulk IP
  packets keep the window of ADR 0007 until the proxy carries TCP. The
  shorter bandwidth window applies to them too; the `netem` bench of ADR
  0007 has to be run again.
- A `Session` and a `Streams` hold their tables inline: the tag table, and
  in the session one outcome ring per path. Callers box them.
- Kernel readiness stays a property of the core: no allocation, no
  recursion, bounded stack use. A kernel module is not planned. Batched
  system calls, UDP segmentation offload and a PoP sharded per core come
  first.

## Note: correspondence with MPTCP

Not a decision to support MPTCP. The table records that stream semantics
can host a terminated MPTCP connection later (an MPTCP ingress at the PoP,
or between PoPs, BRIEF section 7) without changing the frame format.

Translation happens only by terminating MPTCP: its data-level byte stream
becomes one tresse stream. Packets are never rewritten one by one, and
MPTCP subflows are not carried inside tresse paths, which would stack two
congestion controls and two reorderings.

| MPTCP | tresse |
|---|---|
| Connection (data-level byte stream) | Stream |
| Data sequence number (`DSS` mapping) | Stream offset |
| Destination of the connection | `OPEN` destination (from an explicit proxy request, such as SOCKS) |
| Subflow | No one-to-one counterpart: the scheduler chooses paths per payload |
| `MP_PRIO` backup subflow | Path preference (standby); not a per-stream property today |
| `ADD_ADDR` / `REMOVE_ADDR` | Path opened or closed at session level |
| `DATA_FIN`, one per direction | `DATA` with `FIN`, one per direction (half-close) |
| `MP_FASTCLOSE`, TCP reset | `RESET` with a code |
| Receive window at data level | `CREDIT` |

Gaps, if an MPTCP ingress is built: a per-stream hint for backup-only
paths would be needed to honour `MP_PRIO`, and an MPTCP client reaches
arbitrary destinations only through an authenticated explicit proxy.

## Note: ideas to take from Multipath QUIC

QUIC was not adopted (Decision). Multipath QUIC, now RFC 10069 ("Managing
Multiple Paths for a QUIC Connection", Standards Track, November 2026),
still solves problems tresse has. It leaves scheduling to implementations,
so it constrains nothing in the scheduler. Ideas to evaluate, none decided:

| Multipath QUIC | tresse today | Idea |
|---|---|---|
| `PATH_ACK`: acknowledgements name a path and travel on any path | `PATH_STATUS` already names its path and may arrive on any path | Nothing to change: same design |
| `PATH_ABANDON`: closes a named path, with an error code, from any path | `CLOSE` carries a reason, not a path id | Close a path from another one when its own return direction is dead; give closures a code |
| `PATH_STATUS_BACKUP` / `PATH_STATUS_AVAILABLE`: an endpoint tells its peer which paths to use only as backup | No peer-signalled preference | Let a node mark a path backup-only: metered cellular, a lender's cap, battery. Also fills the `MP_PRIO` gap of the MPTCP note |
| `MAX_PATH_ID` and `PATHS_BLOCKED`: credit on path identifiers, raised as paths are retired | `path_id` is a `u8`, never reused in a session (ADR 0008); 256 openings at most | A path-id credit with retirement, or a wider id, before long sessions with frequent hot-plug or mesh routes hit the ceiling |
| Connection IDs per path, changed on migration | Path id in clear in the header | Evaluate per-path identifiers that an observer cannot link across paths and rebindings, with the rotating identifiers of BRIEF section 4d |
| Separate packet number space per path | `path_seq` per path | Nothing to change: same design |

Source: [RFC 10069](https://www.rfc-editor.org/rfc/rfc10069.html).
