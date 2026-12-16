# Hardware acceleration: where it pays in tresse

Date: 2026-12-14. Review of the code up to PR 13 (`feat/streams`) against
the measurements of PR 12 (`docs/reports/profiling.md`). No new measurement.
Question: which parts of tresse would gain from NIC offloads, kernel bypass
(DPDK, AF_XDP, XDP) or SIMD, as BRIEF section 0 asks to use them "whenever
they are available"?

**Update 2026-12-16.** Steps 1, 2 and 4 of the priorities below are done on
main: TUN offload, UDP GSO, `recvmmsg` and a sharded PoP (ADR 0019,
`docs/reports/offloads.md`: 811 → 3196 Mbit/s, PoP CPU 1.60 → 0.31 s/Gbit),
and the TCP proxy (ADR 0011, ADR 0012). The findings below describe the code
as it was on 2026-12-14; the priority table shows the current status.

## Where the time goes today

From `docs/reports/profiling.md` (client, WireGuard, namespaces):

| Part | Cost per 1400-byte packet |
|---|---|
| Core (`tresse-core`, send and receive) | ~0.17 µs |
| WireGuard (`boringtun`, encapsulate and decapsulate) | ~1.6 µs |
| System calls and runtime | ~8 µs |
| Total client CPU | ~10 µs (0.92 s per Gbit) |

The core is about 50 times cheaper than everything around it. Acceleration
belongs at the boundary with the kernel first, then in crypto, almost never
in the core.

## Findings from the code

- `tresse-io` uses no UDP GSO/GRO, no TUN offload, no `recvmmsg`/`sendmmsg`,
  no `SO_REUSEPORT` (checked on `feat/streams`). The `tun-rs` 2 dependency
  already supports TUN offload.
- `boringtun` 0.7.1 encrypts data packets with `ring`'s ChaCha20-Poly1305
  (`noise/session.rs`), which is hand-written assembly using AVX2 on x86-64
  and NEON on ARM. RustCrypto `chacha20poly1305` is used only for the
  handshake and cookies (`noise/handshake.rs`, `noise/rate_limiter.rs`), a
  cold path.
- The header MAC is SipHash-2-4 over 32 bytes (`tresse-proto/src/mac.rs`):
  about 20 % of the core, about 35 ns.
- `tresse-stream/src/bits.rs` keeps one bit per stream byte and walks bits
  one at a time, with a 64-bit modulo per iteration, over several bitmaps
  per payload. Its cost is not measured: `tresse-bench micro` predates
  streams.

## Assessment, by technique

### 1. UDP GSO/GRO and TUN offload — do first

- **UDP GSO/GRO** (`UDP_SEGMENT`, `UDP_GRO`): one system call carries up to
  64 KiB; the NIC or the kernel splits and coalesces. Mozilla measured
  GSO/GRO ahead of `mmsg` on Linux and Android for Firefox's QUIC stack.
- **TUN offload** (`IFF_VNET_HDR`, TSO/USO via `TUNSETOFFLOAD`, UDP from
  kernel 6.2): reads TCP super-packets from the TUN. With both, wireguard-go
  reached about 10 Gbit/s on bare-metal Linux (Tailscale).
- **Constraint for tresse**: one GSO send goes to one destination with equal
  segment sizes. The per-packet scheduler interleaves paths, so the driver
  must group outgoing datagrams per path within each wake-up.
- `recvmmsg`/`sendmmsg` only as a fallback where GSO is missing. `io_uring`
  adds little once GSO is in place.

### 2. The TCP proxy as structural offload — already planned (10c)

With TCP terminated by the kernel (ADR 0011), streams read and write large
byte buffers; the kernel does TSO, GRO and checksums. TCP no longer crosses
the TUN packet by packet. This is likely the largest single saving, and it
comes with the roadmap.

### 3. Multi-core PoP: RSS, `SO_REUSEPORT`, eBPF steering — after the proxy

- One `SO_REUSEPORT` socket per core, with an eBPF reuseport program that
  steers by the session identifier in the tresse header, not by the
  4-tuple. A session then stays on its core across NAT rebinding, which a
  4-tuple hash does not guarantee.
- Multiqueue TUN (`IFF_MULTI_QUEUE`), one queue per worker.
- gVNIC on GCP spreads receive queues by RSS. This is the per-core sharding
  deferred by PR 12; design it with the proxy's egress.

### 4. AF_XDP and XDP — later, above a few Gbit/s per PoP

- **AF_XDP**: zero-copy UDP ingress to user space while the kernel keeps
  TCP egress, NAT and everything else. The right step if one PoP must carry
  several Gbit/s. gVNIC XDP support: *unverified*.
- **XDP in the kernel** (BRIEF section 9): MAC check, deduplication and
  forwarding without leaving the kernel. The core's design (no allocation,
  no recursion, bounded stack) fits in principle; the eBPF verifier limits
  what can be ported. Not for the MVP.

### 5. DPDK — no, for this PoP

