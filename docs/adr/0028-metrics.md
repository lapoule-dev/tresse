# 0028 — Metrics and the trace out of a running client

Status: accepted. Point 7 of the plan of
`docs/research/network-core-hypotheses.md`; uses the trace of ADR 0025 and
the capture format of ADR 0027.

## Context

ADR 0025 put a trace in the session and ADR 0027 made it readable, but only
the simulator could take it out. To check the algorithms where the product
runs — a Linux client on a train, an iPhone — the same figures have to come
out of a running tunnel, by means every platform already has.

## Decision

- **The driver keeps the trace.** It drains the session's ring each time it
  flushes, into a queue of 4096 records (`tresse_io::TRACE_KEEP`, 64 KiB);
  the oldest go first and are counted. `DriverHandle::trace(mask)` chooses
  the kinds, `DriverHandle::take_trace()` takes the records and the count
  lost. Off by default: nothing is kept until a mask is set.
- **The C interface hands the records over as they are**: `tresse_trace(t,
  mask)` and `tresse_trace_drain(t, buf, cap, &lost)`, 16 bytes a record,
  little-endian. The mask survives reconnections. The shell writes the
  bytes to a file; no format of its own, no parsing in Swift or Kotlin.
- **Status carries what the controller acts on**, per path: round-trip
  time and its variation, delay above the floor, the queue the peer
  reports, loss, estimated bandwidth, pacing rate, bytes in flight, stripe
  window. `tresse_status` adds `pacing_kbps`, `rttvar_us`, `queue_us`,
  `in_flight` and `stripe_window` to each path.
- **`tresse-ctl metrics`** prints the same in the Prometheus text format
  (`tresse_path_*` per path, `tresse_*_total` counters, labelled with the
  session). No HTTP listener in the client: a scraper reads the command's
  output, for instance through the node exporter's textfile collector.

An underlay that fails shows in both: the path's `tresse_path_state` sample
changes, and the trace holds the `PATH_STATE` record with its time and the
samples around it.

## Consequences

- No new dependency, and nothing in the I/O-free crates changes.
- The trace costs the driver one drain per flush when on, one branch when
  off.
- A shell that polls less often than the queue fills loses the oldest
  records and is told how many.

## Not done

- The iOS shell does not call `tresse_trace_drain` yet: the app needs a
  switch and a file to share.
- The PoP has no `metrics` command; it holds many sessions and needs a
  label policy first.
- The client does not write a pcapng file of its own datagrams; `tcpdump`
  on the interfaces with `tools/wireshark/tresse.lua` reads them.
