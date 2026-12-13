# tresse — Claude Code brief

A portable, low-latency multipath / bonding layer.

> Language: English for code, documentation and commit messages.
> Status: design brief. Nothing here is implemented yet.

## 0. Design decisions at a glance

- **Cryptography is off the data path.** `tresse` is a multipath transport for opaque payloads. Encryption is a separate, replaceable module that may reuse WireGuard's as is.
- **What is optimised**: latency, throughput, and very fast rerouting as soon as loss or degradation appears.
- **Design focus: highly unstable networks.** The core is general, but every mechanism is designed and judged first on links that fail often, change capacity within seconds and sometimes fail together (section 4a). A high-speed train is the reference worst case.
- **Runs everywhere**: one core, usable on OpenWrt, Linux, macOS, iOS, later Android and Windows.
- **Routable over the public Internet**: everything on the wire is UDP over IPv4 or IPv6.
- **Automatic sign-in on recognised public Wi-Fi**: captive portals of known networks are cleared without user action (section 4b).
- **Multi-PoP** is part of the design from the start.
- **Generic layer 2**: the layer offers a link service independent of the carried protocol. Ethernet is one profile among others; a native link layer may be designed if it proves worthwhile.
- **Programmable kernel data path**: on Linux the fast path must be able to run entirely in the kernel with eBPF.
- **Hardware offload**: use NIC offloads and kernel-bypass I/O (DPDK or others) whenever they are available.
- **Research plan** included (section 14): several goals go beyond published state of the art.

## 1. Mission

Build a multipath / bonding layer **of higher quality than what exists**, measured, in this order of priority:

1. latency and jitter of interactive traffic;
2. rerouting on loss: time between a path degrading and the flow being restored;
3. aggregated throughput;
4. continuity across outages, address changes and PoP changes.

"Better than what exists" is a **research objective**, not a given. Nothing is declared better without a comparative measurement on the same traces.

### Baselines to beat

| Baseline | Role |
|---|---|
| Single link | Floor |
| WireGuard with failover | Continuity floor |
| Speedify, speed and redundant modes | Commercial reference, already installed on the router |
| Kernel MPTCP (minRTT, BLEST) | Academic reference for throughput |
| An existing Multipath QUIC stack | Recent standard reference |
| engarde | Pure duplication reference |
| OpenMPTCProuter / MQVPN, Bondix | If accessible at reasonable cost |

### Numeric targets

| Criterion | Target |
|---|---|
| Interactive one-way latency, p99 | ≤ best baseline |
| Rerouting delay after path loss | < 50 ms for video calls; < 1 RTT of the replacement path for bulk |
| Perceived outage in a video call on a high-speed-train trace | < 200 ms |
| Data overhead of the interactive class | < 100 % |
| Bulk throughput, stationary | ≥ 90 % of the sum of paths |
| Bulk throughput, fast mobility | > best single path, with no p99 regression |
| Latency added by the layer itself (excluding network detour) | < 1 ms at p99 on the router |
| Usable interactive link, share of time on unstable traces | Higher than every baseline |
| Outage added by the layer on top of the physical outage (all paths down) | As close to zero as measurable |
| Recovery after a common outage | Sessions alive; pre-outage rate regained in < 1 s |
| Never-worse guarantee | At no time worse than the best single path by more than measurement noise |

The fast-mobility target contradicts published train measurements (aggregation there does worse than the best single path). It is an open problem and is treated as such in section 14.

## 2. Scope, platforms and context

### Platforms

| Platform | Role | Layer 3 | Layer 2 | Links that can be combined |
|---|---|---|---|---|
| OpenWrt (reference router, aarch64) | Reference client | Yes | Yes (TAP + bridge) | SIM, iPhone USB tethering, Wi-Fi, Ethernet |
| Linux | Client and PoP | Yes | Yes | Any interface |
| macOS | Client | Yes (utun) | To be studied | Wi-Fi, Ethernet, USB tethering |
| iOS | Client | Yes (packet tunnel extension) | Native point-to-point link; no Ethernet | Wi-Fi + cellular |
| Android, Windows | Later | Yes | To be studied | — |

Known constraints, **to be verified before relying on them**:

- iOS activates only one cellular data line at a time: "Wi-Fi + carrier 1 + carrier 2" on a single iPhone is probably not possible. Wi-Fi + one line is.
- The iOS packet tunnel extension is layer 3 only, with a strict memory ceiling and background restrictions.
- macOS has no native TAP. Neither iOS nor macOS has eBPF.

### Reference client hardware

GL.iNet Mudi 7 (GL-E5800, EU version):

- aarch64, quad-core 2.2 GHz, 2 GB RAM, 8 GB eMMC, battery powered.
- GL.iNet firmware 4.10 on an OpenWrt 23.05 base with a Qualcomm vendor kernel. Kernel modules missing from the GL.iNet feed are not guaranteed.
- Qualcomm X72 modem. Two nano-SIMs + eSIM in dual standby: **only one SIM carries data at a time**.
- Speedify for routers is installed and scriptable through `speedify_cli` (JSON output).
- Stock multi-WAN is handled by GL.iNet's own engine (`kmwan`): coexist with it, do not break it.

### Links to combine

| Link | Interface (to be discovered on the device) | Notes |
|---|---|---|
| Active SIM, 4G/5G | modem interface | CGNAT, short UDP mappings, handovers |
| iPhone 17 Pro, USB tethering | USB Ethernet interface | A different carrier, uncorrelated with the first |
| Public Wi-Fi (trains, stations) | Wi-Fi client in repeater mode | Captive portal, quota, sometimes filtered ports |
| Ethernet | 2.5 GbE port as WAN | Stationary use |

### Use cases

- High-speed train (Paris–Bordeaux, 300–320 km/h): a handover roughly every 14 s, about 12 % handover failures, coated windows attenuating 25–30 dB, tunnels.
- Stationary use with mediocre coverage, and West Africa (unstable networks, power cuts).
- Traffic: video calls, SSH, VPN, browsing, large transfers.

