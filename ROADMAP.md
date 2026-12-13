# tresse — roadmap to the MVP

Sequence of pull requests leading to the MVP defined in [BRIEF.md](BRIEF.md), section 1a: **a mesh with total bonding on iOS and Android, with a Linux PoP**.

Rules:

- One pull request per line. Each is small, testable on its own, and ends with a report in `docs/reports/` whenever it measures something.
- Do not start a phase before the gate of the previous one is passed. A failed gate is a result: write it up, then stop or change the plan.
- iOS and Android advance together from PR 11, on the same core; only the shells differ.
- Mesh logic is debugged in the simulator (PR 22) before touching a radio.

## Phase 0 — Is it feasible? (throwaway code, in `spikes/`)

| PR | Content | Done when |
|---|---|---|
| 1 | Repository skeleton: Rust workspace, CI (format, lint, tests), `CLAUDE.md`, `docs/reports/` | CI green on an empty workspace |
| 2 | iOS spike: bare packet tunnel extension, two UDP flows, one bound to Wi-Fi and one to cellular, tunnel up | Both flows carry traffic at once for an hour; memory footprint recorded |
| 3 | iOS spike, **the decisive test** (BRIEF 1a, spike 0): Wi-Fi Aware link and shared-access-point link to another iPhone, keepalives, relay to cellular; one hour, screen locked, battery then mains, normal then low-power mode | Report stating when each link drops and why |
| 4 | Android spike: VPN service, sockets bound per network, Wi-Fi Aware from a foreground service, relay to cellular | Same report as PR 3, for Android |

### What PRs 2 and 3 must establish on iOS

Each item ends with yes, no, or "yes under this condition", with the iOS version and the iPhone model. Results go to `docs/reports/ios-capabilities.md`.

| # | Question | PR |
|---|---|---|
| 1 | Two simultaneous flows from the extension, one bound to Wi-Fi and one to cellular | 2 |
| 2 | Memory footprint of the core under the extension's ceiling | 2 |
| 3 | Coexistence with the system's own use of cellular alongside Wi-Fi | 2 |
| 4 | A Wi-Fi Aware link held by the extension: possible or not, how many peers, what jitter | 3 |
| 5 | A link through a shared access point: does it survive a locked screen? | 3 |
| 6 | Relaying to cellular for one hour, on battery then on mains, in normal then in low-power mode | 3 |
| 7 | Relaying from the extension when the phone is a client of another iPhone's personal hotspot, and when it is the host | 3 |
| 8 | Wi-Fi Aware held by the app instead of the extension, with packets handed between the two: does this get round the limit, or does suspension of the app close everything? | 3 |
| 9 | Recovery after a drop: time to find a peer again and restore the link with no user action | 3 |
| 10 | Persistence of Wi-Fi Aware pairing over several days | 3 |

These tests need two iPhones, a developer account and a person to run them; they cannot be done from CI.

**Gate 0.** Shape of the mesh on iOS: in the background, or only with the phone in use or on mains. Record the decision in BRIEF section 17a.

## Phase 1 — The core, on the bench, no phone

| PR | Content | Done when |
|---|---|---|
| 5 | `tresse-proto`: header, control frames, reserved fields (route label, hop counter, lending token), encode and decode | Round-trip and fuzz tests pass |
| 6 | `tresse-bench`: `netem` scenarios, trace replay, baselines (plain WireGuard, Speedify) | Baseline table produced by one command |
| 7 | `tresse-core`: per-path state machine, path validation, anti-amplification cap, state feedback every 20 ms | Property tests on the state machine; amplification test fails closed |
| 8 | `tresse-crypto`: embedded user-space WireGuard as an off-path module | Interoperates with a stock WireGuard peer |
| 9 | `tresse-pop`: Linux PoP over UDP, one session per device, egress | Carries traffic from the harness client |
| 10 | `tresse-client`: command-line harness for macOS and Linux; two paths; interactive duplication, bulk on the best path with switch on suspicion | End-to-end traffic over two paths through the PoP |

**Gate 1.** Rerouting under 50 ms on the bench; no amplification possible.

## Phase 2 — One phone

| PR | Content | Done when |
|---|---|---|
| 11 | `tresse-ffi`: C interface; iOS and Android artefacts built by CI | Both artefacts link into empty apps |
| 12 | iOS app and packet tunnel extension: Wi-Fi + cellular | Conformance tests pass on device; within the extension's memory ceiling |
| 13 | Android app and VPN service: Wi-Fi + cellular | Same conformance tests pass |
| 14 | Per-path log, position stamping with consent, trip report; first TestFlight submission with the simplest perimeter | Three Paris–Bordeaux trips measured against the baselines |

**Gate 2.** Does a video call hold better than with Speedify and than the system alone? If not, stop here or rethink.

## Phase 3 — Pooling through a shared access point

| PR | Content | Done when |
|---|---|---|
| 15 | `tresse-node`: discovery, mutual authentication, the "local link" abstraction, access-point adapter | Two devices find and authenticate each other; a fake announcer is rejected |
| 16 | Relay without content keys, hop key; the PoP accepts several ingress paths per session | A session uses a peer's cellular link; the relay cannot read the payload |
| 17 | Lending tokens: grant, limits (rate, volume, duration, classes), revocation, signed receipts, ledger | Limits enforced by the lender; revocation closes the path without breaking the session |
| 18 | Reconnection: rotating identifier, proof of possession, fresh hop key, counters resumed | Two devices that meet again resume with no user action; a bystander cannot link two encounters |
| 19 | Scheduler over N paths: carrier diversity, flow pinning, fair share (lending spread over lenders, max-min at each relay) | Fairness properties hold in simulation and on devices |
| 20 | Interface on both systems: pairing by code, consent, limits, balances | A non-technical user can pair and lend in under a minute |
| 21 | USB pooling on the harness | Several tethered phones used at once; count per host recorded |

**Gate 3.** Measured gain with 2, 4 and 6 phones, iPhones and Android phones mixed, on one carrier then on several (BRIEF Q31).

## Phase 4 — Mesh

| PR | Content | Done when |
|---|---|---|
| 22 | `tresse-sim`: N virtual nodes; path-vector advertisements, label routes, five-hop ceiling, delegated tokens, split and merge of the pool | No loop under any topology change; a pool survives the departure of any node |
| 23 | Wi-Fi Aware adapter for Android | Mesh of Android phones with no access point |
| 24 | Wi-Fi Aware adapter for iOS, within what gate 0 allows | Mesh of iPhones with no access point, in the conditions gate 0 established |
| 25 | Single-flow aggregation (`STRIPE`) on paths measured stable; final MVP report | The decision gate of BRIEF section 1a, answered with measurements |

## Notes

- Phases 1 to 3 already yield a product comparable to Speedify, with tokens on top. Phase 4 is the only one that depends on what Apple allows.
- Wi-Fi Aware between iOS and Android is a goal, not a criterion, until the vendors' interoperability is fixed (BRIEF section 17a). Mixed pools go through the shared access point.
- Everything outside the MVP (FEC, reinjection, TCP replacement, portals, router, multi-PoP, kernel path) stays in BRIEF section 12 and comes after the final MVP report.
