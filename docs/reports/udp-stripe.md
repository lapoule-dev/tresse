# Striped UDP relay, probes, load

Branch `feat/udp-stripe`, ADR 0016.

## In simulation

`tresse-core/tests/stripe.rs`.

**Aggregation.** One flow over links of 30 and 15 Mbit/s, four 1 200-byte
payloads every millisecond (38.4 Mbit/s offered):

| Class | Delivered | Per path (kbit/s) | Late beyond 5 ms |
|---|---|---|---|
| `Bulk` (pinned flowlets) | 29 251 kbit/s | one path | — |
| `Stripe` | 38 320 kbit/s | 9 142 + 2 833 above the best link's share | 0 |

**An idle path is not judged on what it was given.** Links of 4 + 4 Mbit/s
(5 and 25 ms), 6 Mbit/s offered. Before the fix, the second path was rated
on the 3 kbit/s of keepalives it had carried and stayed unused: 193 losses
a second for two seconds. A path that is not queueing (latest RTT within
max(min/4, 5 ms) of its minimum) is now credited at least the default
rate. After: 54 losses in the first second, then 2 500 of 2 500 a second.

## Over loopback, shaped

`tresse-proxy/tests/stripe.rs`: two loopback paths through an in-test
shaper (4 Mbit/s each, 5 and 25 ms, 60 ms tail-drop buffer); the
application sends 6 Mbit/s for 3 s to an echo server.

| Mode | Delivered up | Delivered down | Out of order at the application |
|---|---|---|---|
| `Bulk` | 66–69 % | 66–69 % | 100–280 (flowlet switches) |
| `Stripe`, before the fix | 59–99 % | — | 0, but up to 523 gaps given up |
| `Stripe` | 100 % (6 runs of 6) | 100 % | 0 |

About 40 % of the striped datagrams were held for order at the receiver.

## Bench

`bench/run.sh`, mode `udp-wg`: `iperf3 -u -l 1200` relayed and striped
over the WireGuard tunnel's paths; receiver-side intervals.

- Locally, `steady` (no netem in this container): 20 of 20 Mbit/s,
  intervals 20.0 / 20.0 / 20.0 / 20.0.
- The capped and lossy scenarios (`cap`, `cap-cut-a`, `loss-both`,
  `cut-a`) run in the CI bench job; their figures are in its artifact.

**Criterion not met as written.** The roadmap asked for an aggregated
QUIC flow. The bench measures a UDP flow of fixed rate; a QUIC flow needs
a QUIC implementation in the bench (`quinn` for instance), a dependency
not yet agreed.

## Ping and traceroute

`tests/e2e/probes.sh`, client with the TCP proxy (`tproxy`, then `user`)
and the UDP relay on all ports; client — two paths — PoP — router —
server.

| Check | Result |
|---|---|
| `ping`, 56 and 1 300 bytes | 0 % loss |
| `ping -t 1` | Time to live exceeded, from the PoP (10.77.0.1) |
| `traceroute` UDP, ICMP (`-I`), TCP (`-T -p 80`) | 10.77.0.1, 192.0.2.2, 198.51.100.2 |
| Ordinary UDP to port 9000 | arrives with TTL 63: relayed, not forwarded |

With the probe bypass off (`PROBE_TTL = 0`), every traceroute shows
`* * *`: the relay and the proxy re-emit the probe with a fresh TTL.

## Under load

`tresse-proxy/tests/load.rs`, one path over loopback, release build (CI
step "UDP relay under load").

| Test | Result |
|---|---|
| 256 application sockets to 4 echo servers, 20 datagrams each at 205 Mbit/s | 5 119 of 5 120 replies, 0 misrouted, 256 public ports, 256 PoP flows |
| One flow, 20 / 100 / 400 Mbit/s for one second each | 100 % back at each rate |
| One flow, 1 600 Mbit/s offered (1.9 s to offer it: about 850 Mbit/s) | 71.8 % back; the PoP dropped 466, the rest in loopback socket buffers |
| PoP table bounded at 32, 64 flows opened | 32 flows, 32 dropped, 32 replies |
| Client table bounded at 8, 16 flows opened | 8 flows, 8 dropped, 8 replies |
| Idle 300 ms, a flow resumed after 800 ms | a new flow and a new public port; the first was closed |

In a debug build the same test loses half the datagrams from 100 Mbit/s
on: it measures the compiler, so CI runs it in release.