### PoP

A Debian VPS in Paris to start with, as a systemd service. More PoPs later (section 7).

## 3. Layered architecture

```
+--------------------------------------------------------------+
| Adaptation: TUN (IP), TAP (Ethernet) or native link,         |
|             classification, flow label, fragmentation        |
+--------------------------------------------------------------+
| Crypto module (off-path, replaceable):                       |
|   wg-external | noise-wg | null                              |
+--------------------------------------------------------------+
| TRESSE: multipath transport of opaque payloads               |
|   paths, scheduling, rerouting, reinjection, FEC,            |
|   per-path congestion control, state feedback                |
+--------------------------------------------------------------+
| Platform I/O: interface-bound sockets, clock, offloads       |
+--------------------------------------------------------------+
        Slow control plane (heuristics, prediction, learning)
```

### Consequences of off-path cryptography

- `tresse` neither encrypts nor decrypts payloads. A duplicated payload is **byte-for-byte identical** on every path, so the layer introduces no nonce-reuse risk.
- The layer cannot see inner flows. **Classification happens before encryption** and its result travels in the header: `class` (interactive, bulk…) and `flow_label` (16-bit flow hash).
- The transport header is **in clear**. It reveals class, flow label and packet timing. This metadata leak is accepted; document it and provide an option forcing a single class and label.
- Intermediate relays (ingress PoPs) can forward without holding encryption keys.

### What stays authenticated in the layer

A transport with no authentication at all would be an amplifier and would allow hijacking a return address or forging metrics. `tresse` therefore keeps a **lightweight header authentication**: a 64-bit keyed MAC (SipHash or truncated BLAKE2s), tens of nanoseconds per packet, keyed from the control channel. It is not encryption and it does not cover the payload.

### Crypto modules

| Module | Description | Layers |
|---|---|---|
| `wg-external` | Standard WireGuard (kernel or system) on top of `tresse`, which acts as its UDP transport | 3 |
| `noise-wg` | Noise IKpsk2 handshake and AEAD taken from an existing WireGuard implementation, applied to arbitrary frames | 2 and 3 |
| `null` | No encryption; test bench and trusted networks only | 2 and 3 |

Common interface: `seal(frame) -> payload`, `open(payload) -> frame`, plus derivation of the header MAC key. No hand-written cryptographic primitive; the Noise handshake is not modified.

Note: WireGuard's anti-replay window (8,128 packets in the Linux kernel) bounds the reordering `tresse` may hand to it. The layer always deduplicates before delivery, and the per-packet striping mode restores order.

## 4. Principles

### Latency

- Never a reassembly buffer for the interactive class: first copy to arrive is delivered.
- Bulk: flow pinning with flowlet switching.
- Per-packet striping: with a per-packet deadline and a buffer whose delay follows the measured inter-path delay gap, never a constant.
- Bytes in flight per path bounded to about one estimated BDP, with pacing. Per-path, delay-based congestion control, not coupled across paths.
- Hot path with no allocation and no shared lock, batched I/O.

### Rerouting on loss (the heart of the project)

- **Packet-scale detection**: per-path numbering, transmit timestamp, state feedback every 10–20 ms or on every observed gap.
- **Suspect path** after about 3 inter-packet intervals without reception, or on an abrupt delay shift: it stops receiving new traffic immediately, without waiting for confirmation.
- **Reinjection**: every unacknowledged packet of a suspect path is resent at once on the best other path. Receiver-side deduplication makes this safe.
- **NACK-driven retransmission** on a different path from the one that lost the packet, bounded by the packet's deadline: a stale interactive packet is not retransmitted.
- **Cross-path FEC** with a sliding window and adaptive rate: repair symbols travel on a different path from their sources.
- **Early signals**: radio measurements, outage prediction, handover indication. They trigger preventive duplication before the loss.
- Gradual return to service of a recovered path (probes, then bulk, then interactive).

### Routable over the public Internet

`tresse` is an overlay: everything leaving a machine is a **UDP datagram over IPv4 or IPv6**, forwardable by any operator. The layer 2 of section 6 exists only inside the overlay and never appears as such on the network.

- No dedicated IP protocol number, no multicast, no dependency on any middlebox.
- NAT and CGNAT traversal: client-initiated sessions, per-path keepalives, no inbound port required on the client.
- Dual stack: one path may be IPv6 and another IPv4.
- MTU: per-path discovery, never IP fragmentation; the layer fragments itself when needed.
- Expect nothing from the network: DSCP and ECN markings may be erased or rewritten in transit; the class travels in the `tresse` header.
- Filtering networks: configurable port, fallback to UDP/443, and as a last resort a TCP/TLS transport, degraded but functional.
- Only PoPs need a public address. BGP is an option for them, never a requirement.

### Safety

- Path validation by challenge/response before using a new address; never send more than 3 times the bytes received to an unvalidated address.
- Verify the header MAC before any state update. Silence towards invalid packets.
- Per-path anti-replay window on `path_seq`.
- Fuzz the whole header and frame parser. `unsafe` is forbidden outside platform adapters and I/O backends, and must be justified in writing.
- No modification of the modem (transmit power, identifiers).
- Captive portals: only on networks the user is entitled to use, accepting their terms as a person would. No quota circumvention, no MAC address spoofing.
- Position data is personal: stored locally, encrypted at rest, never sent to a third party.

## 4a. Specialisation for highly unstable networks

The architecture stays general. The specialisation lies in what the layer assumes about its links: **instability is the normal regime, not the exception.** Outage, not isolated loss, is the event every mechanism must handle explicitly.

### Instability regimes and the intended response

