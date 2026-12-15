# tresse — roadmap to the MVP

Sequence of pull requests leading to the MVP defined in [BRIEF.md](BRIEF.md), section 1a: **a mesh with total bonding on iOS and Android, with a Linux PoP**.

Order of work: **the core first, then Linux only (client ↔ PoP), then the iOS client and tunnel in a mesh, then Android.** The mesh logic is written in the core and proven in simulation and between Linux nodes before any radio is touched.

Rules:

- One pull request per line, stacked: branch `feat/<name>` (or `fix/<name>`), based on the branch of the previous line. Each is small, testable on its own, and ends with a report in `docs/reports/` whenever it measures something.
- Do not start a phase before the gate of the previous one is passed. A failed gate is a result: write it up, then stop or change the plan.
- Rust everywhere; Swift or Kotlin only where the platform requires it (see `CLAUDE.md`).
- The iOS spike runs in parallel with phase A, off the stack, because its answers shape phase C.

## Spike S1 — iOS local links (off the stack, in parallel with phase A)

Branch `feat/spike-ios-local-links`, throwaway code in `spikes/ios-local-links/`: a bare packet tunnel extension on two iPhones holding a Wi-Fi Aware link and a shared-access-point link to the other phone, keepalives, relay to cellular, a timestamped log of every drop; plus a Rust probe binding BSD sockets to Wi-Fi and to cellular with `IP_BOUND_IF` from inside the extension.

### What S1 must establish on iOS

Each item ends with yes, no, or "yes under this condition", with the iOS version and the iPhone model. Results go to `docs/reports/ios-capabilities.md`.

| # | Question |
|---|---|
| 1 | Two simultaneous flows from the extension, one bound to Wi-Fi and one to cellular (from Rust, with `IP_BOUND_IF`; `NWConnection` as fallback) |
| 2 | Memory footprint of the core under the extension's ceiling |
| 3 | Coexistence with the system's own use of cellular alongside Wi-Fi |
| 4 | A Wi-Fi Aware link held by the extension: possible or not, how many peers, what jitter |
| 5 | A link through a shared access point: does it survive a locked screen? |
| 6 | Relaying to cellular for one hour, on battery then on mains, in normal then in low-power mode |
| 7 | Relaying from the extension when the phone is a client of another iPhone's personal hotspot, and when it is the host |
| 8 | Wi-Fi Aware held by the app instead of the extension, with packets handed between the two: does this get round the limit, or does suspension of the app close everything? |
| 9 | Recovery after a drop: time to find a peer again and restore the link with no user action |
| 10 | Persistence of Wi-Fi Aware pairing over several days |

These tests need two iPhones, a developer account and a person to run them; they cannot be done from CI.

**Gate S1.** Shape of the mesh on iOS: in the background, or only with the phone in use or on mains. Record the decision in BRIEF section 17a. Needed before PR 19.

## Phase A — The core (no I/O)

| PR | Branch | Content | Done when |
|---|---|---|---|
| 1 | `feat/skeleton` | Rust workspace; GitHub Actions for Linux (format, lint, cargo-deny, tests on x86_64 and arm64), iOS (macOS runner: host tests, device and simulator builds, Xcode build once the app exists) and Android (NDK builds per ABI, Gradle build once the app exists); `CLAUDE.md`; `docs/{adr,reports,research}` | All three workflows green |
| 2 | `feat/proto` | `tresse-proto`: 32-byte header and compact form, "already protected" flag, reserved fields (route label, hop counter, token id), control frames including node, route, token and receipt frames; encode and decode; ADR on the format | Round-trip property tests and fuzz target; malformed input rejected without panic |
| 3 | `feat/path` | `tresse-core` path: state machine, path validation, anti-amplification cap, anti-replay window, MAC checked before any state change, RTT and loss estimation, state feedback every 20 ms, suspect detection, gradual return to service | Property tests on transitions; amplification test fails closed |
| 4 | `feat/session` | `tresse-core` session and scheduler over N paths: `CTRL` duplicated, `RT` duplicated on the two best uncorrelated paths with first-copy delivery and deduplication, `BULK` flowlets with switch on suspicion and flow pinning; deterministic in-memory link simulator | Rerouting < 50 ms in simulation, session never lost |
| 5 | `feat/crypto` | `tresse-crypto`: crypto module trait, `null` and `wg-embedded` modules, header MAC key derivation; ADR on the WireGuard library | Interoperates with a stock WireGuard peer |

