# Profiling of the per-packet path (PR 10a)

Date: 2026-12-14. Container with 4 vCPUs (x86-64), release build
(`opt-level = 3`, debug info level 1). No `perf` here: instruction counts come
from callgrind, wall time from `tresse-bench micro`, system calls from
`strace -c`.

## Tools

- `tresse-bench micro [--only CASE] [--json FILE]`: the per-packet work in
  memory, without I/O. Two sessions exchange datagrams through an arena; one
  case per class and crypto module.
- `bench/profile.sh [--check BASELINE]`: each case under callgrind. It reports
  instructions per packet and the most expensive functions. The CI job
  `profile` fails when a case costs more than 15 % above
  `bench/profile-baseline.json`.
- `tests/e2e/netns.sh`: now also reports the CPU time (user + system) of the
  client and the PoP per Gbit carried.

## The core in memory

| Case | ns / packet | Instructions / packet |
|---|---|---|
| core/bulk-1400-1path | 157–171 | 2615 |
| core/bulk-1400-2paths | 168–179 | 2686 |
| core/rt-160-dup (two copies) | 296–317 | 4898 |
| adapt/classify-1400 | 19 | 376 |
| crypto/null-1400 | 1 | — |
| crypto/wireguard-1400 | 1584 | 18372 |

The core sends and receives a bulk packet in about 170 ns, about 65 Gbit/s of
1400-byte packets on one core. WireGuard costs ten times more. A real-time
packet costs about twice a bulk packet because it is sent twice.

The core's costs, by callgrind self cost (bulk, two paths):

- copies of the payload (`memcpy`, 12 %);
- the header MAC (SipHash, about 20 % across its functions);
- the path accounting on receipt (4 %);
- `Path::evaluate` (3–5 %).

No single function dominates.

Change made: the deduplication window shifted its 64-word bitmap on every new
packet. It is now a ring, and advancing clears only the numbers skipped. A
differential test checks it against the shifting window over 50 000 numbers,
across the 2^32 wrap. The gain is within the noise of the wall-time
measurement. The change removes an O(window) step from every packet.

## End to end (namespaces, WireGuard, no netem)

`tests/e2e/netns.sh`, iperf3 for 3 s, two veth links:

| | iperf3 | client CPU / Gbit | PoP CPU / Gbit |
|---|---|---|---|
| Before | 751 Mbit/s | 1.13 s | 1.60 s |
| Device batching, one timer | 693–825 Mbit/s | 0.97–1.18 s | 1.56–1.73 s |
| Plus sockets read in the loop | 861–897 Mbit/s | 0.91–0.94 s | 1.34–1.41 s |

1 Gbit of 1400-byte packets is about 89 000 packets. At 0.92 s per Gbit, the
client spends about 10 µs per packet: 0.17 µs in the core, 1.6 µs in
WireGuard, and the rest in system calls and the runtime.

Under `strace -c` during the transfer, before the last change:

- About one `epoll_wait` per packet on both sides. The loop woke up for each
  packet.
- About one `futex` per datagram at the PoP and many on the client. A task
  per socket read each datagram, copied it and handed it to the loop on
  another thread.

Changes made in `tresse-io`:

- The loop reads its own sockets directly (`poll_recv_from` over the open
  sockets, in rotation). There is no task, no channel and no copy per
  datagram.
- Up to 32 datagrams or device packets per wake-up (`try_recv_from`,
  `try_recv` on the TUN).
- One timer, moved when the deadline changes, instead of a new timer per
  packet.

## Not done, and why

- **PoP**: every packet still crosses threads twice. The shared UDP socket's
  dispatcher injects it into the session's loop, and the TUN router hands
  inner packets to the session through a channel. Removing both means a PoP
  sharded per core: one `SO_REUSEPORT` socket and one TUN queue per worker,
  with sessions pinned to a worker. The TCP proxy (next pull requests)
  changes the PoP's egress, with kernel TCP sockets instead of the TUN for
  TCP. The sharding is designed with it.
- **`sendmmsg` / `recvmmsg`, UDP GSO/GRO, TUN offload**: the remaining cost is
  per system call. They are the next step once the proxy defines the I/O
  shape. With the proxy, TCP no longer goes through the TUN packet by packet.
- **Targets**:
  - core under 300 ns per bulk packet and under 600 ns per duplicated
    real-time packet: met;
  - client under 1 s of CPU per Gbit: met (0.91–0.94 s);
  - PoP under 1 s per Gbit: not met (1.34–1.41 s). A small GCP VM with two
    vCPUs would carry about 1.4 Gbit/s of tunnel traffic at full load, about
    700 Mbit/s per core. This is enough for a few travellers. The sharding
    above is the way to go further.