| Regime | Signature | Typical cause | Response |
|---|---|---|---|
| Random loss | Isolated losses at low signal-to-noise ratio | Weak signal behind coated glass, cell edge | Light cross-path FEC |
| Bursty loss | Clusters of consecutive losses | Fading, interference | Reinjection, cross-path FEC |
| Short outage (100 ms – 2 s) | One path silent, others fine | Failed handover, radio link failure | Duplication on an uncorrelated path, immediate reinjection |
| Common outage (seconds to minutes) | All paths silent together | Tunnel, dead zone, power cut | Session preservation (below); no thrashing |
| Capacity swing | Throughput varies tenfold within seconds | Crossing a cell from edge to centre and out again | Feed-forward pacing, remembered rate, no slow start |
| Delay spike | RTT inflates without loss | Queue build-up at the base station | Cap on bytes in flight, delay-based control |
| Address churn | Source address or port changes | CGNAT rebinding, expired mapping, network change | Fast path revalidation, keepalives |
| Link flapping | A path appears and disappears repeatedly | Wi-Fi reassociation, portal re-authentication, tethering drops | Flap damping: fast demotion, slow promotion |
| Asymmetry | Uplink far weaker than downlink | Device transmit power, attenuation | Uplink always protected; lean control traffic upstream |

### Mechanisms specific to this focus

1. **Outage-first design.** Each component defines its behaviour during a total blackout: what is held, what is dropped, what is sent first on recovery.
2. **Session preservation.** During a common outage the anchor PoP keeps outer connections alive and holds a bounded amount of downlink traffic; the client holds uplink traffic within each packet's deadline. On recovery, a controlled burst. This is opt-in per traffic type and must not silently change end-to-end semantics: document precisely what is preserved for TCP, and what cannot be for end-to-end encrypted transports.
3. **Reactive first, predictive when possible.** The layer must work with no prior knowledge. Where context exists (position, time, history, radio measurements), it switches to prediction: scheduling around expected handovers, preventive duplication before a known dead zone, flushing queues before a predicted outage.
4. **Instant restart.** Per-path parameters (rate, delay, loss profile) are remembered and keyed by context (cell, location, time of day). After a handover or an outage, the path resumes near its remembered rate, checked by a short validation, instead of probing from scratch.
5. **Correlation awareness.** Learn which paths fail together. Choose duplicates on the least correlated paths. Recognise a common outage quickly and enter preservation mode rather than oscillating between dead paths.
6. **Flap damping and hysteresis.** Demote a path fast, promote it slowly, with a penalty that grows with repeated flaps. Bound the rate of control-plane decisions.
7. **Degradation ladder.** An explicit session-level regime: full bonding → duplication only → best single path → preservation. Each step down is immediate; each step up is earned.
8. **Never-worse guard rail.** Continuously compare against the best single path; when aggregation or a learned decision hurts, fall back automatically and log why.
9. **Fast cold start.** After a reboot or a power cut the client is usable again within seconds: one round trip to re-establish, no long warm-up, no dependence on state that a power loss can corrupt.

### Reference environments

| Environment | What makes it hard |
|---|---|
| High-speed train | Handover every ~14 s, failed handovers, tunnels, heavy attenuation; fully predictable trajectory |
| Stationary, edge of coverage | Persistent low signal, slow fading, one weak carrier |
| West Africa | Power cuts, congested backhaul, ~100 ms to a European PoP, cable incidents |
| Crowded public Wi-Fi | Contention, captive portals, quotas, filtering |

The bench must reproduce these with synthetic stressors as well as real traces: Gilbert–Elliott loss, injected outages of chosen length, capacity sawtooth, simultaneous blackout of all paths, flapping, address change.

## 4b. Automatic sign-in on recognised public Wi-Fi

**Requirement**: when the client joins a public Wi-Fi network it recognises (train, station, hotel, airport…), it clears the captive portal by itself, so that the path becomes usable with no user action, and keeps it usable for the duration of the session.

### Detection

- Connectivity probe on the Wi-Fi interface (expected empty reply versus redirect).
- Standard signals when the network offers them: captive-portal identification in DHCP and router advertisements (RFC 8910) and the Captive Portal API (RFC 8908).
- Until the portal is cleared the path stays in `portal_required` and carries no tunnel traffic.

### Recognition

- A network is recognised by a **fingerprint**, never by its name alone: SSID, portal host name, TLS certificate, and structure of the portal page. A network name is trivial to imitate.
- If the fingerprint does not match, the network is treated as unknown, whatever its name.

### Connectors

- One **declarative connector** per portal, in a versioned registry inside the repository: match rules, ordered steps (fetch, extract a token or form field, submit), success check, re-authentication interval, and optional endpoints for remaining quota and position.
- A sandboxed scripting escape hatch for portals that a declarative description cannot express.
- No script execution from the portal page by default. A portal that requires a full browser is marked manual, or delegated to a companion device.
- The first connectors target the train and station networks of the reference use case.

### Unknown portals: learning mode

- The client notifies the user, who completes the portal once from a phone or laptop, through the router.
- The exchange can be recorded to draft a connector. A drafted connector is inactive until the user has reviewed and enabled it.

### Session upkeep

- Re-authenticate before expiry; follow time limits and quotas; raise `quota_low` so the control plane can hold the link in reserve.
- Portal traffic is bound to the Wi-Fi interface and uses that network's resolver; it never goes through the tunnel, and tunnel traffic never goes out before the portal is cleared.

### Rules

- **Opt-in per network.** Accepting a network's terms on the user's behalf requires that the user has enabled that connector once, knowingly. Nothing is accepted on a network the user has not approved.
- Only networks the user is entitled to use. No quota or time-limit circumvention, no MAC address rotation, no bypass of payment or registration.
- **Credentials** (when a portal needs any) are stored encrypted, are sent only over HTTPS to a host matching the connector's fingerprint, and never appear in logs.
- Portal pages are untrusted input: parse defensively, bound sizes and redirects, and fuzz the connector engine.
- On iOS and macOS the operating system handles captive portals itself; there the feature is limited to reporting the state.

Scheduled with M2; the `portal_required` state exists from M1.

## 5. Transport specification

### Header (32 bytes, clear, authenticated)

