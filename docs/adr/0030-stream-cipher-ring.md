# 0030 — The stream cipher through ring

Status: accepted. Amends ADR 0010 (the implementation, not the format).

## Context

Proxied TCP and relayed UDP are sealed by `tresse_crypto::stream`
(ChaCha20-Poly1305, one key per direction, a counter as nonce). It used
the RustCrypto crates built without target features: portable code, no
vector instructions. The micro-benchmark showed it as the most
expensive step of a packet, three times the embedded WireGuard that
seals the same bytes with the same algorithm.

## Decision

`ring` 0.17 (`aead::CHACHA20_POLY1305`, `LessSafeKey`). It is already in
the tree (boringtun seals WireGuard with it), ships assembly for x86-64
(AVX2, AVX-512 where present) and aarch64 (NEON), chosen at run time.
No new dependency in `Cargo.lock`; `chacha20poly1305` stays as a
dev-dependency, for a test that each implementation opens what the
other sealed.

The wire format is unchanged: `counter (8, big endian) ‖ ciphertext ‖
tag (16)`, nonce = 4 zero bytes then the counter.

One change for callers: `open` needs room for the ciphertext and its
tag in the output buffer (ring opens in place); the plaintext is its
first `len - 24` bytes.

## Measurements

`tresse-bench micro`, seal and open of one packet, nanoseconds:

| Host | Case | Before | After |
|---|---|---|---|
| x86-64 (development container) | stream, 1400 bytes | 4852 | 1536 |
| | stream, 160 bytes | 3157 | 437 |
| | WireGuard, 1400 bytes (reference) | 1590 | 1590 |
| aarch64 Linux (CI runner) | stream, 1400 bytes | 6031 | 3009 |
| | stream, 160 bytes | 1052 | 791 |
| | WireGuard, 1400 bytes (reference) | 2948 | 3073 |
| aarch64 macOS (CI runner, Apple silicon) | stream, 1400 bytes | 8523 | 3457 |
| | stream, 160 bytes | 1373 | 861 |
| | WireGuard, 1400 bytes (reference) | 2834 | 3318 |

The stream cipher now costs what the embedded WireGuard costs for the
same bytes, on the three hosts: 2.0 times less than before on ARM Linux,
2.5 times less on Apple silicon, 3.2 times less on x86-64. The reference
rows did not change in code: their spread (4 to 17 %) is the noise of
shared runners, to be kept in mind when reading the others.

The micro-benchmark runs on both ARM runners at each push
(`.github/workflows/linux.yml`, `ios.yml`).

## Limits

- An iPhone is not a CI runner: the Apple silicon figure is the nearest
  measure available before a device test.
- ring builds C and assembly: a cross-compilation needs the target's C
  toolchain (the iOS and Android jobs already have it for boringtun).