- A small GCP VM has two vCPUs; DPDK's poll-mode drivers busy-poll at
  least one of them.
- DPDK bypasses the kernel, while ADR 0011 uses the kernel's TCP for the
  proxy's egress and the PoP uses the kernel for NAT. Keeping them would
  need a user-space TCP/IP stack at the PoP: a rewrite.
- GCP supports DPDK with gVNIC, for network appliances sized for it.

**Proposal**: amend BRIEF section 0 ("use DPDK whenever available") to:
kernel offloads first, AF_XDP where kernel bypass is needed, DPDK only for
a dedicated appliance with cores to spare.

### 6. Crypto — already SIMD; limited headroom

- Data packets already go through `ring`'s assembly (AVX2, NEON).
- **AVX-512** (recent Intel on GCP, AMD Zen 4): `ring` does not use it;
  BoringSSL and OpenSSL do. Expected order of magnitude 1.3–2× on the
  crypto alone *(not measured here)*.
- **Parallel crypto across cores**, as in-kernel WireGuard does with ordered
  queues: useful for one heavy session once the PoP is sharded.
- **NIC crypto offload**: not applicable. Inline offload exists for IPsec,
  kTLS and MACsec, not for WireGuard; Intel QAT is not offered on GCP.
- **AES-GCM module** (AES-NI/VAES on servers, ARMv8 crypto extensions on
  phones): faster on hardware with AES units, but not WireGuard-compatible.
  Possible as a separate crypto module between tresse nodes only, since
  crypto is a module (BRIEF section 3). Low priority.

### 7. The core — SIMD not worth it

- SipHash over the header: ~35 ns. A MAC on AES-NI or PMULL, or 4-lane
  SIMD SipHash over a batch, would save tens of nanoseconds: negligible
  next to the system calls. Revisit only for an XDP fast path.
- `memcpy` is 12 % of the core: remove copies (encode the header in place,
  with headroom before the payload) rather than vectorise them.

### 8. `tresse-stream` bitmaps — measure, then fix algorithmically

- Add stream cases to `tresse-bench micro` (send, acknowledge, loss and
  repair, receive) before PR 10c.
- Expected fixes, in order: word-level operations on `u64` with
  `trailing_ones` / `count_ones`; a power-of-two window so the modulo
  becomes a mask; or a coarser granularity (per segment, or interval
  lists). A vectorised scan for the first non-full word only if still hot.

### 9. Phones — batching, not offload

- No offload is reachable from the iOS packet tunnel extension or the
  Android VPN service.
- The constraint is battery, not throughput: fewer wake-ups and work in
  batches matter most (`packetFlow.readPackets` already returns batches on
  iOS).
- Crypto already uses NEON through `ring`.

## Priorities

| # | Work | Where | Expected effect | Status |
|---|---|---|---|---|
| 1 | UDP GSO/GRO, TUN offload, per-path batching | `tresse-io` | Largest cut of the ~8 µs of system calls | Done (ADR 0019, `offloads.md`) |
| 2 | TCP proxy (kernel TCP, large buffers) | 10c | TCP leaves the TUN path | Done (ADR 0011, 0012) |
| 3 | Stream micro-benchmarks, word-level bitmaps | `tresse-bench`, `tresse-stream` | Unknown until measured | To do |
| 4 | PoP sharding, eBPF steering by session | `tresse-pop` | Scale with cores | Sharding done (ADR 0019); eBPF steering open |
| 5 | AF_XDP ingress | `tresse-pop` | Beyond a few Gbit/s per PoP | Later |
| 6 | AVX-512 or parallel crypto | `tresse-crypto` | Only if crypto leads the profile after 1–4 | Later |
| — | DPDK | — | Poor fit for a small VM and kernel TCP egress | Not planned |

Success measure for each step: CPU per Gbit for the client and the PoP in
`tests/e2e/netns.sh` (targets: under 1 s per Gbit on both, PoP not met at
PR 12), and the `profile` CI job for regressions.

## Sources

- tresse: `docs/reports/profiling.md`, `docs/adr/0004-wireguard-library.md`,
  `docs/adr/0009-streams.md`, `boringtun` 0.7.1 sources
  (`noise/session.rs`, `noise/handshake.rs`)
- [Tailscale: UDP throughput with GSO/GRO](https://tailscale.com/blog/quic-udp-throughput)
- [Tailscale: more throughput](https://tailscale.com/blog/more-throughput)
- [Mozilla: fast UDP I/O for Firefox (2025)](https://www.ce.cit.tum.de/fileadmin/w00cgn/cm/mir-2025/talks/2025-inden-talk-fast-udp.pdf)
- [quinn-udp](https://docs.rs/quinn-udp/latest/src/quinn_udp/unix.rs.html)
- [tun-rs offload support](https://docs.rs/tun-rs/2.8.1/src/tun_rs/platform/linux/offload.rs.html)
- [LPC 2024: WireGuard performance](https://lpc.events/event/18/contributions/1968/attachments/1534/3213/LPC24_%20WireGuard_perf.pdf)