```
 0        1        2        3
+--------+--------+--------+--------+
| ver/typ| flags  | path_id| class  |
+--------+--------+--------+--------+
|            session_id (32)        |
+-----------------------------------+
|            path_seq (32)          |  per path: loss, anti-replay
+-----------------------------------+
|            global_seq (32)        |  deduplication, reordering
+-----------------------------------+
|            ts_tx in µs (32)       |
+--------+--------+--------+--------+
|   flow_label (16)| frag   | ptype  |  ptype: extensible registry (section 6)
+-----------------------------------+
|            header_mac (64)        |
+-----------------------------------+
|  opaque payload (already sealed by the crypto module, or not) |
```

This format is a starting proposal: evolve it through an architecture decision record, not silently. Handle 32-bit counter wrap-around explicitly.

### Control frames

`PATH_CHALLENGE`, `PATH_RESPONSE`, `PATH_STATUS` (highest number received per path, loss mask, relative delay, delivery rate, radio measurements, predicted outage), `NACK`, `FEC_REPAIR`, `KEEPALIVE`, `POP_HANDOVER`.

### Per-path state machine

`Probing → Active → Suspect → Standby → Closed`, with `portal_required` as a waiting state for Wi-Fi networks behind a captive portal. A path behind a portal is unusable until the portal is cleared; portal handling is described in section 4b.

### Scheduler by class

| Class | Behaviour |
|---|---|
| `RT` | Duplication on the two best uncorrelated paths, or one path + cross-path FEC when data is metered. No buffer. |
| `BULK` | Flowlets; path with the lowest estimated completion time; cap on bytes in flight. |
| `STRIPE` | Per-packet striping with deadline and adaptive buffer; enabled only if the measured gain justifies it. |
| `CTRL` | Control frames, always duplicated. |

The downlink applies the same scheduler on the PoP side, fed by `PATH_STATUS`.

### Fragmentation

The layer fragments and reassembles (`frag`) to carry frames larger than the usable MTU, which layer 2 requires. At layer 3, prefer an inner MTU of 1,280 and MSS clamping.

## 6. Link layer (layer 2)

`tresse` provides a **generic link service**: it carries opaque frames, identified by a protocol type, between endpoints. It assumes neither Ethernet, nor MAC addresses, nor broadcast. Ethernet is one possible profile; it is neither the only one nor the default.

### Service offered to the upper layer

- Frames of arbitrary size (fragmentation and reassembly in the layer), with a negotiated MTU.
- Protocol identifier carried in `ptype`, in an **extensible registry**: IPv4, IPv6, Ethernet, PPP, MPLS, native link, opaque with a user-defined identifier, control.
- Delivery per class: unordered and without waiting (`RT`), or ordered (`STRIPE`), as chosen by the upper layer.
- Topology of choice: point-to-point, or multipoint with addressing.

### Link profiles

| Profile | Addressing | Broadcast | Use |
|---|---|---|---|
| **Native point-to-point link** | None: the two ends are the session | None | Default profile; carries any layer-3 protocol; available everywhere, iOS included |
| **Native multipoint link** | Short node identifiers specific to `tresse` | Explicit and bounded, never flooding by default | Several sites or devices on one link, without Ethernet's drawbacks |
| **Ethernet** | MAC addresses, learning at the PoP | Rate-limited, optional local ARP reply, storm protection | Bridging to an existing LAN; transparent VLANs; TAP on Linux and OpenWrt |
| **Other encapsulations** | Per protocol | Per protocol | PPP, MPLS, or any opaque format declared in the registry |

The native link is an opportunity to design a layer 2 suited to multipath instead of inheriting Ethernet's constraints: no ARP, no flooding, negotiated MTU, traffic class and flow label supplied by the sender.

**Designing our own layer 2 is an option, not an obligation.** The point-to-point link is plain framing and is always built. The multipoint link is real design work (addressing, discovery, bounded broadcast, identifier security): it is undertaken only if question Q18 shows a measured gain over the Ethernet profile. Before coding, write a short design note comparing both and estimating the effort.

### Ethernet ↔ native link translation (option under consideration)

Instead of carrying Ethernet frames as they are, an edge gateway can **translate** them into native frames and rebuild them at the other end. LAN devices keep speaking Ethernet; between gateways only the native link travels. Precedents: a Wi-Fi access point translates between 802.3 and 802.11; EVPN learns addresses through its control plane and suppresses ARP.

- **Addresses**: a mapping table between MAC addresses and node identifiers, learned at the edge and advertised by the control plane, never by flooding. The binding between a MAC address and a node is authenticated.
- **ARP and IPv6 neighbour discovery**: answered locally by the gateway from the table; they do not cross the link.
- **Broadcast and multicast**: handled per type. DHCP relayed point-to-point; mDNS and SSDP relayed or filtered by policy; unknown destination dropped rather than flooded.
- **VLAN** → segment identifier; **802.1p priority** → traffic class.
- **Exact reconstruction** for ordinary frames (addresses, EtherType, VLAN tag).
- **Fallback**: any frame that cannot be translated is carried as is by the Ethernet profile. Link-local protocols (STP, LLDP, 802.1X, LACP) do not cross.
- **Limit**: this mode is not bit-transparent; it is unsuitable where that is required.

This option is developed only if question Q19 is conclusive.

### Common rules

- Classification uses what the profile exposes: protocol type, then the layer-3 header when there is one; otherwise the class is supplied by the sender.
- Encryption: `noise-wg` or `null` for all profiles. `wg-external` only suits profiles that carry IP.
- A profile is an adaptation module; the transport and the scheduler only know frames and classes. Adding a profile must not touch `tresse-core`.

## 7. Multi-PoP

Two distinct roles:

- **Ingress PoP (relay)**: close to the client's carriers; validates paths and forwards `tresse` packets without holding encryption keys and without durable session state.
- **Anchor PoP**: terminates the session, deduplicates, decrypts, performs egress NAT or the layer-2 bridge. The public address of sessions is the anchor's.

Modes to implement, in this order:

1. a single PoP (ingress and anchor combined);
2. a single anchor with several ingresses: each link goes through the best-placed relay, the egress address stays stable;
3. a second anchor in warm standby, session pre-established, switch by `POP_HANDOVER`: a rare event that breaks outer TCP connections and must be visible;
4. research: session continuity across anchors (section 14).

