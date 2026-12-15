# 0011 — Split TCP proxy

Status: accepted (PR 10c).
Date: 2026-12-14

## Context

ADR 0009 gives tresse reliable streams that use every path at once and
repair losses per byte. An application's TCP connection gets these
properties only if it is terminated before the tunnel: the device must
accept the connection itself, carry its bytes in a stream, and the PoP must
open the real connection to the server (BRIEF section 4c).

Choices to make:
- how the Linux client captures connections;
- what the PoP may connect to on a device's behalf;
- how ends and errors cross the proxy.

## Decision

**Capture on Linux: TPROXY, kernel TCP.** An nftables rule hands the
selected connections to a listener with `IP_TRANSPARENT`
(`scripts/client-tproxy.sh`). Locally originated connections are marked in
the output path and routed to the loopback by a policy rule; forwarded
connections (router mode) are taken on the LAN interfaces. The accepted
socket's local address is the destination the application asked for. The
kernel's TCP terminates the connection: no user-space TCP on Linux.
User-space termination (smoltcp) is for iOS, where no such hook exists; it
is a separate roadmap line.

**Selection is opt-in.** `[proxy]` in the client configuration: ports,
destination prefixes, exclusions. The nftables selection and the proxy's
own rules must agree; a connection the rules do not select is closed and
counted.

**PoP egress: kernel TCP, behind a deny list.** For each stream a device
opens, the PoP connects to the destination with a 10 s timeout. It refuses,
whatever the device asks:
- its own networks: private, loopback, link-local (cloud metadata at
  169.254.169.254), shared address space, multicast, reserved, unique
  local IPv6;
- port 25 (no open mail relay) and port 0.
The operator can add exceptions (`[egress] allow`) and prefixes
(`[egress] deny`), or disable egress.

**Ends and errors.** One TCP connection is one stream:
- a TCP end (FIN) becomes a stream finish, and the reverse becomes a TCP
  half-close;
- a reset on either side becomes a reset on the other. TCP is aborted with
  an RST (linger 0), never closed cleanly, so a broken transfer never looks
  complete to the application;
- a refused destination resets the stream with code 16, a failed connect
  with 17, a TCP reset with 18. The device's application sees a reset.

**Keys.** The streams use the session's stream keys (ADR 0010) on both
sides.

## Consequences

- A proxied connection survives the cut of a path and uses every path
  (`tests/e2e/proxy.sh`, `docs/reports/tcp-proxy.md`).
- The PoP's public address is not in the default deny list: services bound
  to it are reachable from devices as they are from the Internet. An
  operator who filters such services by source must add the address to
  `[egress] deny`.
- 64 streams per session at once (the driver's table). A device that opens
  more sees resets for the extra connections. To raise when browsers show
  it in measurements.
- No per-device limit on egress connections or rate yet; the stream table
  bounds the first.
- The PoP is not yet sharded per core; the egress runs on the same runtime
  as the sessions.
