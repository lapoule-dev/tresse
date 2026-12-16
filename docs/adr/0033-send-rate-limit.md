# 0033 — Send rate limit

Status: accepted
Date: 2026-12-16

## Context

The cloud provider hosting a PoP sent a policy-violation notice for
"denial of service": the VM sent a sustained 37 to 49 thousand UDP packets
per second to one address, a bulk download through the tunnel. Nothing was
wrong with the traffic, but providers police the packet rate of a VM, and
a tunnel that fills a fast path with full-size datagrams looks like a flood.
A `tc` cap exists for Linux (`packaging/pop/pop-rate.sh`) but not on macOS,
and it is outside the program.

## Decision

- **A token bucket in the driver's send path**, counted in datagrams
  (`tresse_io::SendLimit`, `Driver::with_send_limit(pps)`). Burst is 100 ms of
  the rate, at least 32 datagrams. Off unless set; `0` is off.
- **Over the limit a datagram is dropped**, not delayed or queued. The engine
  sees a loss and the sender's congestion control slows down; no queue grows.
  Drops are counted in `Stats::udp_limited`, shown in the client's status
  line and metrics, and logged at powers of two.
- **Control datagrams are exempt** (kind `Control`, low nibble of the first
  byte): acks, probes and handshakes keep flowing, so the cap cannot starve
  the feedback that reduces the load.
- **The PoP applies it to every session**: `max_pps = 10000` by default (about
  110 Mbit/s of full packets), `0` disables it, and a `[[device]]` may
  override it with its own `max_pps`.
- `pop-rate.sh` stays: the kernel cap and this one are independent.

## Consequences

- It counts datagrams, not bytes: small packets use the budget as full ones
  do, and a GSO batch counts as its datagrams.
- It drops rather than delays, so a sender above the cap sees loss; the
  congestion control settles near the cap, with some loss on the way.
- Control is exempt, so a flood of control datagrams is not limited; the
  engine paces them itself.
- The limit is per session, not global: ten sessions at the default can send
  ten times the cap. A global limit would need shared state across shards.
- Nothing in the I/O-free crates changes.