The relay-to-anchor leg uses `tresse` itself. Measure the cost of each hop.

### Inter-PoP routing: borrowing from BGP

- **Path-vector advertisements** between PoPs: each relay advertises the anchors it can reach, with the list of PoPs traversed (loop avoidance) and measured attributes (latency, loss, load) playing the role of BGP preferences.
- The client receives the candidate ingresses with their attributes and chooses per link; the decision stays local and fast, advertisements are slow.
- **Real BGP, as a research option**: with its own AS number and prefix (an IPv6 /48 is the most accessible), announcing the same egress address from several anchors would make an anchor change transparent. Use an existing daemon (BIRD, GoBGP); do not reimplement BGP. Out of scope for the first milestones; see Q16.

## 8. Portable core and adapters

- **I/O-free core** (`tresse-core`): a pure state machine driven by events (`on_datagram`, `on_frame`, `on_timer`) and producing actions (`send_on(path, bytes)`, `deliver(frame)`, `set_timer`). No async runtime, clock or socket in the core. Bounded, configurable memory.
- **Stable C interface**, with generated Swift and Kotlin bindings (UniFFI or equivalent).
- **Adapters**

| Platform | Virtual interface | Binding to a physical interface |
|---|---|---|
| Linux, OpenWrt | TUN/TAP | `SO_BINDTODEVICE` |
| macOS | utun | `IP_BOUND_IF`, or a tunnel extension |
| iOS | Packet tunnel extension | Interface parameters of Apple's network framework |
| Android | VPN service | Socket bound to a network |
| Windows | Wintun | Binding by interface index |

- No dependency on a particular kernel module. Accelerations are optional and detected at run time (sections 9 and 10).

## 9. Kernel data path (eBPF)

**Requirement**: on Linux the fast path must be able to run entirely in the kernel, as eBPF programs (TC and XDP), with no trip to user space for ordinary packets. Same wire format and same observable behaviour as the portable core: both data paths pass the same conformance tests.

The user-space core remains the reference implementation, and the only data path on iOS and macOS.

**Target "all-kernel" configuration**: kernel WireGuard for encryption, with `tresse` in eBPF hooked on WireGuard's UDP transport. Off-path cryptography makes this combination natural.

### Intended split

| Function | eBPF | Slow path (user space) |
|---|---|---|
| Encapsulation, decapsulation, header MAC | Yes | — |
| Path choice per class, flowlet table | Yes (maps) | Weight tuning |
| Duplication of the `RT` class | Yes, in TC (packet clone) | — |
| Deduplication, per-path anti-replay | Yes (windows in maps) | — |
| Per-path measurements, suspect-path detection, switching new traffic | Yes (maps, BPF timers) | Supervision |
| Ingress relay of a PoP | Yes, XDP only | — |
| Path validation, handshake, control frames | No | Yes |
| Reinjection and NACK (copies of unacknowledged packets) | To be studied | Yes by default |
| FEC, reordering for the `STRIPE` class | To be studied | Yes by default |
| Encryption | Outside the layer (kernel WireGuard) | — |

The "to be studied" rows hit a known limit: a classic eBPF program does not hold packets. Leads to evaluate in the research plan: a programmable eBPF queueing discipline on recent kernels, or selective hand-off to user space through AF_XDP.

### Constraints

- eBPF verifier: bounded loops, program size, no waiting. Design the structures (windows, flow tables) accordingly.
- State shared through maps; prefer per-CPU maps and avoid locks on the hot path.
- The control plane acts **by writing into maps** (weights, states, thresholds), which fits the learned controller.
- Tooling: `aya` (Rust) first, `libbpf` otherwise; CO-RE when the kernel provides BTF.
- The Mudi 7 vendor kernel may be too old or too limited for eBPF. Kernel mode targets PoPs and recent Linux machines first; on the router it depends on a prior check.
- No out-of-tree kernel module without an explicit decision: maintenance cost and loss of portability.
- Any claim about an eBPF feature being available in a given kernel version must be checked against the kernel documentation before relying on it.

## 10. Hardware offload and I/O backends

**Requirement**: use network card offloads and kernel-bypass I/O whenever they are available, and fall back cleanly when they are not. Offload is an acceleration, never a dependency: behaviour and wire format are identical on every backend.

### I/O backend abstraction

A `PacketIo` trait with interchangeable backends, selected at run time by capability detection:

| Backend | Where | What it brings |
|---|---|---|
| Standard sockets, batched (`sendmmsg`/`recvmmsg`, UDP GSO/GRO) | Everywhere on Linux; the baseline | Fewer system calls per packet |
| `io_uring` (including zero-copy send where supported) | Recent Linux | Fewer copies and context switches |
| AF_XDP, zero-copy when the driver supports it | Linux with a capable NIC and driver | Near-bypass performance while staying in the kernel ecosystem; pairs with the XDP programs of section 9 |
| DPDK | PoP only, opt-in build feature | Full kernel bypass with poll-mode drivers |
| XDP offloaded to the NIC | SmartNICs that support it | The relay fast path executed by the card itself |
| Apple and Windows native APIs | iOS, macOS, Windows | Whatever the platform exposes; no bypass expected |

### NIC features to detect and use

- Checksum offload; segmentation and receive offloads for UDP (hardware UDP segmentation where present, otherwise software GSO/GRO).
- Receive-side scaling and flow steering, so that one flow stays on one core; multiqueue.
- **Hardware timestamping**: more accurate one-way delay and loss-detection timing than software timestamps. Evaluate its effect on suspect-path detection (Q20).
- Tunnel-aware offloads when the NIC understands the outer UDP encapsulation.
- Any vendor fast path on the router (the Qualcomm platform may have a proprietary packet accelerator): find out whether a custom UDP tunnel bypasses it or can use it.

### Constraints and cautions