**Gate A.** Rerouting under 50 ms in simulation; no amplification possible. Report `docs/reports/gate-a.md`.

## Phase B — Linux only (client ↔ PoP)

| PR | Branch | Content | Done when |
|---|---|---|---|
| 6 | `feat/io` | `tresse-adapt` (I/O-free classification and flow labels); `tresse-io`: packet device trait, interface-bound UDP sockets, TUN, event loop driving the I/O-free core | Loopback tests pass |
| 7 | `feat/pop` | `tresse-pop`: one session per device with a stable identity, several ingress paths per session, TUN egress with NAT | Accepts a two-path session from a test peer |
| 8 | `feat/client` | `tresse-client` for Linux: TUN, N interface-bound paths, routes and MSS clamping, minimal `tresse-ctl`; end-to-end test in network namespaces | Traffic crosses the tunnel; one link cut without losing the session, in CI |
| 9 | `feat/bench` | `tresse-bench`: `netem` scenarios, trace replay, plain WireGuard baseline, RTP-like probe for perceived outage | Baseline table produced by one command |
| 9b | `feat/rate-control` | Per-path rate control and priority of interactive over bulk at the sockets (the two misses of PR 8: bulk recovery after a cut, interactive loss under saturation) | The bench shows both improved against PR 9's numbers |
| 10 | `feat/usb-pooling` | USB pooling on the Linux client: tethered phones detected and used as paths, hot-plugged and unplugged while the client runs (ADR 0008) | Several tethered phones used at once; count per host recorded |
| 10a | `feat/profiling` | Profiling and optimisation of the core: micro-benchmarks of the per-packet work (`tresse-bench micro`), instruction-count profiles (`bench/profile.sh`, callgrind), CPU per Gbit/s in the namespace test; hot spots removed; numeric targets recorded | Targets met or the gap reported with measurements |
| 10b | `feat/streams` | Reliable streams for unstable links (ADR 0009): tagged payloads with acknowledged-or-lost outcomes in `tresse-core`, BBR-style pacing, re-evaluation of paths (shadow copies, probing with real data, fresh measurements after an outage); `tresse-stream` (`no_std`, no allocation): multiplexed streams, zero round-trip opening, exact per-byte repair, credit flow control; simulator of unstable mobile links | One stream over three unstable mobile links delivers more than the best single link, with stalls under 1.5 s (`docs/reports/streams.md`) |
| 10c | `feat/tcp-proxy` | Split TCP proxy (ADR 0011): stream payloads sealed with keys from the handshake (ADR 0010), streams in the driver, capture by TPROXY on the Linux client, kernel TCP towards the server at the PoP behind a deny list, each connection carried in a stream | One TCP download aggregates two links in namespaces and holds under loss better than plain TCP |
| 10c2 | `feat/user-tcp` | User-space TCP termination (smoltcp, ADR 0012) for platforms without TPROXY (iOS first): packets from a TUN or `packetFlow` terminated in Rust and carried in streams; tested on Linux behind a TUN (`capture = "user"`) | Same end-to-end test as 10c through the user-space stack |
| 10c4 | `fix/path-robustness` | Loaded or paused host: no idle spin, host pauses detected and not taken for path failures, standby paths probed fast while the session carries data (report `host-load.md`) | A 200 ms pause of either end costs no loss and no throughput in simulation; an idle session sleeps |
| 10c5 | `feat/reinjection` | Reinjection (BRIEF 4b, ADR 0013): copies of bulk payloads kept in a bounded stash; those in flight on a path declared suspect are sent again on a path still in service, receiver dedup by `global_seq` | No bulk payload missing after a path cut in simulation; cost per packet stated |
| 10c3 | `feat/pop-shards` | PoP sharded per core together with its egress (moved from 10c); done in 10f2 | PoP throughput scales with cores in the bench (to measure on the PoP VM with several clients) |
| 10d | `feat/udp-relay` | UDP relay (ADR 0014): selected UDP captured from the TUN in Rust, carried as unreliable datagrams sealed by the stream AEAD, sent from one PoP socket per application socket behind the egress deny list; real-time flows in the interactive class | A UDP flow crosses the relay both ways; one public port per application socket; policy and filtering applied |
| 10d2 | `feat/udp-stripe` | One relayed flow striped over every path; reorder buffer at the receiver with a deadline that follows the delay gap between paths (ADR 0016); path probes (TTL < 32) left in the tunnel so ping and traceroute show every hop | A striped UDP flow beyond any single link in the bench (`iperf3 -u`, mode `udp-wg`); the aggregated QUIC flow needs a QUIC implementation in the bench, a dependency still to agree on |
| 10d2b | `feat/ip-infra` | IPv6 inside the tunnel (client, PoP routing, NAT66) and paths to a PoP over IPv6; the relay counts as one IP hop (TTL carried); UDP fragments joined before relaying, large datagrams in pieces, fragmented again towards the device (ADR 0017) | ping, traceroute, large and fragmented packets, sustained UDP and ICMP, a link cut, TCP: over IPv4 and IPv6 end to end |
| 10d3 | `feat/path-management` | Path management from Multipath QUIC (ADR 0015), in four steps: `PATH_ABANDON` from any path; backup paths signalled by the peer (`PATH_PREFERENCE`); retirement and reuse of path identifiers with a per-path MAC key and `PATH_CREDIT`; identifiers that cannot be linked across paths (design decided with BRIEF 4d first). This pull request: the first three steps | The tests of ADR 0015, one per step (steps 1 to 3 done) |
| 10e | `feat/ecn` | ECN marks read at the egress and fed to per-path rate control; pacing extended to bulk IP packets | Queueing delay under load reduced in the bench, without loss of throughput |
| 10f | `feat/interactive-fec` | Forward error correction for every interactive UDP flow, whatever its protocol (calls, video, games): sliding-window code over GF(256) written in-house, flows found interactive by marking, ports or behaviour, repair rate adapted to the loss the receiver reports, repairs only in spare room; unmarked interactive flows striped over paths, marked calls duplicated, both protected (ADR 0018) | An interactive flow keeps its packets through random and burst losses and a link cut, in the bench, at a repair overhead that follows the loss |
| 10f2 | `feat/offloads` | Kernel offloads and a sharded PoP (ADR 0019): TUN offload on Linux (super-packets split on read, coalesced by GRO on write), batched device writes, UDP segmentation offload and `recvmmsg` on the path sockets, on the client and the PoP; PoP sharded per core (10c3), each session's datagrams steered to its shard by a BPF program on the `SO_REUSEPORT` group, one TUN queue per shard; XDP not taken | CPU per Gbit under the profiling targets at both ends, throughput and system calls per packet measured with each offload on and off, no datagram crossing shards (`docs/reports/offloads.md`) |
| 10f3 | `feat/relay-engine` | The relay logic above the core taken out of the driver into an I/O-free engine (`tresse-relay`, ADR 0020): session, crypto module, classifier, the one stream cipher, FEC of relayed flows; the driver becomes an adapter; first test of two engines in simulated time | Workspace tests unchanged and green; a protected call over two lossy paths gives the same exact result on every run |
| 10f4 | `feat/sim` | Discrete-event simulator: seeded link models (delay, jitter, shaping, bursts, mobile), the proxy's flow logic without I/O, applications (call, video, bulk, bursts of flows); the FEC, striping and load tests moved there with exact thresholds, the real-time ones kept as smoke tests | Every quality test replayable from its seed; none depends on the CPU of the machine running it |
| 10g | `feat/stability` | Long soak tests on recorded mobile traces; PoP deployment kit for a small GCP VM | 24 h without a session loss; deployment by one script |

