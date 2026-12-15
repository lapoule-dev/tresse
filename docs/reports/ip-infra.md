# IPv6, fragments, the relay as a hop

Branch `feat/ip-infra`, ADR 0017.

## End to end (`tests/e2e/probes.sh`)

Client with two paths, TCP proxy and UDP relay on every port; PoP with
NAT44 and NAT66; a router; a server. Run here with WireGuard, TCP capture
`tproxy` then `user`; this container's kernel has no IPv6 (booted with
`ipv6.disable=1`), so the IPv6 half runs in CI only (`REQUIRE_IPV6=1`),
where path B reaches the PoP over IPv6.

| Check (IPv4, here) | Result |
|---|---|
| ping 56 and 1 300 bytes | 0 % loss |
| `ping -t 1` | time exceeded, from the PoP |
| traceroute UDP, ICMP, TCP | 10.77.0.1, 192.0.2.2, 198.51.100.2 |
| Ordinary UDP | relayed, TTL 62 at the server: one hop for the PoP, as when forwarded (63 before) |
| ping 1 352 bytes with DF; ping 4 000 bytes | 0 % loss |
| UDP of 4 000 and 30 000 bytes | relayed both ways, unchanged |
| TCP, 1 MB | through the proxy |
| ping flood, 2 000 × 1 000 bytes | 0 % loss |
| UDP relayed at 19 Mbit/s for 2.5 s | 5 000 of 5 000 |
| ping every 10 ms, link A cut after 1 s | 0 % loss |

## Relay (`tresse-proxy/tests/udp.rs`)

- 5 000 bytes sent as 4 fragments, in reverse order: joined at the
  client, up in pieces, echoed, down in pieces, written as 4 fragments of
  at most 1 380 bytes with TTL 63.
- 1 352, 1 353, 1 400, 9 000 and 65 487 bytes: unchanged both ways.
- Fragments of an unselected datagram: in the tunnel, the same, in order.

## Codec (`tresse-adapt`)

Proptest: datagrams of 0 to 5 000 bytes cut for MTUs of 100 to 1 500,
read back in any order and joined: the same datagram, checksums valid.

## PoP (`tresse-pop/tests/pop.rs`)

IPv6 routed both ways to a device's `address6`; a spoofed source of the
same prefix is not let out.

## Load (`tresse-proxy/tests/load.rs`, release, one test at a time)

Four runs in a row:

| Test | Result |
|---|---|
| 256 new flows at once, 20 datagrams each, 205 Mbit/s | 5 120 of 5 120 in every run |
| One flow, 20 / 100 / 400 Mbit/s | 100 % / 100 % / 99.9–100 % back |
| One flow, 1 600 Mbit/s offered (about 800 Mbit/s taken) | 65–73 % back: overload |

Found on the way, and fixed:

- **The PoP's relay loop stalled** for 5 to 24 ms at 53, 117 and 245
  flows: opening a socket when the kernel grows the descriptor table. With
  256 flows opening in a burst, the driver's queue overflowed: 3 377 to
  4 853 of 5 120 in one run of four. Sockets are now opened by each flow's
  task.
- **Cut datagrams were lost on striped flows** (2 end-to-end runs of 4):
  the reorder buffer took its first arrival as the start, so frame 0,
  overtaken on the other path, counted as late. Buffers now start at 0:
  6 runs of 6 pass.