- **DPDK and the kernel data path are alternatives, not layers.** DPDK takes the NIC away from the kernel: kernel WireGuard and eBPF are then unavailable, so encryption must come from the user-space `noise-wg` module. Decide per PoP.
- DPDK busy-polls and wants dedicated cores and huge pages: acceptable on a PoP, unsuitable on a battery-powered router. On the router prefer batched sockets, then AF_XDP if the driver allows.
- Virtual machines expose few offloads (typically virtio: checksum, segmentation, multiqueue). Full offload and SR-IOV usually require bare metal or specific cloud instance types. Check what the chosen PoP actually exposes before designing around it.
- At the rates targeted by a single user (hundreds of Mbit/s at most), bypass may bring little throughput; the expected gain is lower jitter and lower CPU per packet on loaded PoPs. This must be measured, not assumed (Q20).
- Offloads can interfere with the protocol: receive coalescing reorders or merges datagrams and distorts timing, segmentation offload changes pacing. Verify each offload against the latency principles of section 4 and disable any that hurts them.
- All of the above depends on kernel, driver and NIC versions: detect at run time, log what was enabled, and never assume.

## 11. Repository layout

| Crate | Role |
|---|---|
| `tresse-proto` | Wire format, encoding and decoding; no I/O |
| `tresse-core` | Session, paths, scheduler, rerouting, FEC, congestion; no I/O |
| `tresse-crypto` | Crypto module trait and its three implementations |
| `tresse-adapt` | TUN/TAP, native link, classification, flow label, fragmentation, link profiles |
| `tresse-io` | `PacketIo` trait, capability detection, socket and `io_uring` backends |
| `tresse-io-afxdp`, `tresse-io-dpdk` | Optional accelerated backends |
| `tresse-io-apple`, … | Platform adapters |
| `tresse-ebpf` | eBPF programs of the fast path (TC, XDP) and shared map layouts |
| `tresse-kplane` | Loader, slow path, and bridge between maps and the control plane |
| `tresse-ffi` | C interface and Swift/Kotlin bindings |
| `tresse-client` | Client daemon (OpenWrt, Linux, macOS) |
| `tresse-pop` | PoP daemon, relay and anchor roles, session preservation |
| `tresse-probe` | Collection: radio, position, Wi-Fi, per-link statistics, Speedify statistics |
| `tresse-portal` | Captive-portal detection, network fingerprinting, connector engine and registry, learning mode |
| `tresse-pilot` | Control plane: heuristics, prediction, learning |
| `tresse-ctl` | CLI and local API (JSON, Prometheus, event stream) |
| `tresse-bench` | Test bench, trace replay, comparative reports |
| `tresse-sim` | Deterministic simulator of the core, for research |
| `tresse-conformance` | Conformance tests shared by all data paths and backends |

The data path must stay correct if the control plane stops.

## 12. Milestones and exit criteria

Durations are estimates. Each milestone ends with a measurement report in `docs/reports/`. Do not start a milestone before the previous one meets its criteria.

| Milestone | Content | Exit criterion |
|---|---|---|
| M0 — Baseline (1–2 weeks) | `tresse-probe`, replayable traces, `netem` bench + replay, the instability stressor suite of section 4a, measurements of every baseline of section 1 | One replayable Paris–Bordeaux trace; complete baseline table, including every baseline's behaviour under each stressor |
| M1 — Core and Linux/OpenWrt (4–6 weeks) | `tresse-proto`, `tresse-core`, Linux adapter, batched socket backend, single PoP, `wg-external` module; classes `RT` and `BULK`; detection, suspect path, reinjection | Perceived outage < 200 ms on the train trace; rerouting < 50 ms on the bench; no amplification possible |
| M2 — Rerouting and throughput (2–3 months) | Cross-path NACK, sliding-window FEC, per-path congestion control, `STRIPE` class, `noise-wg` module | Latency and rerouting targets of section 1; stationary throughput ≥ 90 % of the sum |
| M3 — Kernel fast path and accelerated I/O (1–2 months) | XDP ingress relay; `RT` and `BULK` in eBPF on Linux with kernel WireGuard; slow path for the rest; AF_XDP backend; capability detection; DPDK backend on the PoP if the hardware allows | Conformance identical to the portable core; no ordinary packet in user space in kernel mode; measured gain in latency and CPU; clean fallback when an offload is missing |
| M4 — Generic link layer (4–6 weeks) | Link service, fragmentation, protocol registry; native point-to-point profile; Ethernet profile (TAP, bridge, VLAN, broadcast control); native multipoint only if Q18 is conclusive | Native link carrying IPv4 and IPv6 on every platform; stable Ethernet bridge between router and PoP, DHCP and ARP working, no storm; a profile added without modifying the core |
| M5 — Portability (1–2 months) | C interface, macOS client, iOS packet tunnel extension | Same core and same conformance tests on every platform; Wi-Fi + cellular aggregated on an iPhone |
| M6 — Multi-PoP (1–2 months) | Ingress relays, anchor, warm standby, `POP_HANDOVER` | Stable egress address with two relays; anchor switch measured and documented |
| M7 — Learned control plane (ongoing) | Outage predictor, contextual bandit, offline learning | p95 gain on unseen traces, with no p99 regression |

## 13. Control plane

Imposed order, from most profitable to most speculative:

1. **Outage predictor**, supervised on position and history; on rail, a one-dimensional problem (distance along the line) with planning over the next 60 seconds.
2. **Contextual bandit** over a small action space: active paths per class, FEC rate, suspicion thresholds, radio band mask, holding a quota-limited link in reserve. Heuristic guard rail; no exploration during a flagged video call.
3. **Propensity logging** from day one, to allow off-policy evaluation.
4. **Conservative offline learning** on accumulated traces.

Available context: position, speed, heading, cell, RSRP/SINR, time, Wi-Fi network type, remaining quota, current traffic class. Position sources behind a `PositionSource` interface: the train Wi-Fi portal's local API if it exists (to be verified), a phone companion app, a USB GPS receiver.

The local API exposes state, metrics and an event stream (`outage_predicted`, `path_changed`, `portal_required`, `quota_low`, `pop_changed`). Companion apps (macOS menu bar, iOS) are out of scope; only their interface must be stabilised.

