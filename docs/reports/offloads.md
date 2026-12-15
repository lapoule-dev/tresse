# Kernel offloads and a sharded PoP

Roadmap line 10f2 (and 10c3), ADR 0019. Date: 2026-12-15.

## What was measured

`tests/e2e/netns.sh`: client and PoP in network namespaces joined by two
virtual links (veth, no added delay or rate cap), iperf3 TCP from the
client to a server behind the PoP for 3 s. One machine, 4 vCPUs, shared by
the client, the PoP and both ends of iperf3. Reported:

- iperf3 throughput;
- CPU time (user + system) of each daemon per Gbit carried;
- read- and write-like system calls per carried packet (`syscr` and `syscw`
  of `/proc/PID/io`; a packet is 1448 bytes of TCP payload).

Each cell is the median of 3 runs. To reproduce:

```sh
sudo tests/e2e/netns.sh target/release null        # or wireguard
sudo SHARDS=1 tests/e2e/netns.sh target/release null
sudo TRESSE_UDP_GSO=0 tests/e2e/netns.sh target/release null
sudo TRESSE_TUN_OFFLOAD=0 tests/e2e/netns.sh target/release null
sudo STRACE=1 tests/e2e/netns.sh target/release null  # profile by system call (slow)
```

## Step by step

One run each, as the steps were made (WireGuard; null in brackets).

| Step | Throughput, Mbit/s | CPU s/Gbit, client | CPU s/Gbit, PoP |
|---|---|---|---|
| Before (a4176d2) | 811 (1050) | 0.87 (0.74) | 1.60 (1.21) |
| TUN offload, batched device writes | 1258 (1516) | 0.73 (0.55) | 1.04 (0.86) |
| + UDP GSO on the path sockets | 1552 (2066) | 0.32 (0.20) | 0.85 (0.66) |
| + `recvmmsg` | 1879 (2192) | 0.29 (0.20) | 0.70 (0.61) |
| + TUN write buffers large enough for GRO | 3077 (3883) | 0.26 (0.18) | 0.45 (0.38) |
| + PoP sharded per core (median of 3) | 3196 (4111) | 0.25 (0.17) | 0.31 (0.24) |

GRO on the TUN did nothing until the write buffers could hold a
super-packet: `tun-rs` coalesces only into a buffer with that capacity,
and the PoP still made 1.10 TUN writes per packet. A dump of one batch
showed consecutive segments of one flow, which pointed to it.

## Each offload off, all others on

| | Throughput, Mbit/s | CPU s/Gbit, client / PoP | System calls per packet, client / PoP (reads + writes) |
|---|---|---|---|
| **WireGuard, all on** | **3196** | **0.25 / 0.31** | **0.04 + 0.05 / 0.06 + 0.06** |
| one shard | 3058 | 0.26 / 0.46 | 0.04 + 0.05 / 0.08 + 0.06 |
| no UDP GSO | 3256 | 0.30 / 0.30 | 0.03 + 0.05 / 0.06 + 0.06 |
| no TUN offload | 1322 | 0.40 / 0.69 | 1.11 + 0.45 / 0.46 + 1.09 |
| **null, all on** | **4111** | **0.17 / 0.24** | **0.04 + 0.05 / 0.05 + 0.06** |
| one shard | 3983 | 0.18 / 0.37 | 0.04 + 0.05 / 0.08 + 0.06 |
| no UDP GSO | 4295 | 0.23 / 0.23 | 0.03 + 0.05 / 0.06 + 0.06 |
| no TUN offload | 1455 | 0.30 / 0.62 | 1.11 + 0.44 / 0.46 + 1.09 |

- **TUN offload is most of the gain**: without it, one TUN read per
  packet at the client and one TUN write per packet at the PoP, and the
  kernel's stack crossed per packet on both sides. Throughput is 2.4 to
  2.8 times higher with it.
- **UDP GSO** now saves client CPU (0.30 → 0.25 s/Gbit with WireGuard)
  but no longer changes throughput: with TUN offload the client sends
  fewer, larger batches anyway, and the system call count per packet is
  already low. On a link where the client's CPU is the limit (a phone, a
  small router) the saving matters; here the limit is elsewhere.
- **Sharding** cuts PoP CPU by a third (0.46 → 0.31 s/Gbit): the
  dispatcher and the TUN router no longer wake a session's task on
  another thread. Throughput moves little: with one session, one shard
  does the work, and the machine's 4 cores also run the client and
  iperf3. How throughput grows with cores and sessions is to measure on the
  PoP VM with several clients.
- **Steering**: in a sharded run (WireGuard, 4 shards), no datagram
  reached a shard other than its session's, out of about a million; 3 TUN
  packets did, those before the session's first write on its queue. The
  integration test `two_path_session_sharded` asserts no datagram crosses.

## Other end-to-end results with all on

- `tests/e2e/proxy.sh wireguard` (split TCP proxy): upload 1773–1838
  Mbit/s, download 1536–1669 Mbit/s (before: 1002 and 938); download across
  a cut of link A, per second: 1670, 1698, 1640, 1775, 1761, 1816 Mbit/s
  (before: 893, 907, 863, 875, 865, 907). The download over two links is no
  longer slower than over one.
- `tests/e2e/probes.sh wireguard tproxy` and `tests/e2e/hotplug.sh
  wireguard`: pass.

## Targets

From `docs/reports/profiling.md`:

- client under 1 s of CPU per Gbit: **met**, 0.25 s with WireGuard;
- PoP under 1 s per Gbit: **met**, 0.31 s with WireGuard (it was 1.34–1.41
  s in that report, 1.60 s at the start of this work).

At this cost, one PoP core carries about 3 Gbit/s of tunnel traffic with
WireGuard, against 0.7 Gbit/s before.

## Caveats

- Virtual links on one machine: no NIC, no real path MTU, no loss. The
  offloads' fallbacks (a kernel without GSO, a datagram larger than the
  path MTU) are exercised only by the code that handles them, not by this
  test.
- Timing tests under heavy CPU starvation: the striped-flow test
  (`tests/stripe.rs`) collapses about once in nine runs when three copies
  of it run at once, with and without these changes (89 % and 71 % on the
  commit before them, 86 % and 62 % after). Under the full test suite it
  failed once in four runs after the changes and none in four before; the
  collapse is older than this work. It stays open: a congestion collapse of
  the striped flow when the host starves.
- macOS and iOS keep the one-packet path: `tun-rs` has no TUN offload
  there and quinn-udp no UDP GSO; iOS reads `packetFlow` in batches
  already.
