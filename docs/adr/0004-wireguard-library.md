# 0004 — Embedded WireGuard library and crypto crate boundaries

Status: accepted (PR 5).

## Context

BRIEF section 3: `tresse` carries opaque payloads; protection is a module
(`seal`/`open`) off the data path. On iOS and Android no kernel WireGuard is
available to apps, so the MVP embeds a user-space WireGuard (`wg-embedded`).
The session between a device and its PoP also needs header MAC keys (ADR 0002).

## Decision

- **`boringtun` 0.7.1**, `default-features = false`, through its slice API
  (`Tunn::encapsulate/decapsulate/update_timers`): no sockets, no threads,
  the caller provides every buffer. It is the most deployed Rust
  implementation (Cloudflare WARP) and builds for all our targets.
- **GotaTun** (Mullvad's maintained fork, MPL-2.0, `gotatun-noise` 0.1.0) is
  reconsidered when its noise crate stabilises: its packet types allocate on
  the heap today, and it is two weeks old.
- **`snow` 0.10** for the session handshake (Noise IK, unmodified), with only
  the ChaChaPoly / BLAKE2s / X25519 back-ends compiled.
- `tresse-crypto` uses `std`. It is not part of the embeddable core
  (ADR 0003): a kernel or firmware integration provides its own crypto behind
  the same `CryptoModule` contract.

## Consequences

- WireGuard's replay window is 1024 packets. Payloads duplicated by `tresse`
  are identical bytes, so the second copy is rejected by WireGuard as a
  replay: this is intended, `tresse` deduplicates before anyway. Reordering
  across paths beyond 1024 packets would drop packets; at 1 Gbit/s and
  1400-byte packets that is about 11 ms of skew, more than the scheduler lets
  paths diverge for one flow (flow pinning, ADR 0001 / PR 4). To watch in
  gate B.
- `boringtun` and `snow` pull two generations of RustCrypto (`aead` 0.5 and
  0.6, `blake2` 0.10 and 0.11). Binary size cost, measured in the iOS memory
  budget (PR 12); unifying is a reason to move to GotaTun later.
- Interoperability with stock WireGuard (`wireguard-go`, kernel) is tested in
  the namespace end-to-end of PR 8, where real sockets exist. PR 5 tests two
  embedded peers against each other.
- Handshake packets are MACed with a key derived from the PoP's static public
  key (`handshake_mac_key`), as WireGuard's `mac1`: a PoP spends no
  Diffie-Hellman on packets from someone who does not know its key.
- RUSTSEC-2026-0620 (curve25519-dalek AVX-512 backend) is ignored in
  `deny.toml`: x25519 is unaffected and 4.1.x only uses that backend on
  nightly. The exception goes when boringtun moves to curve25519-dalek 5.1.