**Gate B.** Rerouting under 50 ms under `netem`. Report `docs/reports/gate-b.md`.

**Deployment.** The PoP runs on a small GCP VM; its systemd unit and provisioning script come with the first deployment.

## Phase C — iOS client and tunnel, in a mesh

| PR | Branch | Content | Done when |
|---|---|---|---|
| 11 | `feat/ffi` | `tresse-ffi`: C interface to the client tunnel (ADR 0022). The shell hands IP packets in and gets them back through a callback; Rust owns sockets, handshake and session (`tresse-client::tunnel`, shared with the Linux daemon); paths come and go at run time; header kept by hand, XCFramework built by CI on macOS | A C program links and runs against it in CI (Linux, macOS); end-to-end test through the C functions against a PoP |
| 12 | `feat/ios-tunnel` | `apps/ios`: packet tunnel extension delegating to Rust through `tresse-ffi` (packets, interface changes from `NWPathMonitor`), one-screen SwiftUI app (switch, configuration text, per-path state); project generated by XcodeGen. The sockets, bound to Wi-Fi and cellular, and the event loop are in Rust since PR 11 | CI builds app and extension for the simulator. On device: tunnel up, two paths, under the memory ceiling |
| 13 | `feat/node` | `tresse-node`: identity, discovery message, mutual authentication (Noise), local-link abstraction, rotating identifier, reconnection with proof of possession and fresh hop key | A fake announcer is rejected; two devices that meet again resume with no user action; a bystander cannot link two encounters |
| 14 | `feat/relay` | Keyless relay with hop key; a path through a peer is an ordinary path for the scheduler; PoP ingress through a relay | In namespaces: a session leaves through a peer's link; the relay cannot read the payload |
| 15 | `feat/mesh` | `tresse-sim` with N virtual nodes; path-vector advertisements, label routes, five-hop ceiling, split and merge of the pool | No loop under any topology change; the pool survives the departure of any node |
| 16 | `feat/tokens` | Lending tokens: limits, narrowing delegation, revocation, signed receipts, persistent ledger; automatic unlimited token within one account | Limits enforced by the lender; revocation closes the path without breaking the session |
| 17 | `feat/fair-share` | Lending spread over lenders, max-min per source at each relay, transit counter, optional credit limit | Fairness properties hold in simulation |
| 18 | `feat/ios-ap-link` | Shared-access-point local link in Rust (same adapter as on Linux); Bonjour in Swift only if multicast is unreachable from Rust | **First iOS mesh**: iPhones pooled through an access point |
| 19 | `feat/ios-wifi-aware` | Wi-Fi Aware: pairing and link set-up in Swift (the API requires it), datagrams handed to Rust; within what gate S1 allows | Mesh of iPhones with no access point, in the conditions gate S1 established |
| 20 | `feat/ios-ui` | Pairing by code, consent, limits, balances (logic in Rust, thin SwiftUI); per-path log with position on consent; trip report; first TestFlight submission | A non-technical user can pair and lend in under a minute |
| 21 | `feat/stripe` | Single-flow aggregation (`STRIPE`) on paths measured stable; iOS report | Decision gate of BRIEF section 1a, for iOS |

PRs 16, 17 and 21 do not block the first mesh demonstration of PR 18.

## Phase D — Android

| PR | Branch | Content | Done when |
|---|---|---|---|
| 22 | `feat/android-lib` | Android library per ABI through JNI in Rust | Links into an empty app |
| 23 | `feat/android-vpn` | Foreground VPN service (minimal Kotlin), sockets bound per network handed to Rust, shared-access-point link | Same conformance tests as iOS; mixed pool through an access point |
| 24 | `feat/android-wifi-aware` | Wi-Fi Aware adapter; final MVP report | Decision gate of BRIEF section 1a |

## Notes

- Phases A and B already give a Linux product comparable to plain bonding; phase C adds the phone and the mesh. Phase C is the only one that depends on what Apple allows.
- Wi-Fi Aware between iOS and Android is a goal, not a criterion, until the vendors' interoperability is fixed (BRIEF section 17a). Mixed pools go through the shared access point.
- Everything outside the MVP (FEC, reinjection, TCP replacement, portals, router, multi-PoP, kernel path) stays in BRIEF section 12 and comes after the final MVP report.
