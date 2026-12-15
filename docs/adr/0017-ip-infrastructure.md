# 0017 — IPv6, fragments and the relay as an IP hop

Status: accepted (PR 10d2b).
Date: 2026-12-15

## Context

ICMP, UDP and IPv6 must cross tresse as they cross any network. Three
gaps remained after the UDP relay (ADR 0014, 0016):

- **IPv6 stayed outside the tunnel.** The client's TUN, the PoP's
  devices and its NAT were IPv4 only; IPv6 packets were dropped at the
  PoP. Paths could already reach a PoP over IPv6 (the client binds a
  socket of the PoP address's family), but nothing tested it.
- **The relay hid a hop.** A relayed datagram left the PoP's socket with
  a fresh TTL (64): one hop fewer than the same datagram forwarded.
- **Large datagrams.** A UDP datagram larger than the TUN's MTU reaches
  the TUN as IP fragments, which the relay did not read: they went to the
  tunnel, so one application socket showed two public addresses (the
  relay's for small datagrams, the NAT's for large ones). A reply larger
  than one frame was dropped at the PoP.

## Decision

- **IPv6 in the tunnel.** The client's `[tun]` and the PoP's `[tun]` and
  `[[device]]` take an optional `address6` (and `prefix6`); routes may be
  IPv6 prefixes. The PoP routes each device's IPv6 address to its session
  and lets out only packets from it, as for IPv4. `pop-nat.sh` takes the
  tunnel's IPv6 prefix and masquerades it (NAT66) in an `inet` table.
- **The relay is one hop.** The frame carries the datagram's TTL (hop
  limit) as it reached the relay (one byte; the frame header becomes
  26 bytes for IPv6). The PoP sends it on with one less (`IP_TTL` or
  `IPV6_UNICAST_HOPS` of the flow's socket, changed only when it
  changes). Going down, the PoP does not read the TTL it received
  (`IP_RECVTTL` needs a control message that `socket2` does not offer for
  IPv4) and sends 64, which the client writes as 63: exact for a remote
  that sends with 64.
- **Path probes still bypass the relay** (TTL under 32): they must expire
  where they would on a routed path, and the PoP's kernel answers them.
- **Fragments are put back together at the client.** UDP fragments read
  from the TUN are held (64 datagrams at most, 2 s, 64 fragments each)
  until the datagram is whole; then it is relayed if the rules select it,
  otherwise its fragments go to the tunnel unchanged and in order.
- **Pieces between the ends.** A datagram larger than one frame
  (`MAX_PIECE`, 1 362 bytes) crosses as consecutive frames marked first,
  middle, last (two bits of the kind byte), with consecutive sequence
  numbers. The receiver joins them after its reorder buffer; a missing
  piece drops the datagram, as a missing fragment would. Up to 65 507
  bytes.
- **Fragmented again on the way out.** The client writes a datagram
  larger than its TUN's MTU as IP fragments of that MTU; the PoP's kernel
  fragments what it sends.

- **The PoP's relay loop makes no system call.** Each flow's task opens
  its socket, sets its TTL and sends; the loop hands it datagrams through
  a bounded queue (1 024) and never waits. Opening sockets in the loop
  stalled it for up to 24 ms whenever the kernel grew the process's
  descriptor table (at 64, 128, 256 open files), and a burst of new flows
  then overflowed the driver's queue.
- **Reorder buffers start at frame 0.** Both ends number a flow's frames
  from 0, so the receiver waits for 0 even when 1 arrives first on a
  faster path; before, the first arrival set the order and frame 0 counted
  as late, which broke any datagram cut in pieces.

## Consequences

- One application socket keeps one public address whatever the size of
  its datagrams.
- A PoP flow reads into 64 KiB of reserved, untouched memory: it costs
  pages only once large datagrams arrive (64 MiB for 1 024 such flows).
- ICMP errors caused by relayed datagrams (port unreachable, fragmentation
  needed) do not reach the application: the PoP's socket would have to
  read its error queue (`IP_RECVERR`), which needs `libc`. Not done here.
- A container booted without IPv6 runs the IPv4 half of the end-to-end
  test; CI requires both.

## References

- ADR 0011 (egress policy), 0014 (UDP relay), 0016 (striping).
- RFC 791 and RFC 8200 (fragmentation), RFC 4787 (UDP mapping).