## 14. Research plan

Each question has a hypothesis, an experiment, a success measure and an abandonment criterion. Experiments run first in `tresse-sim` and on the bench, then on real traces, finally in the field. Keep a journal in `docs/research/`, one sheet per experiment, negative results included.

| # | Question | Hypothesis | Experiment | Success | Abandon if |
|---|---|---|---|---|---|
| Q1 | How fast can a path be declared suspect without false alarms? | An adaptive threshold on inter-packet interval and delay drift detects in under 30 ms with under 1 % false positives | Trace replay with annotated handovers; threshold sweep | Detection/false-positive curve better than fixed thresholds | False positives cost more than 5 % throughput |
| Q2 | Can we aggregate in fast mobility without losing to the best single path? | Deadline-aware flowlets plus aggressive reinjection beat the best path | Train traces and published railway datasets; comparison with MPTCP and Multipath QUIC | Throughput > best path, p99 not degraded | No variant succeeds after three iterations: restrict aggregation to stationary use |
| Q3 | Which cross-path FEC minimises tail latency for a given overhead? | An adaptive sliding-window code beats duplication at equal overhead | Real loss bursts replayed; RLC, RaptorQ, duplication, at 5–100 % overhead | Dominant overhead/p99 frontier | Gain over selective duplication below 10 % |
| Q4 | Is reinjection better than NACK-driven retransmission? | Early reinjection wins on latency for under 5 % overhead | Both, alone and combined | Measured p99 and overhead | — |
| Q5 | Which per-path congestion control on cellular? | A delay-based, uncoupled controller avoids queue build-up without sacrificing throughput | Several controllers on cellular traces | Queueing delay and throughput | — |
| Q6 | Can reordering be avoided for a single striped flow? | Striping in bursts aligned with path delays arrives almost in order | Simulation, then bench with inner TCP and QUIC | Residual reordering tolerated by RACK-TLP without retransmission | Throughput stays below that of an adaptive buffer |
| Q7 | Do radio signals announce loss before it happens? | RSRP, SINR and cell predict an outage 1–3 s ahead | Correlation on M0 traces; simple model | Recall > 70 % at precision > 80 % | The signal is not usable from the firmware |
| Q8 | Does geolocated anticipation reduce perceived outages? | Preventive duplication over known zones removes most short outages | Repeated trips, with and without anticipation | Perceived outages halved | Too few trips to conclude: postpone |
| Q9 | Does a learned control plane beat a well-tuned heuristic? | A contextual bandit gains on p95 without degrading p99 | Off-policy evaluation, then guarded online trials | Significant gain on unseen traces | Simulation-to-field gap not closed |
| Q10 | Can the anchor change without breaking sessions? | Possible for end-to-end encrypted traffic able to migrate; impossible for plain TCP without a shared address | Two-anchor prototype; inventory of what survives | Clear map of cases | — |
| Q11 | What do ingress relays really cost? | A well-placed relay lowers tail latency despite the added hop | Measurements with and without relay, several carriers | Gain at p95 | The hop costs more than it brings |
| Q12 | Does the Ethernet profile work over multipath without side effects? | With fragmentation and broadcast control, yes | Real bridge: DHCP, ARP, mDNS, broadcast load | No layer-2 protocol disturbed | — |
| Q13 | What does off-path cryptography cost and reveal? | CPU cost drops; the metadata leak stays acceptable and reducible | Throughput and latency with each module; analysis of what an observer infers from the header | Figures and an analysis note | A practical attack exploits the clear header |
| Q14 | Does the core fit within iOS limits? | Yes with bounded memory and no bulk buffer | Profiling inside the tunnel extension | Under the memory ceiling, acceptable battery life | Ceiling cannot be met: degraded mode on iOS |
| Q15 | How much of the protocol fits in eBPF? | Complete `RT` and `BULK` classes, detection and switching included, fit in the kernel; FEC, reinjection and reordering need packet storage | Prototype per function; trial of a programmable eBPF queue and of AF_XDP for the rest | Precise map of what fits, with required kernel versions | The verifier forces compromises that degrade the protocol |
| Q16 | Does BGP-inspired inter-PoP routing bring anything? | Path-vector advertisements with measured attributes choose better than a static choice; an egress address announced in BGP makes an anchor change transparent | Multi-PoP simulation; real trial with an IPv6 prefix if an AS is available | Tail latency and continuity measured | Operating cost out of proportion for personal use |
| Q17 | Is the kernel data path really faster? | Less jitter and less CPU than optimised user space | Cross-measurement of both data paths on a PoP and, if possible, on the router | Gain at p99 and in CPU per packet | Gain below measurement variability |
| Q18 | Does a native layer 2 designed for multipath beat carried Ethernet? | Without ARP or flooding, with class and flow label supplied by the sender, the native link reduces overhead and tail latency | Same traffic over native multipoint and over the Ethernet profile; overhead, setup time and p99 | Measurable gain and a service sufficient for the intended uses | Applications require Ethernet anyway: keep the native link point-to-point only |
| Q19 | Can Ethernet be translated into the native link without breaking uses? | A gateway answering ARP locally and relaying broadcast per type stays invisible to common devices while removing most parasitic traffic | Real LAN behind the gateway: DHCP, printing, file sharing, audio and video streaming, games; broadcast traffic avoided and protocols that fail | Common uses work; parasitic traffic reduced by more than 80 % | Too many protocols need raw broadcast: keep to the carried Ethernet profile |
| Q20 | Which I/O backend and which offloads pay off, and at what rate? | Below a few hundred Mbit/s batched sockets suffice; AF_XDP and DPDK mainly cut jitter and CPU on loaded PoPs; hardware timestamps sharpen loss detection | Same workload on every backend, on bare metal and on a VM; offloads toggled one by one; detection accuracy with hardware versus software timestamps | A decision table: backend and offloads per platform and rate, with measured gains | Gains below measurement variability, or an offload that breaks the latency principles |
| Q21 | How much of a common outage can be made invisible to sessions? | Holding connections at the anchor and resuming in a controlled burst keeps most TCP sessions alive through outages of tens of seconds | Injected blackouts of 1 s to 2 min; inventory of which protocols and applications survive, with and without preservation | Clear survival table; no added stall after recovery | Preservation changes end-to-end behaviour in ways applications cannot tolerate |
| Q22 | Does remembered, context-keyed state beat probing after each disruption? | Resuming at the rate remembered for this cell or location regains throughput several times faster than a standard restart, without overshoot | Train and edge-of-coverage traces; remembered rate versus slow start versus BBR-style probing | Time to regain pre-disruption rate; overshoot and induced delay | Remembered values go stale too fast to be useful |
| Q23 | Can scheduling around predicted handovers remove the outages that duplication still leaves? | When cell boundaries are known, steering traffic away from a path during its handover window cuts interactive tail latency at lower overhead than blind duplication | Traces with annotated handovers; predicted-window steering versus duplication versus both | Lower p99 at lower overhead | Prediction error exceeds the handover duration |
| Q24 | Do correlation awareness and flap damping stabilise the layer? | Choosing uncorrelated duplicates and damping flapping paths removes oscillation without slowing real failover | Stressor suite with flapping and common-mode failures; decision counts and failover delay | Fewer path switches, unchanged rerouting delay | Damping delays legitimate recovery |

