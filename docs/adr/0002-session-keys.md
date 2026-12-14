# 0002 — Session establishment and header MAC keys

Status: accepted
Date: 2026-12-13

## Context

The header MAC (ADR 0001) needs a key shared by the device and its PoP, "keyed from the control channel" (BRIEF §3). The crypto module sits on top of `tresse` and is replaceable: the MVP uses an embedded WireGuard whose session keys `tresse` cannot see. The PoP must also keep one stable identity per device whatever its paths (BRIEF §4d), and resist spoofed handshakes.

## Decision

- **Device identity** is a static X25519 key pair per device. The PoP's static public key is configured on the device.
- **Handshake**: Noise `IK` (the initiator knows the responder's static key), via `snow`, unmodified, carried in `HANDSHAKE` frames inside control packets. One round trip.
- **Before keys exist**, handshake control packets are MACed with a key derived from the PoP's static public key (as WireGuard's `mac1`): an attacker who does not know the PoP's key cannot make the PoP spend work. The handshake itself provides authentication.
- **Session identifier**: the initiator uses a random temporary `session_id` in its handshake; the PoP assigns the real one in its response, unique among its sessions. The PoP binds it to the device's static key, so a device that reconnects (new handshake, new paths) gets back its identity.
- **Header MAC keys**: two 128-bit keys, one per direction, derived from the Noise split (the two transport keys of the finished handshake) with BLAKE2s in keyed mode, with distinct labels.
  - The first version derived them from the handshake hash. That was a defect: the hash covers only public keys and ciphertexts, so an observer of the handshake could compute the keys.
  - Fixed with the stream keys of ADR 0010, which come from the same split under another label.
- **Rekeying** every 2 minutes or 2³⁰ packets, whichever comes first, through a new handshake on the existing session. The `KEY_PHASE` header flag (0x08) flips with each new key; receivers keep the previous key for one RTT plus the reorder window, then drop it.
- **Paths do not handshake.** A new path of an established session proves itself by `PATH_CHALLENGE`/`PATH_RESPONSE` under the session's MAC key.
- **Nodes of a pool** (PR 13) reuse the same machinery: Noise `IK` between devices of one account, Noise `XX` with explicit consent for others; the hop key comes from the lending token.

## Consequences

- The MVP runs two handshakes: this one, and WireGuard's inside the tunnel. Accepted for now; the `noise-wg` crypto module (BRIEF §3) can later carry the payload under the same handshake and remove the second.
- `snow` and BLAKE2s run outside the embeddable core (in `tresse-crypto` and the platform glue); the core only receives keys. This keeps the core free of allocation (ADR 0003).
