# 0013 — Reinjection of unreliable payloads

Status: accepted (PR 10c5).
Date: 2026-12-15

## Context

BRIEF section 4b: "every unacknowledged packet of a suspect path is resent
at once on the best other path. Receiver-side deduplication makes this
safe." Until now only the streams layer (ADR 0009) did this, for its own
reliable payloads. Everything else, the IP tunnel's packets and the UDP
relay to come (QUIC, RTP), was lost with its path (gate A report): in
simulation, about 80 bulk packets per cut, which the application's
transport recovered a retransmission timeout later.

The core is sans-io and has no allocator (ADR 0003). It cannot keep a
reference to the caller's buffer, so resending needs a copy.

## Decision

- **A stash in the session**: a byte ring of copies of bulk payloads
  (`Bulk` and `Stripe`), over storage the host provides (`StashBuf`: a
  fixed array, or `Box<[u8]>` where there is an allocator). Its size must be
  a power of two; any other size, and the default `NoStash`, keep nothing.
  Old entries are overwritten. A handle that has been overwritten is
  refused, never misread.
- **Each sent record carries its handle.** When a path goes suspect, its
  in-flight records are set aside (host-load report). When the session
  gives them back to another path that is in service and was heard
  recently, the handles of those sent within `reinject_max_age` (250 ms)
  are queued. Each payload is then sent on the path `pick_bulk` chooses,
  with its original `global_seq` and the `DUPLICATE` flag. The receiver
  delivers whichever copy arrives first.
- **No waiting for room.** A reinjected payload that finds no room is
  dropped. The sender's transport resends it, as it would have done without
  reinjection.
- **Interactive traffic is not stashed.** It already goes on two paths, and
  a copy that arrives late is worth nothing to it.
- **Sizes.** `HOST_STASH` is 1 MiB, the last 150 ms of a session sending
  50 Mbit/s: the time to declare a path suspect and get its packets out
  again. The Linux driver uses it. An iOS packet tunnel (50 MiB ceiling) or
  an embedded build chooses its own size, or none.

## Consequences

- In simulation, no bulk payload is missing after a path cut (80
  reinjected); without the stash, 79 of the 100 sent around the cut are
  lost.
- The copy costs about 240 instructions per 1 400-byte packet: +15 % on the
  core alone, about 1 % of a packet's total cost with WireGuard. The profile
  baseline is updated, with the reason in `docs/reports/reinjection.md`.
- At the PoP, 1 MiB per session: 100 MiB for 100 sessions, to account for
  in the VM's size.
- Reinjection after a loss on a path that stays in service (NACK-driven
  retransmission, BRIEF 4b) is not done: it needs a deadline per class and
  is a separate item.
