# 0014 — UDP relay

Status: accepted (PR 10d).
Date: 2026-12-15

## Context

Video calls (Meet, Zoom, Teams), QUIC and HTTP/3 run over UDP. Through the
plain tunnel, their packets leave from the PoP's TUN behind NAT. That works,
but the PoP sees only IP packets: it cannot give a call's flow its own
egress, apply the egress policy per destination, or, later, stripe one
flow over all paths and add cross-path repair (10d2, 10f). The ROADMAP
planned the relay "over tagged payloads". Tagged payloads are acknowledged
or declared lost and repaired by the streams layer: a retransmission that
arrives after the media's playout deadline is worth nothing, and QUIC
already recovers its own losses end to end.

## Decision

- **Unreliable datagrams.** A relayed datagram is one payload of two new
  payload types, `DATAGRAM` (sealed by the stream AEAD of ADR 0010, under
  its own associated data so it can never pass for a stream payload) and
  `DATAGRAM_CLEAR` (null crypto). It is sent once, in the `Bulk` class or,
  for real-time traffic, in `Rt` (duplicated on two paths). No
  acknowledgement, no retransmission by tresse. Bulk datagrams are stashed
  and reinjected when their path fails (ADR 0013).
- **Frame**: `[flow u32][kind u8][ip 4 or 16][port u16][payload]`. The
  address is the remote end: the destination going up, the source coming
  down. The kind is the family (4 or 6) with its high bit set for
  real-time traffic, so the PoP replies in the class the client chose.
  7 to 23 bytes of overhead.
- **Capture on the TUN, in Rust, on every platform.** The client parses the
  IP packets it reads from its TUN (`tresse-adapt::udp`, `no_std`) and
  takes the UDP datagrams that `[udp]` rules select (ports, destination
  prefixes, exclusions); replies are written back as IP packets with
  their checksums. This is a deviation from the earlier plan of capturing
  UDP by TPROXY on Linux: TPROXY UDP needs the original destination of
  each datagram from `IP_RECVORIGDSTADDR` control messages, hence `libc`
  (a new dependency) or `unsafe`, and the TUN path is exactly the code iOS
  runs on `packetFlow`. TCP keeps its TPROXY capture (ADR 0011).
- **Real-time detection**: DSCP EF and the known media ports of the
  classifier (`Class::Rt`). The detection of STUN, RTP and RTCP by content
  comes with 10f.
- **Flow = application socket.** The client numbers each source address
  and port it sees; the PoP gives each flow one socket, used for every
  remote that flow talks to. Its public address and port are therefore the
  same for all remotes (endpoint-independent mapping, RFC 4787), which ICE
  and peer-to-peer media need. Replies are accepted only from the last 16
  remotes the flow sent to (address- and port-dependent filtering); others
  are counted and dropped.
- **Same policy as TCP egress**: the PoP's deny list (its own networks,
  cloud metadata, port 25) applies to each remote. `[egress] enabled`
  covers both.
- **Bounded**: 1 024 flows per session at each end, 120 s idle timeout
  (above the 30 s keepalive of NAT-traversing applications), queues of
  1 024 datagrams each way; past those, datagrams are dropped and counted,
  never queued without bound.

## Consequences

- A relayed flow follows its flow label like any bulk flow: one path at a
  time, flowlet switches on gaps. Striping one flow over every path, with a
  reorder buffer at the receiver whose depth follows the delay gap between
  paths, is 10d2; cross-path repair (sliding-window RLNC written in-house)
  is 10f.
- A datagram lost between client and PoP is lost: the application's own
  recovery handles it, as on any UDP path.
- The client's TUN is IPv4 only today, so only IPv4 UDP is relayed in
  practice; the code handles IPv6.
- Fragmented datagrams and IPv6 extension headers are not parsed: those
  packets stay in the regular tunnel.
