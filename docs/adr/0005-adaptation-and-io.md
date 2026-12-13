# 0005 — Adaptation without I/O, I/O in one event loop per session

Status: accepted (PR 6).

## Context

BRIEF section 11 puts TUN, classification and flow labels in `tresse-adapt`,
and sockets and backends in `tresse-io`. iOS has no TUN device (packets come
through `packetFlow`), Android hands a file descriptor, and a kernel
integration has neither. The core is I/O-free (ADR 0003); the parts of the
adaptation layer that decide something about a packet should be too.

## Decision

- **`tresse-adapt` is I/O-free and embeddable** (`no_std`, no `alloc`, the
  ADR 0003 lints): classification and flow labels now, fragmentation and link
  profiles later. The same code runs on Linux, in the iOS extension, on
  Android and in a kernel module.
- **Opening a TUN device is I/O and lives in `tresse-io`**, behind the
  `PacketDevice` trait (receive and send whole IP packets). TUN on Linux and
  macOS, `packetFlow` on iOS (PR 12), the VPN file descriptor on Android
  (PR 23), an in-memory device for tests and the bench.
- **One driver per session**: a Tokio task owning the `Session`, the crypto
  module and the classifier, fed by one reader task per socket through a
  bounded queue (1024 datagrams). Core callbacks are synchronous; the driver
  collects their output in a bounded outbox and inbox, then sends with
  `try_send_to` (a full socket buffer drops the datagram, as UDP would; every
  drop is counted).
- **Classification at the source**, on the inner packet before the crypto
  module seals it (BRIEF section 3). DSCP marks set by the application,
  ICMP, DNS and well-known real-time UDP ports are interactive; everything
  else is bulk. `Policy::Uniform` forces one class and label, against the
  metadata leak of the clear header. Flow labels are a keyed hash of the
  5-tuple: unlinkable across sessions.
- **Remote addresses**: a path has a fixed remote (client: the PoP) or learns
  it from the last datagram the session accepted on it (PoP: a device behind
  NAT). The session verifies the MAC and the anti-replay window first, so a
  forged or replayed datagram cannot move a path. Learning does not
  re-validate the new address yet: a captured fresh datagram, re-sent from
  elsewhere before the original, could redirect a path until the next real
  one. Address validation on change is due with the relay (PR 14), where the
  PoP sees addresses change by design.

## Consequences

- Platform crates (`tresse-io-apple`, Android) reuse `tresse-adapt` and the
  core unchanged and write only their own driver, or wrap this one around
  their device.
- One task and one queue per socket costs one copy per received datagram.
  Batching (`recvmmsg`, GSO) and a copy-free receive path are for the bench
  (PR 9) to justify.
- Packets queued by WireGuard during a handshake are released as bulk: their
  class is lost. They are a handful per handshake.
