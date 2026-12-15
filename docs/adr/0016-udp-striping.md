# 0016 — Striping one relayed UDP flow over every path

Status: accepted (PR 10d2).
Date: 2026-12-15

## Context

A relayed UDP flow (ADR 0014) in the `Bulk` class keeps to one path at a
time (flowlets): it never goes beyond its best link, and each flowlet
switch reorders it. QUIC, HTTP/3 and video calls are single flows that
need more than one link on a train. Tagged payloads (ADR 0009) already
spread over every path, but they are reliable: QUIC recovers its own
losses, and a late retransmission is worth nothing to media.

## Decision

- **Per-payload path choice in the core** for the `Stripe` class sent
  untagged: each payload goes to the path where it would arrive first
  (half the smoothed RTT plus the time to drain what is in flight at the
  path's rate, weighed by its loss), among the paths with room; a path
  back in service takes its probe of real data. No room anywhere: the
  payload is dropped and the flow's own transport slows down. Striped
  payloads are stashed and reinjected like bulk ones (ADR 0013).
- **A path that shows no queue is credited at least the default rate**
  (10 Mbit/s) when choosing for a striped payload. Its measured rate
  only says what it was given: judged on it, a path that got little stays
  unused while another overflows. Once it queues (latest RTT above the
  minimum by more than a quarter of it and 5 ms), its measured rate holds.
  Bulk and tagged choices are unchanged.
- **A sequence number per flow and direction** in the relay frame (2
  bytes), and a mode (bulk, stripe, real-time) in place of the real-time
  bit. The client stripes every relayed flow that is not real-time
  (`[udp] stripe = true`, the default); the PoP answers each flow in the
  mode it arrives in.
- **A reorder buffer per striped flow at the receiving end** (client for
  replies, PoP before its socket), in `tresse-adapt::reorder`: `no_std`, no
  allocation, 512 slots, time passed in. A datagram that comes early is
  held until the gap before it fills or a wait expires; the gap is then a
  loss and what is held goes on, in order. A datagram whose gap was given
  up is handed over at once.
- **The wait follows the measured lateness, never a constant.** Each gap
  that fills is a sample: how long the datagrams after it were held. That
  is the delay gap of the paths plus their queueing and jitter, as the
  receiver sees it. The estimate takes a larger sample at once and decays
  by a sixty-fourth of the difference on a smaller one, and by a
  sixty-fourth on each gap given up; a datagram arriving after its gap was
  given up is a sample too. Wait = estimate + a quarter + 1 ms, between
  2 ms and 200 ms; 20 ms before any sample.

## Consequences

- A striped flow carries the sum of the links: 38.3 Mbit/s offered over
  30 + 15 Mbit/s links in simulation, all of it delivered, against
  29.3 Mbit/s for the same flow in `Bulk`.
- Over two 4 Mbit/s loopback paths of 5 and 25 ms, 6 Mbit/s offered: all
  datagrams delivered both ways in six runs out of six, none out of order
  at the application; about 40 % of them were held for order. Without the
  default-rate credit, a third of the datagrams were lost in some runs:
  the slower path, judged on its keepalives, stayed unused.
- Reordering costs latency only to the datagrams behind a gap: up to the
  wait when the gap is a real loss.
- The roadmap's bench criterion names an aggregated QUIC flow. The bench
  measures a UDP flow of fixed rate (`iperf3 -u`, mode `udp-wg`); a QUIC
  flow needs a QUIC implementation in the bench, a new dependency to
  agree on first.
- Real-time flows stay duplicated, not striped. Striping them with
  cross-path repair is 10f.
- **Path probes are never captured.** A UDP datagram or TCP opening with
  a TTL (hop limit) under 32 stays in the IP tunnel: relayed, it would
  leave the PoP with a fresh TTL and traceroute would show no hop. In the
  tunnel, the PoP's kernel decrements it and answers with ICMP. This
  applies to the TPROXY rules, the user-space TCP capture and the UDP
  relay alike. ICMP itself, and every protocol other than captured TCP
  and UDP, always goes through the tunnel and the PoP's NAT.
