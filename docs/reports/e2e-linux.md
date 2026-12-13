# End to end on Linux, in network namespaces (PR 8)

Script: `tests/e2e/netns.sh <bin-dir> [null|wireguard]`, run in CI on every
pull request (job `e2e`). Topology: client and PoP joined by two veth links,
PoP NATing to an "Internet" namespace running `iperf3`. One TCP flow; a 50 Hz
ping alongside.

Measured in the development container (no netem in its kernel, so the links
add no delay; CI adds 15 ± 2 ms and 25 ± 3 ms when netem loads). Release
build, one core per daemon at most.

| Measure | null module | embedded WireGuard |
|---|---|---|
| iperf3, both links up | 1238–1284 Mbit/s | 955–981 Mbit/s |
| 50 Hz ping under that saturating load, no cut | 0.7–3.3 % loss, isolated (one gap of 4) | 0.7–3.3 % loss |
| 50 Hz ping with a 200 Mbit/s transfer, link A cut | 0 % loss, no gap (4 runs) | 0 % loss, no gap |
| iperf3 at 200 Mbit/s across the cut, worst 1 s interval | 198.8 Mbit/s | 199.2 Mbit/s |

The cut drops everything on link A in both directions (nftables). The CI gate
is: session alive after the cut, link A out of service, and no run of more
than two consecutive interactive losses (40 ms).

## Not met / open

- **Interactive loss under saturation.** When one bulk flow fills the
  sockets, interactive packets are lost with it (isolated losses, up to 3 %),
  although they are duplicated: both copies meet full socket buffers. There
  is no per-path rate control and no priority between classes at the socket
  yet. Due with per-path rate control (BRIEF section 5) and measured by the
  bench (PR 9).
- The link delays above apply only where netem loads; the container run has
  none, so these numbers say nothing about rerouting under delay. Gate B
  (PR 9) measures that under netem.
- Interoperability: `tests/e2e/wg-interop.sh` pings the embedded WireGuard
  from stock WireGuard (kernel module in CI when present, `wireguard-go`
  otherwise). Passed against `wireguard-go` in the container.