Work to read and, where possible, reproduce before innovating: XLINK (reinjection driven by perceived quality), POLYCORN (cross-layer multipath on rail), the MPTCP study on high-speed trains, Peekaboo (learned scheduling), the QUIC-FEC work, the removal of FEC from gQUIC.

Research deliverables: a documented trace set, a reproducible simulator, comparative reports, and a summary note per settled question.

## 15. Evaluation

- **Bench**: network namespaces + `netem`; cellular trace replay; deterministic simulator for schedulers.
- **Metrics**: one-way latency p50/p95/p99 per class; jitter; rerouting delay; goodput; longest period without delivery; data overhead; CPU load; memory; power draw.
- **Conformance tests** common to every platform, data path and I/O backend, run against the same core.
- Every report separates simulation, bench and field, and publishes unfavourable results as well.

## 16. Expected working method

1. Read this brief in full, then propose a plan for M0 before writing code.
2. **Ask** when a hardware or system fact is missing; provide a diagnostic command and wait for the result. Assume nothing about a device.
3. No destructive action on the router, the phone or a PoP. Any command meant for a device is proposed, explained and reversible.
4. One architecture decision = one short record in `docs/adr/`. One experiment = one sheet in `docs/research/`.
5. Small commits; no push, no publication, no new dependency without agreement.
6. `cargo fmt`, `cargo clippy -D warnings`, `cargo deny`, unit tests and fuzzing of `tresse-proto` and `tresse-core` before any integration.
7. Never weaken a principle of section 4 to pass a criterion; report the conflict.
8. Say plainly when a target is not met, with the measurements.

## 17. To verify before relying on it

- Mudi 7: kernel version, kernel WireGuard, TAP, `IFF_VNET_HDR`, UDP GSO/GRO, access to modem measurements, interaction with the stock multi-WAN, any vendor packet accelerator.
- eBPF on the Mudi 7 and on PoPs: kernel version, JIT enabled, BTF, TC hook, XDP driver support, BPF timers, programmable queueing discipline.
- Offloads: what each NIC and driver exposes (on the router, on the PoP, bare metal versus VM), AF_XDP zero-copy support, hardware timestamping, DPDK driver support, SR-IOV availability at the chosen host.
- iOS: number of cellular lines active for data, memory ceiling of the tunnel extension, binding a socket to an interface, background behaviour.
- macOS: layer-2 possibilities.
- Networks: UDP NAT mapping lifetime per carrier; ports filtered on train Wi-Fi; position API of the train portal; the actual sign-in flow of each targeted portal and whether it can be completed without a browser.
- Speedify: presence of the command line in the router version, format of its statistics.
- Implementations: anti-replay window and maintenance state of boringtun and GotaTun; maturity of the Multipath QUIC stacks used as baselines.

## 18. References

- WireGuard white paper: https://www.wireguard.com/papers/wireguard.pdf
- boringtun: https://github.com/cloudflare/boringtun
- GotaTun: https://mullvad.net/en/blog/announcing-gotatun-the-future-of-wireguard-at-mullvad-vpn
- Multipath QUIC, IETF draft (take the latest version): https://datatracker.ietf.org/doc/html/draft-ietf-quic-multipath-15
- engarde: https://github.com/porech/engarde — amplification issue: https://github.com/porech/engarde/issues/98
- Attacks on WireGuard implementations (ESORICS 2026): https://papers.mathyvanhoef.com/esorics2026.pdf
- XLINK (SIGCOMM 2021): https://dl.acm.org/doi/10.1145/3452296.3472893
- TCP over LTE at high speed (MobiCom 2019): https://dl.acm.org/doi/10.1145/3300061.3300123
- POLYCORN: https://arxiv.org/pdf/2411.19586
- Peekaboo, evaluation in mobility: https://dl.acm.org/doi/fullHtml/10.1145/3568562.3568655
- Tailscale, UDP throughput in user space: https://tailscale.com/blog/quic-udp-throughput
- Cloudflare WARP over MASQUE: https://blog.cloudflare.com/zero-trust-warp-with-a-masque/
- Speedify command line: https://support.speedify.com/article/285-speedify-cli
- RFCs: 8681 (sliding-window FEC), 6330 (RaptorQ), 8985 (RACK-TLP), 9221, 9298, 9484, 3550, 4271 (BGP-4), 8908 and 8910 (captive portals; numbers to be confirmed).
- eBPF and I/O: Linux kernel documentation (`Documentation/bpf`, AF_XDP, `io_uring`), the `aya` project for Rust, DPDK documentation, BIRD and GoBGP for BGP. Locations to be looked up by Claude Code; not verified here.
