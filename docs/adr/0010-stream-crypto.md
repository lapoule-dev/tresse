# 0010 — Protection of stream payloads

Status: accepted (PR 10c).
Date: 2026-12-14

Supersedes the derivation of the header MAC keys in ADR 0002: from the
Noise split, not the handshake hash (see Decision).

## Context

Streams (ADR 0009) carry the bytes of proxied TCP connections between the
device and its PoP. BRIEF section 4c places the proxy before the crypto
module: these bytes must be protected like the tunnel's packets.

The crypto module of the MVP is an embedded WireGuard (boringtun,
ADR 0004). It protects IP packets only: on decapsulation it parses the inner
IPv4 or IPv6 header and refuses anything else. Stream payloads are frames,
not IP packets.

The alternative considered was to wrap each payload in a minimal IPv4
header so that it passes through WireGuard. It was rejected with the user:
- it costs 20 bytes per payload;
- it puts a fake IP layer in the data path;
- the native stream library (BRIEF section 4c) needs a protection of its
  own anyway.

## Decision

**Cipher.** ChaCha20-Poly1305 (crate `chacha20poly1305` 0.10, already in the
dependency tree through boringtun and snow), used in place without
allocation.

**Keys.** One 256-bit key per direction, derived from the session handshake
(ADR 0002):
- taken from the Noise split (the transport keys of the finished
  handshake) with keyed BLAKE2s, label `tresse v1 stream aead`;
- the header MAC keys come from the same split under another label;
- never from the handshake hash, which an observer can compute. That
  mistake was in the first derivation of the MAC keys and is fixed with
  this record.

**Wire format.** `counter (8 bytes) ‖ ciphertext ‖ tag (16 bytes)`:
- the nonce is four zero bytes then the counter;
- the counter starts at 0 for each key and never wraps;
- the associated data is the constant `tresse v1 stream`;
- overhead is 24 bytes per payload.

**Payload types.**
- `STREAM` (5): sealed frames.
- `STREAM_CLEAR` (6): frames in clear, with the null crypto module (bench,
  trusted networks).
- A receiver accepts only the type its cipher produces.
- Stream payloads never reach the IP crypto module, and IP payloads never
  reach the stream cipher.

**Duplicates and replays.**
- A payload sent on two paths (shadow or urgent copy) is the same bytes,
  so duplication reuses no nonce.
- Replays are rejected before the cipher, by the session's per-path
  anti-replay window under the header MAC. The stream layer also ignores
  bytes it already holds.

## Consequences

- One handshake keys both the header MACs and the streams. The second
  handshake that WireGuard runs inside the tunnel concerns IP packets only.
- No rekeying yet: neither the MAC keys nor the stream keys rotate (the
  rekeying of ADR 0002 is not implemented). The counter allows 2^64
  payloads per key; time-based rekeying comes with the session rekey.
- Keys never appear in logs: `StreamKeys` prints as `StreamKeys(..)`.
