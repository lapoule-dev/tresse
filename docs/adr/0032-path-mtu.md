# 0032 — The datagram size of each path, searched and kept to

Status: accepted.

## Context

Every datagram was built as if each path carried 1452 bytes, and the
sockets let the kernel and the routers fragment what did not fit. On a
mobile link below 1500 bytes (1280 to 1430 are common behind CGNAT, IPv6
transition or a tethered phone) each large datagram then left as two IP
fragments: twice the packets, both needed, reassembled by a PoP that had
to keep them, and dropped outright by the networks that filter fragments.
Paths of one session do not carry the same size, and a route change
moves it under a session.

## Decision

Packetization-layer path MTU discovery, per path, after RFC 8899
(DPLPMTUD) and RFC 9000 section 14. `tresse_core::pmtu::Pmtu`, one per
path; sizes are whole datagrams as the session builds them (the UDP
payload).

- **Base 1200, ceiling 1452.** A path starts at 1200 bytes, which every
  path must carry (QUIC's floor: IPv6's 1280 less the headers).
- **Probes.** A control datagram holding one `MTU_PROBE {id}` frame
  (0x0C) padded to the size on trial; the peer answers `MTU_ACK {id,
  size}` (0x0D) with the size it received. The ceiling is tried first:
  most paths carry it and need one probe. Otherwise a binary search
  between what passed and what failed, to within 8 bytes. A size is
  given up after 3 probes without answer (6 on a path that loses 1 % of
  everything), each waited 3 smoothed round trips plus 50 ms.
- **Probes are not traffic.** They are left out of the bytes in flight
  and their loss is not a loss: a size that does not pass says nothing
  about congestion (RFC 8899 section 3, point 7).
- **The session keeps to the limit.** No datagram above the path's limit
  is built, the probe excepted. Control datagrams stay within 1200.
  A payload larger than its path carries is cut in two halves with the
  header's fragment byte (same `global_seq`), put back together at the
  receiver (8 payloads at once, fixed memory) before deduplication.
  Reliable stream segments are never cut: the streams size them to the
  narrowest open path (`Session::payload_limit`).
- **Black hole.** 8 large datagrams lost in a row while a small one
  passes send the path back to 1200. The size just lost is tried first:
  a full queue also drops large datagrams and admits small ones, and one
  probe then gives the size back; if it fails three times the search
  goes on below it. A link that carries nothing at all is a cut, judged
  by the path's state machine, not a size limit.
- **Raise.** Ten minutes after settling below the ceiling the search
  runs again: routes change.
- **Sockets do not fragment.** `IP_MTU_DISCOVER = PROBE` and
  `IPV6_DONTFRAG` on Linux and Android, `IP_DONTFRAG` / `IPV6_DONTFRAG`
  on Apple systems, through rustix and nix (no `unsafe`). Without it a
  probe would arrive in fragments and prove nothing.
- **Seen from outside.** `mtu` per path in `tresse_status`;
  `tresse_path_mtu_bytes`, `tresse_path_mtu_black_holes_total`,
  `tresse_fragmented_payloads_total` and
  `tresse_reassembled_payloads_total` in `tresse-ctl metrics`; trace
  record `PATH_MTU` (kind 11) at each change, decoded by
  `tools/wireshark/tresse.lua` with the two new frames.

## Measurements

Simulator (`crates/tresse-sim/tests/mtu.rs`), links that drop silently
what exceeds their MTU, a striped flow of 1300-byte datagrams at
5.2 Mbit/s over two 4 Mbit/s paths:

| Scenario | Result |
|---|---|
| paths of 1452 and 1300 | limits 1452 and 1300 at both ends; 18 probes lost to the size and nothing else; 530 to 630 payloads cut in two; 100.0 % delivered, 4 seeds |
| a path narrows from 1452 to 1300 after 1 s | fallen back once at both ends, 1300 found; 49 to 60 datagrams lost to the size (probes included); 98.8 to 99.2 % up, 97.9 to 98.4 % round trip |
| one path at 1200 | stays at 1200; 36 probes lost (18 an end); 100.0 % |

Namespaces (`UNDERLAY_MTU=1280 tests/e2e/apps.sh`, WireGuard module,
link A with an MTU of 1280): paths settle at 1245 and 1452 bytes; DNS,
HTTP, HTTPS, video and audio through a cut, UDP of every size pass; **no
outer IP fragment** leaves the client and none is put back together at
the PoP.

Reliable streams over three unstable mobile links
(`crates/tresse-stream/tests/mobile.rs`, 40 s, rate-capped links whose
full queues set off the black-hole rule): 18.4 Mbit/s down and
20.2 Mbit/s up, 73 % and 78 % of the mean capacity, longest stall 593
and 586 ms.

## Costs and limits

- A path at the base size spends 18 probes (about 24 kB) to learn that,
  again every ten minutes.
- The search stops within 8 bytes of the truth: 1245 found for 1252.
- A payload cut in two is lost if either half is: on a path that needs
  it, the loss of large payloads roughly doubles. Halves travel on the
  same path, one after the other.
- Reliable payloads are sized to the narrowest open path, and go only
  on paths that carry them whole: one narrow path makes every stream
  segment smaller.
- The core does more per packet (callgrind, `bench/profile.sh`):
  3340 instructions for a 1400-byte bulk packet against 3241 before
  (+3 %), 6198 for a duplicated 160-byte real-time packet against 5794
  (+7 %): the limit checked at each send, the search asked at each
  flush. A first version cost +7 % and +15 %; the deadline is now kept
  in the search state (one comparison) and the whole datagram is tried
  before any thought of cutting. `bench/profile-baseline.json` is set
  to these figures: it had not followed the last pull requests and
  stood 8 to 10 % under `main`.
- Each session holds 8 reassembly slots of 1452 bytes (11.6 kB).
- A route change costs the 8 losses that reveal it, plus the probes.
- Simulation floors of the interactive-FEC scenarios moved from 97.5 %
  to 95.0 % on the worst seed of 32 (mean 99.2 %): the probes shift the
  loss draws; the search itself was idle in those runs.
- ICMP "packet too big" is not read: it would shorten the search, and
  is forgeable (RFC 8899 section 4.6). Not done.

## Also found

The first version compared "time since the probe" with a timeout in
nanoseconds while the deadline was computed in microseconds: at the
deadline nothing was due, and the host span at one instant. Deadline and
poll now make the same sum; the simulator fails with the timers at hand
when its clock stops advancing.
