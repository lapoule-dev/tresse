# 0012 — User-space TCP termination

Status: accepted (PR 10c2).
Date: 2026-12-14

## Context

The split proxy (ADR 0011) needs the device to terminate the
application's TCP connections. Linux does it in the kernel with TPROXY.
iOS has no such hook: a packet tunnel extension sees IP packets from
`packetFlow`, nothing more. Its connections must be terminated in the
extension, in Rust, within its memory ceiling.

## Decision

**smoltcp** (0.14, licence 0BSD, agreed with the user), in a crate of its
own, `tresse-usertcp`:
- `Stack`: a smoltcp interface with `any_ip` and default routes through an
  address of its own, so it answers for any destination. A SYN that the
  proxy rules select opens a listening socket for its destination, then the
  packet is fed in. Later packets of the connection go to the same socket.
- `SplitDevice`: wraps the packet device the driver reads. Selected TCP
  goes to the stack; everything else, and selected connections over the
  cap, go to the tunnel as before. Nothing is lost when the stack is full.
- Each connection is an `Endpoint` of the splice (now generic over the
  kernel socket and the user-space connection): the ends and resets cross
  the proxy as in ADR 0011.

**Bounds.** 64 connections, 128 KiB each way by default: 16 MiB at most,
configurable for the extension. A socket released by its connection is
removed once closed; one cut short is reset; a 60 s timeout ends one whose
peer vanished.

**Tested where it will not run.** The same code runs on Linux as
`[proxy] capture = "user"` on the client's TUN, in the namespace test and
the bench (mode `user-wg`): the iOS code path is exercised in CI before
any device.

## Consequences

- One code path for iOS and Linux; the platform part on iOS stays the
  `packetFlow` bridge.
- smoltcp's TCP lacks SACK and modern loss recovery. It only faces the
  local application across a virtual link with no loss, so this does not
  matter here; the radio losses are handled by the streams.
- One lock over the stack; per-connection work is small, measured at
  ~800 Mbit/s per connection on Linux (`docs/reports/tcp-proxy.md`).
