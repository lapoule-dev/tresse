# 0025 — A trace of the session's decisions, in the core

Status: accepted. First slice of the metrology plan of
`docs/research/network-core-hypotheses.md` (section 6).

## Context

Delivery figures say that something is wrong, not what. Whether a striped
payload waited for window, for pace, for the queue guard, or because the
scheduler preferred to wait for another path can only be told from inside
the session, at the instant of the decision. The same record must be
readable in the simulator, on a Linux PoP and on a phone, or a number seen
in one place cannot be compared with one seen in another.

## Decision

The session keeps a ring of fixed 16-byte records (`tresse_core::trace`):

```
t_us: u32   low 32 bits of the recording host's clock, microseconds
kind: u8
path: u8    0xFF for an event of the session
a: u16, b: u32, c: u32   per kind
```

Stored little-endian. The kinds of this slice:

| Kind | Name | When |
|---|---|---|
| 1 | path state | a path changes state: from, to, its queue delay, its threshold |
| 2–5 | path samples | every 100 ms per path: estimate, in flight, flags (in service, window, queue guard, pace), loss, RTT, delays both ways, stripe window, pacing rate |
| 8 | refusal | a striped payload found no path: backlog and, per path, why (out of service, window, queue guard, pace, free and passed over) |
| 9 | ECF wait | the scheduler waited for the fast path: which, backlog, RTT difference |
| 10 | peer clock | every 10 s: the peer's clock minus ours, its skew in ppb (ADR 0029) |
| 11 | path MTU | the largest datagram a path is given changed: new and old limit, falls to the base (ADR 0032) |
| 15 | host pause | the host was descheduled: for how long |

Refusals and ECF waits are recorded once a millisecond at most. The other
kinds of the plan (bandwidth samples, delay rebase, loss, reinjection, FEC,
reorder, underlay events) are not written yet; their numbers are reserved.

The trace is off by default. The caller sets a mask of kinds and drains the
ring (`Session::poll_trace`) after the calls that feed the session; what it
leaves too long is overwritten and counted. Recording reads no clock,
formats nothing and allocates nothing: the crate stays `no_std` without
`alloc`.

The plan proposed a `Probe` trait as a type parameter of the session. A
ring the session owns was chosen instead: it follows the crate's rule (the
core returns what happened, the caller carries it out), and adds no type
parameter to every user of `Session`. The cost is 4 KiB per session (256
records), whatever the mask.

## Measured

Cost with the trace off, `tresse-bench micro`, ns per packet, before → after:
bulk on one path 214 → 215, on two paths 222 → 222, duplicated interactive
318 → 328 (+3 %, above the ±2 % the plan set; one run each, not repeated).

`crates/tresse-sim/tests/trace.rs`, 20 Mbit/s at 10 ms and 5 Mbit/s at
60 ms with 3 ms of jitter, 30 s. Share of the refusals in which each path
gave each reason:

| Offered | Path | Out of service | Window | Queue guard | Pace | Free and passed over |
|---|---|---|---|---|---|---|
| 19 Mbit/s | fast | 0 % | 7 % | 12 % | 77 % | 2 % |
| 19 Mbit/s | slow | 8 % | 17 % | 11 % | 32 % | 29 % |
| 22 Mbit/s | fast | 0 % | 1 % | 5 % | 92 % | 0 % |
| 22 Mbit/s | slow | 0 % | 5 % | 5 % | 53 % | 34 % |

At 22 Mbit/s offered, a third of the times a payload was refused, the slow
path had room and pace and was left idle to wait for the fast one. That is
the review's hypothesis H2 (ECF over-estimates the fast path's rate) read
directly, and the figure a change to ECF must move.

The same seed gives the same trace, byte for byte; no record is lost when
the ring is drained after each call.

## Next

- The remaining kinds, in the path (bandwidth sample, delay rebase, loss)
  and in the relay (ingress drops, FEC, reorder).
- Export: pcapng with a Wireshark dissector, JSON and Prometheus, and a
  drain through the C interface for the phone.
