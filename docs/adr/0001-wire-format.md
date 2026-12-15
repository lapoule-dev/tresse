# 0001 — Wire format, version 1

Status: accepted
Date: 2026-12-13

## Context

BRIEF section 5 proposes a 32-byte clear, authenticated header and asks for two things before the format is frozen: a compact form for small interactive packets, and a flag marking a payload as already protected by another node. Section 4d lists what the format must reserve from the first version for relaying and the mesh: a discovery and authentication message, the lending token with its hop key, a rotating reconnection identifier, signed receipts, a route label and a hop counter, route advertisement and set-up frames, composite-path properties, and a per-device session identity.

## Decision

The first byte of every datagram holds the version (high nibble, 1) and the packet kind (low nibble). A receiver checks it before anything else and drops other versions silently.

| Kind | Layout | Length |
|---|---|---|
| 0 Data | Full header of BRIEF §5, unchanged | 32 |
| 1 Control | Full header; the payload is a sequence of frames | 32 |
| 2 Compact | Data only: 16-bit `path_seq` and `global_seq`, 16-bit timestamp in units of 128 µs, class and payload type packed in one byte (payload types 0–15), no fragment byte | 24 |
| 3 Hop | Envelope around a whole tresse packet on a local hop: hop counter, route label, token id, per-hop sequence number, hop MAC | 24 |

- **Compact form.** Saves 8 bytes per packet, 16 when duplicated. Truncated counters are expanded against the receiver's latest values; this is exact while the true value lies within half a window (32,768 packets, about 4 s for the timestamp). A sender uses the compact form only for unfragmented data packets whose path has carried traffic recently. The MAC stays at 64 bits: halving it would weaken the protection against forged feedback for 4 bytes.
- **Already protected.** Flag bit `0x01` of the header.
- **Route label and hop counter live in the hop envelope, not in the session header.** They matter only between nodes of the pool; the PoP never sees them. The exit relay removes the envelope and sends the inner packet unchanged.
- **Hop MAC covers the envelope and the whole inner packet**, keyed with the hop key derived from the lending token. A relay can verify who sent a packet before spending its own data on it, and an observer on the local link cannot attach a different payload to a valid envelope. The per-hop sequence number gives the relay its own anti-replay window.
- **Header MAC** (SipHash-2-4, 64 bits) covers the header only, as BRIEF §3 requires. The packet kind is hashed in as a domain byte, so a MAC for one layout never validates another.
- **Control frames** are `type (u8) | length (u16) | body`. Unknown types are skipped, so the registry can grow. A known frame with trailing bytes is an error. Reserved codes: `NACK` 0x06, `FEC_REPAIR` 0x07, `POP_HANDOVER` 0x08. Node, route, token and receipt frames take 0x10–0x18. Types 0x80–0xFF are left for experiments.
- **`PATH_STATUS` acknowledges with ranges, not a bit mask.** It carries the largest `path_seq` received, a first range below it, and up to 16 further `(gap, length)` ranges, encoded as in QUIC ACK frames. A fixed 64-bit mask, as first sketched, covers only 64 packets: at 50 Mbit/s a path receives about 100 packets between two 20 ms reports, so packets that arrived would be counted as lost and every loss, rerouting and congestion decision would be wrong. The frame may travel on any path; `path_id` names the path it describes, so a dying path is still reported through the others.
- **Feedback cadence is part of the protocol, not a tuning detail.** A node sends `PATH_STATUS` for a path every 20 ms while data flows on that path (sent or received within the last second), at once on every gap, and only about once a second when the path is idle. Silence detection uses the cadence the peer is expected to follow, measured from the later of the last reception and the start of activity. Without the idle rate, feedback alone would cost about 3.5 KB/s per path, gigabytes a month on a phone's cellular link, and the battery that goes with it.
- **Return path through the mesh.** Downstream packets from the PoP reach the exit relay as ordinary datagrams on its cellular link. The relay keeps a bounded table keyed by `(session_id, path_id)`, learnt from upstream traffic, that maps each relayed path to the envelope (route label, previous hop, token) to use on the way back, and sets the `DOWNSTREAM` envelope flag. An entry expires with the path. The PoP needs no knowledge of the mesh.
- **Opaque bodies.** The Noise handshake messages and the token itself are carried as opaque bytes; their own formats are defined with `tresse-node` (PR 13) and the tokens (PR 16).
- **Node identifiers** are 8 bytes, derived per relationship from public keys, so two lenders cannot correlate one borrower. Route chains hold at most five of them, matching the five-hop ceiling.
- **Session identity** stays the 32-bit `session_id` of the header, stable across paths.

## Consequences

- Every layout is fixed-size and decoded without allocation; malformed input returns an error, covered by property tests and a fuzz target.
- 32-bit counters wrap; comparisons use serial arithmetic (`tresse_proto::seq`).
- Changing any layout requires a new ADR and, if incompatible, a new version number.
