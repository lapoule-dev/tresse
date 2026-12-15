# 0015 — Path management taken from Multipath QUIC

Status: accepted (not implemented yet)
Date: 2026-12-15

## Context

ADR 0009 lists ideas from Multipath QUIC (RFC 10069) that solve problems
tresse has. The maintainer decided to implement four of them. The current
gaps they close:

- **Closing a path is local.** `Session::close_path` closes a path at once
  on the side whose interface went away (ADR 0008), but the peer is not
  told: it waits for its silence detector. `CLOSE` ends the session and
  names no path.
- **No path can be reserved for backup.** A metered cellular link, a
  lender's cap or a low battery cannot keep a path out of everyday use while
  keeping it ready.
- **Path identifiers run out.** `path_id` is a `u8` and is never reused in
  a session, because the PoP keeps a closed path's replay window (ADR 0008).
  A long session with frequent hot-plug, or mesh routes later, meets the
  ceiling of 256 openings.
- **Paths are linkable.** `session_id` and `path_id` travel in clear. An
  observer who sees two paths, or one path before and after a NAT rebinding
  or a change of network, can tell they belong to one session.

## Decision

Implemented in this order, each one tested on its own. The wire format
changes only by new control frames until point 4.

### 1. `PATH_ABANDON`: close a named path from any path

- New control frame `PATH_ABANDON` (type `0x09`): `path_id` u8, `code` u16.
- Sent on any path in service, with the duplication of control traffic,
  and repeated until the peer's `PATH_STATUS` stops naming the path or a
  bounded number of attempts.
- The receiver closes the path at once: it gives back its tagged payloads
  (ADR 0009), unpins its flows, and keeps its replay window until the path
  is retired (point 3).
- Codes: `0` no error, `1` interface gone, `2` closed by the user or the
  configuration, `3` token revoked or expired, `4` validation failed,
  `5` idle timeout. Unknown codes are treated as `0`.
- `CLOSE` keeps its meaning: the whole session.

### 2. Backup paths signalled by the peer

- New control frame `PATH_PREFERENCE` (type `0x0A`): `path_id` u8,
  `status` u8 (`0` available, `1` backup), `status_seq` u32. A frame whose
  `status_seq` is not above the last one seen for the path is ignored, so
  reordering across paths cannot revert a change.
- Either end may send it; normally the end that owns the interface
  (configuration `metered = true` on a client path, a lender's cap, low
  battery).
- Scheduler rules for a backup path:
  - no new bulk or tagged data while at least one available path is in
    service;
  - interactive duplicates only when fewer than two available paths are in
    service;
  - reinjection (ADR 0013) may use it when no available path is in service;
  - shadow copies and probes within a byte budget per minute
    (configurable), so re-evaluation does not spend a metered allowance.
- Each end follows the stricter of its own choice and its peer's.
- This also provides what MPTCP's `MP_PRIO` needs (ADR 0009, MPTCP note).

### 3. Retiring and reusing path identifiers

- A path abandoned (point 1) and silent for one retirement delay (3 ×
  the largest smoothed RTT of the session, at least 1 s) is **retired** on
  both ends, which then free its replay window.
- Its identifier can be reused. Each reuse increments a **generation**
  kept by both ends for that identifier; it is not on the wire.
- The header MAC key becomes per path: `mac_key(path) = KDF(session MAC
  key, path_id, generation)`. A packet captured under an earlier generation
  fails the MAC check of the new path, which removes the reason ADR 0008
  gave for never reusing an identifier.
- A reused identifier is validated again (`PATH_CHALLENGE`) before it
  carries data, as any new path.
- New control frame `PATH_CREDIT` (type `0x0B`): the highest number of
  paths open at once that the sender accepts, bounded by its table
  (8 slots today, ADR 0003). A peer that would exceed it closes a path
  first or waits.

### 4. Identifiers that cannot be linked across paths

- The pair (`session_id`, `path_id`) in the header is replaced by a
  **connection identifier per path**, chosen by the receiver of the path
  and issued in advance (as `NEW_CONNECTION_ID` in QUIC). The PoP maps an
  identifier to a session and a path through a bounded table.
- A path changes identifier when its local address changes (NAT
  rebinding, new network) and at a configurable interval; old identifiers
  are retired after one retirement delay.
- The compact header keeps a 32-bit field. Collisions at the PoP are
  avoided by the issuer.
- This point changes the wire format (ADR 0001) and touches the hop
  envelope and the relays of BRIEF section 4d. Its detailed design is a
  separate step, decided with the rotating identifiers of BRIEF section 4d
  before it is built.

## Consequences

- Points 1 and 2 are new frames and scheduler rules. Old peers skip them:
  the parser returns unknown frame types as `Frame::Unknown` (ADR 0001).
  A peer that ignores `PATH_PREFERENCE` keeps using the path, so each end
  also applies its own choice locally.
- Point 3 adds one key derivation per path opening and 16 bytes per path;
  no change on the wire besides `PATH_CREDIT`.
- Point 4 needs a format version bump and a lookup table at the PoP; it
  ends the linkability of a session's paths for observers on the path, not
  for the PoP, which knows them all.
- Tests, per point:
  1. a path cut on one side is closed on the other within one RTT of a
     surviving path, in simulation and in the namespace test;
  2. a backup path carries no bulk while an available path works, and
     takes over within the rerouting target when it fails;
  3. 1,000 hot-plug cycles in one session without exhausting identifiers;
     a packet replayed from an earlier generation is rejected;
  4. a capture of two paths, or of one path across a rebinding, shows no
     common identifier.

## References

- ADR 0001 (wire format), 0003 (embeddable core), 0008 (interface
  pooling), 0009 (streams, Multipath QUIC note), 0013 (reinjection).
- [RFC 10069, Managing Multiple Paths for a QUIC Connection](https://www.rfc-editor.org/rfc/rfc10069.html)
