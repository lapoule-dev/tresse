# tresse — Claude Code brief

The network stack for travellers and unstable networks.

> Language: English for code, documentation and commit messages.
> Status: design brief. Nothing here is implemented yet.

## The promise

**`tresse` is the network stack for travellers and unstable networks.** Whoever is on the move, or lives where networks fail, gets one connection that holds: every available link used together, sessions that survive outages, access to networks obtained without forms, and applications that neither notice nor care.

| Pillar | What the user gets | Section |
|---|---|---|
| Use every link | Cellular, tethered phones, public Wi-Fi, Ethernet and, where present, satellite, combined as one connection | 4, 5 |
| Hold the session | Duplication, immediate rerouting, sessions kept alive through outages | 4a |
| Go fast on bad links | A replacement for TCP on the unstable segment; error correction | 4c |
| Get on the network | No portal where Passpoint exists; accept once, then never again, where it does not | 4b |
| See trouble coming | A radio map of the routes travelled and prediction of outages | 13 |
| Every device, everywhere | The phone first, then Android, Linux and Windows clients, then a router so that everything behind it benefits | 2, 8 |
| Private by construction | Standard encryption, self-hosted PoPs, data kept locally | 3, 7 |

What the promise implies for this brief:

- **Judged from the traveller's seat.** The metrics that matter are the share of a trip with a usable link, the number of dropped calls, and the number of actions the user had to take.
- **Zero touch.** After first setup, a trip should require no network management at all.
- **The phone is the first product form**: it is what every traveller already carries. The router comes last, as the one device that carries the stack for all the others.
- **Nodes cooperate.** A phone that joins a router running `tresse` recognises it and does not double its work (section 4d).
- **Anything that does not serve the promise is parked**, however interesting.

## 0. Design decisions at a glance

- **Cryptography is off the data path.** `tresse` is a multipath transport for opaque payloads. Encryption is a separate, replaceable module that may reuse WireGuard's as is.
- **What is optimised**: latency, throughput, and very fast rerouting as soon as loss or degradation appears.
- **Design focus: highly unstable networks.** The core is general, but every mechanism is designed and judged first on links that fail often, change capacity within seconds and sometimes fail together (section 4a). A high-speed train is the reference worst case.
- **Runs everywhere, in a fixed order**: one core; clients on iOS and Android first (both in the MVP), then Linux, Windows, and finally OpenWrt. The PoP runs on Linux from the start.
- **Routable over the public Internet**: everything on the wire is UDP over IPv4 or IPv6.
- **Automatic sign-in on recognised public Wi-Fi**: the client itself clears the captive portals of known networks and enrols the connection, without user action (section 4b).
- **A TCP alternative for the unstable segment**: between client and PoP, application TCP is replaced by a reliable transport built for links that fail (section 4c).
- **Start with an MVP** that tests one hypothesis before anything else is built: an iOS client and a Linux PoP (section 1a).
- **Multi-PoP** is part of the design from the start.
- **Generic layer 2**: the layer offers a link service independent of the carried protocol. Ethernet is one profile among others; a native link layer may be designed if it proves worthwhile.
- **Programmable kernel data path**: on Linux the fast path must be able to run entirely in the kernel with eBPF.
- **Hardware offload, in order**: kernel offloads first (UDP GSO/GRO, TUN offload, checksum offload, RSS and multiqueue); AF_XDP where kernel bypass is needed; DPDK only on a dedicated appliance with cores to spare, never on a small PoP VM or where the kernel's TCP carries the proxy's egress (`docs/research/hardware-acceleration.md`).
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
| Speedify, speed and redundant modes | Commercial reference: on the phone first, later on the router |
| The system's own Wi-Fi and cellular assistance | What a phone does with no extra software |
| Kernel MPTCP (minRTT, BLEST) | Academic reference for throughput |
| An existing Multipath QUIC stack | Recent standard reference |
| engarde | Pure duplication reference |
| OpenMPTCProuter / MQVPN, Bondix | If accessible at reasonable cost |

### Where `tresse` must differ from Speedify

Speedify already offers bonding with speed and redundant modes, automatic detection of real-time traffic, sharing of cellular links between nearby devices, per-link priorities and limits, help with captive portals, and clients on every major platform. Matching that list is not a reason to exist. What must be demonstrably better or new:

| Area | Speedify | `tresse` |
|---|---|---|
| Design assumption | Links of uneven quality | Links that fail constantly; outage as the normal event |
| TCP on the bad segment | Acceleration proxy | Replacement with freeze through outages and instant restart |
| Anticipation | Reactive | Prediction from position and history |
| Captive portals | Keeps the tunnel up while the user signs in | Accept once, replay automatically, store shared across devices |
| Lending devices | Encrypted sharing between Speedify users | Keyless relays that cannot read what they carry |
| Servers | The vendor's network | Self-hosted PoPs |

Until measured, every line of the right-hand column is an intention.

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
| Bulk TCP goodput on unstable traces, through the proxy of section 4c | Higher than end-to-end TCP (CUBIC and BBR) and than Speedify |
| Stall added after an outage, for proxied TCP | None: traffic resumes with the link |
| User actions needed during a trip, after first setup | None |
| Pooled goodput with phones on distinct carriers | ≥ 70 % of the sum of the paths measured simultaneously |
| Loss of one whole carrier while pooled across several | No perceptible effect on interactive traffic |

The fast-mobility target contradicts published train measurements (aggregation there does worse than the best single path). It is an open problem and is treated as such in section 14.

## 1a. MVP

The MVP exists to answer **two questions** before the rest of this brief is undertaken:

> 1. **Continuity.** On a phone, do Wi-Fi and cellular used together — duplication and fast rerouting, on top of an embedded WireGuard and a PoP in Paris — hold a video call better than Speedify on the same phone, and better than the system's own behaviour?
> 2. **Pooling.** When several phones lend their cellular links to one session, over Wi-Fi or USB-C, how much capacity and how much redundancy does the session really gain — in particular with phones on different carriers?

It corresponds to M0 plus M1. **The MVP is a mesh with total bonding, running on iOS and Android**: every link within reach — a phone's own Wi-Fi and cellular, and its peers' cellular links through the mesh — is a path of the same session, on both systems and between them. The PoP runs on **Linux**. iOS is built first, Android immediately after, on the same core. Build in three steps, each usable on its own: (A) one phone, Wi-Fi + cellular; (B) several phones pooled over the local network; (C) several phones pooled over USB on the harness.

### In

- An iOS app with a packet tunnel extension: the Rust core behind a C interface, and a thin Swift shell.
- An Android app with a VPN service: the same core behind the same interface, and a thin Kotlin shell; sockets bound per network.
- **Mixed meshes.** iPhones and Android phones are meant to pool together. Over a shared access point this is part of the MVP. Over Wi-Fi Aware it is a goal, **not a gate criterion**: pairing and data paths between the two systems are reported broken at the time of writing (section 17a).
- One PoP on a Paris VPS: Linux, Rust, user space, UDP.
- An embedded user-space WireGuard library as the crypto module, on top of `tresse` (no kernel WireGuard on a phone).
- The minimal authenticated header: path identifier, per-path sequence number, timestamp, MAC. Path validation and the anti-amplification cap, from day one.
- Two paths, each bound explicitly to its interface: Wi-Fi and cellular.
- Interactive: duplication on both paths while healthy, first copy delivered.
- Bulk: best path, switched as soon as it becomes suspect.
- State feedback every 20 ms and a per-path log (loss, delay, outages), stamped with the phone's position when the user allows it.
- **Pooling over the local network.** Other phones running the app lend their cellular link by acting as keyless relays for the session (relay mode of section 4d). Every phone runs `tresse`. **First local link: peer-to-peer Wi-Fi (Wi-Fi Aware)**, with no access point; **fallback: one access point the user controls** (a travel router, or one phone's personal hotspot) if spike 6 fails. Lending works identically on both.
- **Lending by token.** A lender grants a signed token bounded in rate, total volume and duration (section 4d). Devices of one account grant each other an unlimited token automatically; anyone else gets a bounded one. The mechanism is the same for acquaintances and for strangers; unknown devices only start with stricter defaults. A token outlives the connection: within its validity, two devices that meet again reconnect without any user action.
- **Fair share, decided by `tresse`.** Every member's own link is always used; a member on a weak carrier draws more on the others, and that is the point of the pool. `tresse` spreads the lending evenly over the lenders and the borrowing evenly over the borrowers, within each device's local settings, including when packets transit through other devices (section 4d).
- **Symmetric roles.** No device is "the borrower": every phone keeps its own session with the PoP and may both use its peers' links and relay for them (section 4d).
- **A mesh with no centre.** Any device may forward a peer's packets to a third device's cellular link, so not every pair needs pairing: up to five local hops, route chosen by the source, delegable tokens. No device holds a special role; when one leaves, the others carry on, in several separate groups if need be (section 4d).
- **Local links behind one interface.** The core sees "a local link to a peer" with measured properties; the shared access point, peer-to-peer Wi-Fi and USB are adapters. The token, relay and scheduling logic must not depend on which adapter carries the packets.
- **Pooling over USB-C.** Phones tethered by cable to the harness computer each appear as a network interface; no app is needed on them. This is the cleanest way to measure pooling with many phones.
- **Scheduling over N paths.** Interactive: duplication on the two best uncorrelated paths (different carriers first). Bulk: flows spread over all healthy paths by flow pinning, with per-path rate control. Per-packet striping of a single flow (`STRIPE`) is the last step of the MVP, enabled only on paths measured stable enough for it; until then one flow uses one path at a time.
- A command-line client for macOS and Linux as **development harness**: bench, `netem`, trace replay, and the receiver for USB pooling. It is not a product at this stage; it later becomes the Linux client.

### Out

FEC, reinjection, the TCP replacement, eBPF, hardware offload, layer 2, multi-PoP, the composite-path and delegation modes of section 4d, every platform other than iOS and Android, the gateway for devices that do not run `tresse` (section 4d; it comes with the router), automatic portals (on iOS the system handles them during the MVP), model-assisted sign-in, prediction, learning.

### Spikes before anything else (about a week)

1. **Two flows from inside the extension.** Two UDP flows from the packet tunnel extension, one required on Wi-Fi and one on cellular, at the same time, with the tunnel up, and without the option that forces all traffic into the tunnel. If this cannot be done, the MVP design changes.
2. **Coexistence with the system.** Recent iOS versions use cellular alongside Wi-Fi on their own. Establish whether this interferes with the tunnel's routes and how to coexist with it.
3. **Memory.** Footprint of the core inside the extension against the system's ceiling.
4. **Entitlement.** File the hotspot-helper entitlement request now: it is slow, and section 4b needs it later.
0. **The decisive test, before any protocol code.** A bare packet tunnel extension on two iPhones that holds (a) a Wi-Fi Aware link and (b) a link through a shared access point to the other phone, exchanges a keepalive every few seconds, and relays a test flow to its cellular link — for one hour, screen locked, on battery and then on mains, in normal and in low-power mode. Record when each link drops and why. Documentary evidence leans against local links surviving a locked screen (section 17a); the MVP's shape on iOS depends on this result.
5. **Lending phone.** A phone relaying another device's packets from the local network to its cellular link, for an hour, screen locked: is it allowed, and does it survive the system's background limits?
6. **Peer-to-peer Wi-Fi (gating for the first local link).** Can the tunnel extension, or the app on its behalf, hold peer-to-peer Wi-Fi links to several paired phones while cellular carries traffic, in the background? How many peers at once, and with what jitter? Does forwarding between two peer-to-peer links work on a device in transit? If the answer is no, the MVP falls back to the shared access point.
7. **USB pooling.** Several phones tethered by USB to the harness computer through a hub, on macOS and on Linux: are they all enumerated as usable interfaces at once, and how many?

### Size

Five to eight months for one person, baseline collection included. This is an estimate, revised upwards since the MVP took in Android, the mesh, tokens and fair share. Main uncertainties: what iOS allows from the tunnel extension, and Wi-Fi Aware between iOS and Android.

### Decision gate

On real use — three Paris–Bordeaux trips (train Wi-Fi + cellular), hotel and public Wi-Fi sessions, and walking out of Wi-Fi range — against Speedify on iOS and Android, the system's native behaviour, and plain WireGuard:

- perceived outage in a video call;
- interactive one-way latency at p99;
- data overhead;
- battery drain per hour.

For pooling, with 2, 4 and up to 10 phones, on one carrier and then spread over all available carriers, stationary and on the train:

- pooled goodput against the sum of what the same phones deliver **when all measured at the same time**, not one by one;
- interactive continuity when one carrier drops entirely;
- the bottleneck of the local link (Wi-Fi airtime, hotspot limits) against USB.

If the MVP does not do better on continuity, stop or rethink the approach. If it does, reinjection, the TCP replacement, FEC and prediction become legitimate, in that order.

### What to expect from pooling, honestly

- **Ten phones are not ten times the bandwidth.** Phones on the same carrier in the same place share the same cell: they compete for one pool of radio capacity. Adding phones on one carrier raises the session's share of a loaded cell, with quickly diminishing returns, and adds nothing once the cell is saturated.
- **Carriers are what multiply.** Each distinct network adds an independent cell. The realistic ceiling is one multiple per carrier, and virtual operators ride the same networks as their hosts. France has four networks today and is expected to go to three.
- **Redundancy is the solid gain.** With every network represented, an outage must hit all of them at once. Choose duplicates across carriers, never within one.
- **The local link can be the bottleneck.** Ten phones on one Wi-Fi network or one personal hotspot share its airtime, and a hotspot accepts a limited number of clients. Through an access point, a packet between two clients occupies the channel twice, which roughly halves the usable local rate. USB avoids this, which is why step C exists.
- **Each lender pays in data and battery.** Rate caps, quotas and consent are part of the feature, not an afterthought. Check the tethering terms of each plan.
- Record these as measured results, whatever they turn out to be (Q31).

## 2. Scope, platforms and context

### Platforms, in order

| Order | Platform | Role | Virtual interface | Links that can be combined |
|---|---|---|---|---|
| From the start | Linux | PoP | — | — |
| 1 | iOS | MVP, built first | Packet tunnel extension (layer 3) | Wi-Fi + one cellular line |
| 1 | Android | MVP, built right after iOS; mixed meshes with iOS | VPN service | Wi-Fi + cellular |
| 2 | Linux | Client; grows out of the development harness | TUN/TAP | Any interface |
| 3 | Windows | Client | Wintun | Any interface |
| 4 | OpenWrt | Router: every device behind it benefits | TUN/TAP + bridge | SIM, tethered phone, public Wi-Fi, Ethernet |

macOS is supported as a development harness from the start; a product client for it is not scheduled.

Known constraints, **to be verified before relying on them**:

- iOS activates only one cellular data line at a time.
- The iOS packet tunnel extension is layer 3 only, with a strict memory ceiling and background restrictions. Binding flows to a given interface from inside the extension is possible in principle but reported as delicate, and is incompatible with forcing all traffic into the tunnel.
- Recent iOS versions bring their own use of cellular alongside Wi-Fi, which may interfere with tunnels.
- Phones offer neither kernel WireGuard nor eBPF: encryption is embedded in the app, and the kernel data path concerns the PoP, then Linux and OpenWrt clients.
- The Ethernet profile of the link layer exists only where a TAP-like interface does (Linux, OpenWrt, to be studied on Windows); phones use the native point-to-point link.

### Reference devices

- **First: an iPhone 17 Pro** (Qualcomm X80 modem), on the current iOS.
- **Last phase: a GL.iNet Mudi 7** (GL-E5800, EU version): aarch64, quad-core 2.2 GHz, 2 GB RAM, battery powered; GL.iNet firmware 4.10 on an OpenWrt 23.05 base with a Qualcomm vendor kernel (kernel modules missing from the GL.iNet feed are not guaranteed); Qualcomm X72 modem; two nano-SIMs + eSIM in dual standby, **one SIM carrying data at a time**; Speedify for routers installed and scriptable through `speedify_cli`; stock multi-WAN handled by GL.iNet's own engine (`kmwan`), to coexist with.

### Links to combine

On a phone:

| Link | Notes |
|---|---|
| Wi-Fi | Home, hotel, train, station — or a hotspot on another carrier |
| Cellular, 4G/5G | CGNAT, short UDP mappings, handovers |

On the router (last platform):

| Link | Interface (to be discovered on the device) | Notes |
|---|---|---|
| Active SIM, 4G/5G | modem interface | CGNAT, short UDP mappings, handovers |
| Tethered phone, USB | USB Ethernet interface | A different carrier, uncorrelated with the first |
| Public Wi-Fi (trains, stations) | Wi-Fi client in repeater mode | Captive portal, quota, sometimes filtered ports |
| Ethernet | 2.5 GbE port as WAN | Stationary use |

### Use cases

- High-speed train (Paris–Bordeaux, 300–320 km/h): a handover roughly every 14 s, about 12 % handover failures, coated windows attenuating 25–30 dB, tunnels; on-board Wi-Fi behind a portal.
- Hotels and public Wi-Fi: portals, filtering, contention; leaving Wi-Fi range mid-call.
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
|   wg-external | wg-embedded | noise-wg | null                |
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
| `wg-embedded` | A user-space WireGuard library linked into the client, for platforms with no kernel WireGuard available to apps (phones, Windows); the tunnel it produces is carried by `tresse`. The MVP uses this module | 3 |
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

**Requirement**: when the client joins a public Wi-Fi network it recognises (train, station, hotel, airport…), the captive portal is cleared with as little user action as possible, and the path stays usable for the duration of the session. Captive portals are slow, intrusive and ask for more data than they need: the aim is to avoid them where a better mechanism exists, and to reduce them to one tap where it does not.

### Order of preference

1. **No portal at all: Passpoint / Hotspot 2.0 and roaming federations (OpenRoaming).** Where the venue supports it, the client authenticates at the Wi-Fi layer with an installed profile: no web page, no form, an encrypted link. Try this first on every platform that supports it.
2. **Semi-automatic portal sign-in (default).** Accept once, then re-accept automatically.
3. **Notification.** One tap on a companion device to approve what the portal asks.
4. **Manual**, through the router.

### The client handles the portal itself

The software that owns the paths is best placed to clear the portal and enrol the connection: it knows when a Wi-Fi path appears, it holds the other paths, and it decides when the new path may carry traffic. Portal handling therefore lives in the client, next to the tunnel, on every platform that allows it.

| Platform | What is possible | By what means |
|---|---|---|
| iOS | Joining known networks and installing Passpoint profiles: yes. Clearing a portal on the user's behalf: only with Apple's approval | Wi-Fi configuration interface open to any developer; hotspot-helper interface under a managed entitlement that Apple must grant, a component distinct from the tunnel extension |
| Android | Expected: yes (to be verified) | Binding to the captive Wi-Fi network and replaying the exchange; the system also implements the standard portal API |
| Linux, Windows | Yes | The client controls or cooperates with the Wi-Fi stack |
| OpenWrt | Yes, without restriction | The router owns the Wi-Fi association |

On iOS, until the entitlement is granted, the system's own assistant clears the portal and the client only reports the state. The request is filed during M0.

### Default mode: accept once, then re-accept

- **First visit**: the client detects the portal and notifies the user, showing what the portal asks for (terms, fields). The user accepts once. The exchange and the network fingerprint are recorded.
- **Later visits and renewals**: the recorded exchange is replayed with no user action, with a discreet notification that the network was joined.
- **If anything changed** — fingerprint, fields requested, terms, a payment step — the client stops and asks again. It never fills a field the user has not approved for that network.
- This mode needs no model and no pre-written connector: the recorded exchange is the connector.

### A store shared by all devices of an account

- **What is shared**: network fingerprints, recorded exchanges, the user's consents and chosen field answers. A network accepted on the phone is accepted at once on the laptop.
- **What is not**: the portal session itself. A portal usually authorises one device; each device replays the exchange for itself, with no further question to the user.
- **End-to-end encrypted** between the user's devices. The PoP only carries the store; it cannot read it.
- Conflicts are resolved in favour of the most recent explicit user decision; a revoked consent is revoked everywhere.

### Data minimisation

- Fill required fields only; leave optional ones empty.
- The user chooses, per network, what each field receives, and may use an alias or relay address they own. Stored answers are encrypted.
- The notification states plainly which personal data a portal demands, so the user can decline and keep the path unused.

### One portal for all devices

Because the router holds the Wi-Fi association, devices behind it never see the portal. For the user's own equipment the router is, in effect, the system-level replacement for captive-portal handling. This applies once the router platform exists; until then each client handles its own portals as far as its system allows (table above).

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

### Model-assisted sign-in (parked option)

Not needed by the default mode above. Kept as a possible aid for drafting connectors for portals never visited, to be revisited only if Q25 shows a need.

A small, specialised, fine-tuned language model can handle the long tail of portals that no connector covers, and repair connectors when a portal changes.

- **Role: the model drafts, the engine executes.** The model reads the portal's pages and outputs a connector in the declarative schema, by constrained decoding against that schema. It never issues network requests itself and never sees credentials: those are placeholders filled in by the engine.
- **Layered approach.** Most portals come from a handful of vendors and products. Order of resolution: (1) exact connector from the registry; (2) vendor template matched by fingerprint; (3) model-drafted connector; (4) manual fallback.
- **Where it runs.** The portal's network has no Internet access yet, but the client has other paths. Options, in order of preference: on a PoP or the user's own infrastructure, reached over another path; on a companion device; on the router itself only if a quantised small model fits its memory and time budget. Send the model the minimum needed (page structure, not personal data).
- **Portal pages are hostile input.** They may contain text aimed at the model. Defences: the model's output can only be a connector; the engine accepts only an allow-list of step types, only towards hosts matching the network fingerprint, with bounded steps and redirects; anything involving payment, personal data beyond what the user pre-authorised, or credentials on an unverified host is refused and escalated to the user.
- **Dry run and verification.** A drafted connector is validated statically, then tried; success is judged by the connectivity probe, not by the model.
- **Training data.** Recorded sign-in exchanges from the user's own sessions (with consent, secrets removed), plus portals generated from open-source and vendor captive-portal software in a lab. Hold out whole vendors for evaluation.
- **Feedback loop.** Successful drafts, once reviewed, enter the registry and the training set; failures are kept as negative examples.

This is an option evaluated by Q25, not a dependency: the feature must work with the registry and manual fallback alone.

### Session upkeep

- Re-authenticate before expiry; follow time limits and quotas; raise `quota_low` so the control plane can hold the link in reserve.
- Portal traffic is bound to the Wi-Fi interface and uses that network's resolver; it never goes through the tunnel, and tunnel traffic never goes out before the portal is cleared.

### Rules

- **Explicit consent, at a level the user chooses.** Accepting a network's terms on the user's behalf requires prior consent. Three policy levels: (a) per network, the default — accepted once by the user, then re-accepted automatically as long as nothing changes; (b) per category, opt-in — free, click-through portals with no credentials, no payment and no personal data may be accepted automatically on first visit; (c) manual only. A model-drafted connector follows the same policy and is never granted more than a reviewed one.
- Only networks the user is entitled to use. No quota or time-limit circumvention, no MAC address rotation, no bypass of payment or registration.
- **Credentials** (when a portal needs any) are stored encrypted, are sent only over HTTPS to a host matching the connector's fingerprint, and never appear in logs.
- Portal pages are untrusted input: parse defensively, bound sizes and redirects, and fuzz the connector engine.
- What each operating system permits is a hard limit: never work around a platform's portal handling by unsupported means.

The `portal_required` state exists from M1. Portal handling by the client is scheduled with M3 (Android) and M6 (router); on iOS it depends on the entitlement.

## 4c. Replacing TCP on the unstable segment

TCP cannot be replaced end to end: applications and servers speak it. It can be replaced **between the client and the anchor PoP**, which is where it behaves worst. This is expected to be the largest throughput gain of the project.

### Why TCP suffers on these links

- It reads every loss as congestion and cuts its rate, although the loss comes from the radio.
- After an outage its retransmission timer backs off exponentially: the connection can stay frozen for seconds after the link has returned.
- It restarts slowly, with no memory of the rate it had.

### Split proxy

- The client terminates the application's TCP connection locally.
- Between client and anchor, the bytes travel in **`tresse` streams**, the reliable transport described below.
- The anchor opens an ordinary TCP connection to the real server.
- The proxy sits before the crypto module; it never decrypts application data (TLS stays end to end).

Ways to capture traffic, by platform: transparent redirection on Linux and OpenWrt; a user-space TCP termination library where only packets from a virtual interface are available (Apple platforms); a local SOCKS or HTTP CONNECT proxy as the simplest mode.

### `tresse` streams: a reliable transport specialised for unstable links

Design goals, each one a departure from TCP:

| Property | Behaviour |
|---|---|
| Loss is not congestion | Per-path, delay-based rate control; a loss tied to a path event (handover, outage) does not reduce the rate of the stream |
| No backoff through outages | When every path is down the stream **freezes**: timers are suspended, nothing inflates. It resumes on the first sign of life, triggered by probes and radio signals |
| Instant restart | Resume near the rate remembered for this context (cell, location), after a short validation |
| No cross-stream blocking | Streams are multiplexed; a stream waiting for a retransmission does not hold the others |
| Multipath recovery | Selective acknowledgements, NACK, reinjection on another path, optional per-stream FEC |
| Zero-round-trip open | A stream opens inside the existing session with no handshake of its own; the first data travels with the open |
| Deadlines and priorities | Per stream: fully reliable, or reliable until a deadline, with a priority |
| Survival | A stream survives path changes, address churn and outages up to a configurable hold time |
| Bounded memory | Flow control with back-pressure to the local TCP connection on both sides |
| Uplink care | Acknowledgements take the best uplink path and are duplicated when cheap |

Offered in three ways: the transparent TCP proxy above; a native library (Rust crate and C interface) for applications that want streams and deadline-bound datagrams directly; and as the mechanism behind session preservation (section 4a).

### Build or reuse

Do not write a reliable transport from scratch before measuring the alternative. Evaluate first an existing QUIC implementation in Rust carrying the streams over `tresse` paths, with a custom rate controller and the freeze behaviour; write a minimal dedicated protocol only if QUIC proves too heavy on the router or cannot express the outage behaviour (Q27).

### Limits

- **QUIC and HTTP/3 cannot be proxied**: they are encrypted and run over UDP. They handle loss better than TCP, but they are out of reach.
- A corporate VPN on top hides TCP from the client: nothing to proxy.
- Video calls are not concerned; they already use UDP.
- **End-to-end semantics change.** The client acknowledges data before the server has received it: if a proxy fails, acknowledged data may be lost. The feature is opt-in, configurable per destination and port, and documented plainly.
- Converting TCP to MPTCP is the standard alternative; published measurements show it behaves poorly in fast mobility. Keep it as a baseline, not as the design.

Scheduled after the MVP, as milestone M2b.

## 4d. Cooperating nodes: discovery and composite paths

A user will often run `tresse` on several devices at once: a phone that joins the Wi-Fi of a router which itself bonds several links. Without cooperation the phone duplicates over Wi-Fi and cellular, the router duplicates again what it receives, and one packet leaves three or four times. Nodes must recognise each other and share the work.

### Discovery and authentication

- A node announces itself on the local network (local service discovery, or a probe to the gateway on an agreed port).
- **Discovery alone is never trusted.** Nodes authenticate each other with the keys of the same account before changing any behaviour. Otherwise any public Wi-Fi could pose as a `tresse` router to make a client lower its guard.
- On platforms that gate local-network access behind a user permission, request it once and degrade cleanly if it is refused.

### Cooperation modes

| Mode | Principle | Benefit | Limit |
|---|---|---|---|
| **Composite path (default)** | The phone keeps its own session with the PoP. The router offers itself as one path, already protected, and carries the phone's `tresse` packets as opaque payloads over its own links | Continuity when the phone leaves the router's range; no double redundancy; no double encryption | One extra header per packet |
| Relay | The router keeps the session; the phone lends its cellular link by acting as a keyless ingress relay for the router | One more carrier for the router | The app must stay active on the phone |
| Delegation | The phone suspends its tunnel and lets the router do everything | Lowest battery use | The phone's cellular link is unused; sessions break when it leaves the Wi-Fi |

### Composite path, in detail

- The device always owns its session; only its set of paths changes. Leaving the router's range removes one path and nothing else.
- The router advertises the properties of the path it offers: capacity, loss, delay, and above all **"already redundant"**. The phone's scheduler then stops duplicating onto its own cellular link and holds it in reserve.
- The router recognises `tresse` traffic by its clear header, reads its class, and applies an "already protected" policy without decrypting anything. It does not duplicate what the phone has already duplicated.
- The PoP keeps a stable session identity per device, whatever the paths in use.

### Pooling several phones

Relay mode generalises to any number of devices. It is part of the MVP (section 1a).

- **No content keys.** A relaying device forwards opaque, authenticated `tresse` packets; it holds no session or encryption key and cannot read what it carries. It holds only a **hop key** (see lending tokens) to check who is sending.
- **Symmetric pool.** Every device keeps its own session with the PoP and its own cellular link as first path. Each may use its peers' links and relay for them at the same time; nobody is designated borrower or lender.
- **Up to five local hops.** A packet goes from its source through zero to four transit devices to an exit relay, then out through the exit relay's cellular link. See "Transit and mesh" below.
- **Fair share, decided by `tresse`.** A relay queues per source, its own traffic first; lending and borrowing are spread evenly within each device's local settings (see "Fair share"). A ledger of bytes carried for each peer is kept on both sides and shown to the users.
- **Pairing**: devices of one account pair automatically; others pair by explicit, mutual consent (a code to scan, or over the local link). Either side can stop at any time.
- **Limits set by each device** through lending tokens, plus a battery floor. Peers' schedulers treat them as path properties.
- **Scheduling**: own cellular first; the duplicate of interactive traffic goes to a peer on **another carrier**; remaining peers serve as overflow for bulk. Never count two phones on one carrier as independent for redundancy. The pool need not be a full mesh: a link to a peer on a different carrier is the one worth having.

### Lending tokens

Lending is granted by a **token**: a small object signed by the lender and handed to the borrower at pairing. It works the same between devices of one account, people who know each other, and strangers; only the defaults differ.

| Field | Purpose |
|---|---|
| Borrower public key | The token is usable by that device only |
| Maximum rate | Instantaneous cap |
| Total volume | Byte quota |
| Duration | Expiry: "this trip" (one hour without contact), a day, a week, or a date. The token survives disconnections until then |
| Credit limit (optional) | How far the holder's balance may go negative; unset by default between acquaintances (see fair share) |
| Allowed classes | For example interactive only, or everything |
| Delegable, and remaining depth | Whether the holder may issue sub-tokens (see transit and mesh) |
| Identifier and signature | Revocation and ledger |

- **The lender is authoritative.** Its relay counts bytes and cuts at expiry; the borrower cannot cheat. The PoP does not need to know the token.
- **Hop key, not session key.** On grant, both sides derive a key used only to authenticate packets on the local hop. The relay verifies that a packet comes from the token holder and learns nothing else.
- **Limits are path properties.** The borrower's scheduler knows the remaining rate, volume and time, and withdraws before the cut instead of suffering it.
- **Immediate revocation** by the lender: the path closes, the session continues on the others.
- **Renewal by notification** ("extend for an hour?"), the same gesture as for portals.
- **Reciprocal by default.** A pairing issues two tokens, one each way, with the same limits; the symmetric pool follows from that.
- **Same account**: an unlimited token, issued automatically, exempt from fair-share accounting.
- **Ledger** on both sides: what was lent, to whom, how much.

### Reconnection

A token is durable: both sides store it with its counters. A loan granted for a week must resume by itself each time the two devices meet again.

- **Recognition without exposure.** Each side announces a rotating identifier derived from the token, so that only the two holders recognise each other; a bystander cannot track a device from one trip to the next.
- **Proof, then a fresh hop key.** Both prove possession of their keys and derive a new hop key for this connection. Nothing from a previous connection is reused on the air.
- **Counters resume.** Volume used, time left and the fair-share balance continue from the ledger; the lender's copy is authoritative.
- **No user action**, unless the token expired or was revoked. A revocation is remembered until the token's expiry.
- Where the system keeps its own pairing for the radio link, rely on it; the token stays the source of truth for what is allowed.

### Fair share

Sharing must be a share. Fairness here does **not** mean equal bytes exchanged: a member whose carrier is poor on this stretch will draw more on the others, and helping it is what the pool is for. Fairness means that everyone contributes what their link can give, that no lender is loaded more than the others, and that no borrower is served better than the others. `tresse` decides, within each device's local settings.

- **Everyone contributes.** A member's own cellular link is always part of its paths and is used as far as it is worth; borrowing comes on top. Nobody rides on the pool while keeping its own link idle.
- **Local settings bound everything.** Each device sets what it is willing to lend: rate, volume per day or per trip, battery floor, classes. Nothing outside the device can raise them.
- **Lending spread evenly over lenders.** When several peers can carry a flow, the source's scheduler loads them in proportion to what each offers, so that every lender spends about the same fraction of its allowance. No lender is drained while another sits idle.
- **Borrowing spread evenly over borrowers.** A relay divides what it lends among the peers asking for it by max-min fairness: each gets an equal share, and what one does not use goes to the others. Interactive traffic is served before bulk.
- **What is counted.** Bytes that left through a device's cellular link for someone else, and separately bytes merely forwarded in transit (battery and airtime, not data). The borrower signs a receipt every few megabytes, so both sides hold the same figures.
- **Balance as information, cut-off as an option.** The balance per peer (carried for it, minus carried by it) is shown to the user. A lender **may** set a credit limit after which it stops carrying for a peer; it is unset by default between acquaintances and set by default for unknown devices.
- **Through transit devices.** Counters stay pairwise along the chain, however long. A transit device spends no data for others; its forwarding work has its own counter and enters the scheduler's choice, so that transit spreads over the devices able to do it.
- **Unknown devices.** Identity is a key, so a new identity costs nothing: an unknown device starts with a small credit limit, raised as receipts accumulate. Keys are per relationship, so two lenders cannot correlate one borrower.
- **Shown to the user**: given, received and balance per peer, the share of each lender's allowance in use, and a plain statement when a setting has limited someone.

### Transit and mesh

Pairing every pair grows quadratically: six phones need fifteen pairings for a full mesh. So **any** device may forward a peer's packets to a third device it is linked to. There is **no central relay**: transit is a capability every node has, not a role one node holds.

- **Up to five local hops**, enforced by a hop counter in the header. Five is a ceiling, not a target: on one channel the usable rate falls roughly as one over the number of hops, and each hop adds delay and jitter. Hop count is a path property; the scheduler prefers short routes, and long ones serve mostly as redundancy and for interactive duplicates.
- **Path-vector advertisement.** Each device tells its direct peers which exit relays it can reach, through which chain of devices, and with what properties (carrier, rate, remaining volume, transit load of the weakest link). A device re-advertises what it learnt with itself appended, drops any route that already contains it, and stops at five hops. Loops are impossible by construction, as in BGP's path attribute (section 7). There is still no global topology and nothing to elect.
- **Source routing by label.** The sender chooses a route among those advertised and sets it up once with a control frame that travels along the chain; each device on it stores a short label. Data packets then carry only the label and the hop counter, not the list of devices. A route whose label is unknown to a device is torn down and the source falls back to another.
- **No election, no shared state.** Tokens, hop keys, balances and receipts are all pairwise. Nothing in the pool depends on a device that could leave.
- **Departure and partition.** When a device leaves, the paths through it close by the ordinary path state machine, within the rerouting target, and traffic moves to the remaining ones. If the mesh splits, each part goes on as its own pool with whatever carriers it holds; parts merge again when a link reappears. No session breaks: every device keeps its own session and its own cellular path.
- **Transit stays blind**: hop key only, like any relay.
- **Delegated tokens.** An exit relay grants a neighbour a delegable token; each device along the chain issues the next a sub-token that can only narrow its own limits, and answers for its use. Delegation depth is bounded by the hop ceiling. Fair-share balances follow the same chain, pair by pair.
- **Transit load is shared.** Forwarding costs battery and airtime. Each device caps what it forwards and advertises its load; sources prefer the least loaded transit device, mains-powered devices and, later, the router.
- **Only needed without an access point.** Through a shared access point every device reaches every other and only tokens matter.

### Local links

The core knows one abstraction, **a local link to a peer**, with measured capacity, delay and loss. A pair of devices has zero, one or several local links, and the scheduler uses the best one. Each technology is an adapter:

| Local link | Role | Limit |
|---|---|---|
| Shared access point the user controls (travel router, or a personal hotspot) | Fallback topology of the MVP; no pairing at the radio level | Single point of failure; each relayed packet uses the channel twice; client limit on hotspots |
| Public Wi-Fi shared by the devices | Opportunistic | Client isolation often prevents devices from seeing each other |
| Peer-to-peer Wi-Fi (Wi-Fi Aware where the system offers it; the vendor's older peer-to-peer Wi-Fi as fallback) | **First local link of the MVP.** No access point; coexists with an infrastructure network; common to iOS and Android | Recent system versions only; pairing step; peer count, jitter, background behaviour and cross-vendor interoperability to be measured (Q32) |
| Bluetooth Low Energy | Signalling, peer rediscovery when a Wi-Fi link drops; last-resort carrier for low-rate interactive duplicates | Very low rate |
| USB | Harness and measurements; a host that enumerates several tethered phones | Needs a host computer or router |

When the shared access point has its own uplink (hotel Wi-Fi, fibre), that uplink is simply one more path of every session. Losing the access point dissolves the pool but breaks no session: each device still has its own cellular path.

### Gateway for devices that do not run `tresse`

A laptop, a television or a guest's device needs a real IP gateway that takes their traffic and braids it over the pool.

- **Router, Linux or macOS node: yes.** It is the access point or announces itself as default gateway, owns a session with the PoP, and uses the phones as keyless relays. This is the composite path seen from the other side, and it ships with the router (M6).
- **Phone as IP gateway: no.** Mobile systems do not let an app route other devices' packets.
- **Phone as local proxy: a stopgap, not planned.** It needs manual configuration on each device, covers mostly TCP, and its background behaviour is uncertain.

### To reserve in the format from the first version

Relay mode ships with the MVP. The composite path comes with the router (M6), but all of these must exist in the wire format from M1, because they are painful to add afterwards:

1. a discovery and authentication message between nodes, independent of the local link that carries it, and the lending token with its hop key, its rotating reconnection identifier and signed usage receipts;
1. a route label and a hop counter for transit through the mesh, and the route advertisement and set-up control frames;
2. the notion of a composite path with advertised properties;
3. a scheduling rule: do not double what a path already protects;
4. a per-device session identity at the PoP.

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

Two things to settle before the format is frozen:

- **A compact form of the header.** Thirty-two bytes on top of the encryption layer and UDP weigh heavily on a 150-byte voice packet, twice over when it is duplicated. Define a short form for small interactive packets (truncated sequence numbers, implicit fields).
- **A flag marking a payload as already protected** by another `tresse` node (section 4d).

### Control frames

`PATH_CHALLENGE`, `PATH_RESPONSE`, `PATH_STATUS` (highest number received per path, loss mask, relative delay, delivery rate, radio measurements, predicted outage), `NACK`, `FEC_REPAIR`, `KEEPALIVE`, `POP_HANDOVER`, `NODE_HELLO` and `PATH_PROPERTIES` (section 4d).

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

The user-space core remains the reference implementation, and the only data path on iOS, Android, Windows and macOS. The kernel data path therefore concerns the PoP first, then the Linux and OpenWrt clients.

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
| DPDK | Dedicated PoP appliance only, opt-in build feature; not on a small VM | Full kernel bypass with poll-mode drivers |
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
- DPDK also takes the NIC away from the kernel's TCP, which carries the egress of the TCP proxy (section 4c, ADR 0009): a DPDK PoP would need a user-space TCP/IP stack.
- DPDK busy-polls and wants dedicated cores and huge pages: acceptable only on a dedicated PoP appliance with cores to spare; unsuitable on a small PoP VM and on a battery-powered router. Order of preference everywhere: kernel offloads (batched sockets, UDP GSO/GRO, TUN offload), then AF_XDP if the driver allows, then DPDK (`docs/research/hardware-acceleration.md`).
- Virtual machines expose few offloads (typically virtio: checksum, segmentation, multiqueue). Full offload and SR-IOV usually require bare metal or specific cloud instance types. Check what the chosen PoP actually exposes before designing around it.
- At the rates targeted by a single user (hundreds of Mbit/s at most), bypass may bring little throughput; the expected gain is lower jitter and lower CPU per packet on loaded PoPs. This must be measured, not assumed (Q20).
- Offloads can interfere with the protocol: receive coalescing reorders or merges datagrams and distorts timing, segmentation offload changes pacing. Verify each offload against the latency principles of section 4 and disable any that hurts them.
- All of the above depends on kernel, driver and NIC versions: detect at run time, log what was enabled, and never assume.

## 11. Repository layout

| Crate | Role |
|---|---|
| `tresse-proto` | Wire format, encoding and decoding; no I/O |
| `tresse-core` | Session, paths, scheduler, rerouting, FEC, congestion; no I/O |
| `tresse-crypto` | Crypto module trait and its implementations |
| `tresse-node` | Discovery and authentication between nodes of one account, composite paths, relay mode |
| `tresse-stream` | Reliable streams for unstable links: rate control, freeze, instant restart, deadlines; native library interface |
| `tresse-tcp` | TCP capture and termination, split proxy on client and anchor, back-pressure |
| `tresse-adapt` | TUN/TAP, native link, classification, flow label, fragmentation, link profiles |
| `tresse-io` | `PacketIo` trait, capability detection, socket and `io_uring` backends |
| `tresse-io-afxdp`, `tresse-io-dpdk` | Optional accelerated backends |
| `tresse-io-apple`, … | Platform adapters |
| `tresse-ebpf` | eBPF programs of the fast path (TC, XDP) and shared map layouts |
| `tresse-kplane` | Loader, slow path, and bridge between maps and the control plane |
| `tresse-ffi` | C interface and Swift/Kotlin bindings |
| `apps/ios`, `apps/android`, `apps/windows` | Native shells: tunnel extension or VPN service, settings, notifications. Kept as thin as possible |
| `tresse-client` | Client daemon (OpenWrt, Linux, macOS) |
| `tresse-pop` | PoP daemon, relay and anchor roles, session preservation |
| `tresse-probe` | Collection: radio, position, Wi-Fi, per-link statistics, Speedify statistics |
| `tresse-portal` | Captive-portal detection, network fingerprinting, connector engine and registry, vendor templates, learning mode, optional model-assisted drafting |
| `tresse-pilot` | Control plane: heuristics, prediction, learning |
| `tresse-ctl` | CLI and local API (JSON, Prometheus, event stream) |
| `tresse-bench` | Test bench, trace replay, comparative reports |
| `tresse-sim` | Deterministic simulator of the core, for research |
| `tresse-conformance` | Conformance tests shared by all data paths and backends |

The data path must stay correct if the control plane stops.

## 12. Milestones and exit criteria

The pull-request sequence leading to the MVP (M0 and M1), with its gates, is in [ROADMAP.md](ROADMAP.md). Follow it in order: the core, then Linux only (client and PoP), then the iOS mesh, then Android.

Durations are estimates. Each milestone ends with a measurement report in `docs/reports/`. Do not start a milestone before the previous one meets its criteria. Client platforms come in a fixed order: **iOS and Android together in the MVP, then Linux, Windows, OpenWrt**.

| Milestone | Content | Exit criterion |
|---|---|---|
| M0 — Baseline and harness (about 2 weeks) | Bench (`netem`, trace replay), the instability stressor suite of section 4a, command-line harness client on macOS and Linux, PoP skeleton; the iOS spikes of section 1a; measurements of every baseline, on the bench and on the phone | Spikes conclusive; one replayable Paris–Bordeaux trace; complete baseline table, including behaviour under each stressor |
| M1 — MVP: mesh with total bonding on iOS and Android, Linux PoP (5–8 months) | Section 1a: `tresse-proto`, `tresse-core`, C interface, iOS packet tunnel extension, Android VPN service, embedded WireGuard, Wi-Fi + cellular, classes `RT` and `BULK`, detection and suspect path; relay mode and symmetric pooling of several phones over peer-to-peer Wi-Fi (shared access point as fallback) and, on the harness, over USB; lending tokens with delegation, reconnection and fair share decided by the scheduler within local settings; transit through the mesh over up to five local hops, with no central role; the local-link abstraction; flow pinning over N paths; header fields for the composite path reserved | The decision gate of section 1a; rerouting < 50 ms on the bench; no amplification possible; within the extension's memory ceiling |
| M2 — Rerouting and throughput (2–3 months) | Reinjection, cross-path NACK, sliding-window FEC, per-path congestion control, `STRIPE` class | Latency and rerouting targets of section 1; stationary throughput ≥ 90 % of the sum |
| M2b — TCP replacement (2–3 months) | `tresse` streams (on an existing QUIC stack or a minimal protocol, per Q27), split TCP proxy on client and anchor, freeze and instant restart, session preservation | Proxied TCP goodput above end-to-end CUBIC and BBR and above Speedify on unstable traces; no stall after an outage; bounded memory under back-pressure; semantics documented |
| M3 — Phone clients completed (1–2 months) | What the MVP left out on iOS and Android: radio measurements, portal handling by the client (section 4b), shared portal store | Portals of known networks cleared by the client on both systems; same conformance tests on both |
| M4 — Linux client (about 1 month) | The harness hardened into a product client: TUN/TAP, service integration, kernel WireGuard as an optional crypto module | Conformance; daily use on a laptop with Wi-Fi and a tethered phone |
| M4b — Kernel fast path and accelerated I/O (1–2 months) | XDP ingress relay; `RT` and `BULK` in eBPF on Linux with kernel WireGuard; AF_XDP backend; capability detection; DPDK on the PoP if the hardware allows | Conformance identical to the portable core; no ordinary packet in user space in kernel mode; measured gain in latency and CPU; clean fallback when an offload is missing |
| M5 — Windows client (1–2 months) | Wintun adapter, interface binding, service and installer | Conformance; Wi-Fi + tethered phone aggregated |
| M6 — OpenWrt router and cooperating nodes (2–3 months) | Router build on the reference device, portals handled by the router, stock multi-WAN coexistence; composite path of section 4d (relay mode already exists since M1); gateway for devices that do not run `tresse`, with phones as relays | A phone behind the router keeps its session, does not double the router's redundancy, and continues without a break when it leaves the router's range; an unequipped laptop behind the router uses the pooled phones |
| M7 — Generic link layer (4–6 weeks) | Link service, fragmentation, protocol registry; native point-to-point profile; Ethernet profile; native multipoint only if Q18 is conclusive | Native link carrying IPv4 and IPv6 on every platform; stable Ethernet bridge between router and PoP; a profile added without modifying the core |
| M8 — Multi-PoP (1–2 months) | Ingress relays, anchor, warm standby, `POP_HANDOVER` | Stable egress address with two relays; anchor switch measured and documented |
| M9 — Learned control plane (ongoing) | Outage predictor, contextual bandit, offline learning. Position logging starts at M1, so the predictor can begin early | p95 gain on unseen traces, with no p99 regression |

## 13. Control plane

Imposed order, from most profitable to most speculative:

1. **Outage predictor**, supervised on position and history; on rail, a one-dimensional problem (distance along the line) with planning over the next 60 seconds.
2. **Contextual bandit** over a small action space: active paths per class, FEC rate, suspicion thresholds, radio band mask, holding a quota-limited link in reserve. Heuristic guard rail; no exploration during a flagged video call.
3. **Propensity logging** from day one, to allow off-policy evaluation.
4. **Conservative offline learning** on accumulated traces.

Available context: position, speed, heading, cell, RSRP/SINR, time, Wi-Fi network type, remaining quota, current traffic class. Position sources behind a `PositionSource` interface: the train Wi-Fi portal's local API if it exists (to be verified), the phone's own location service, a USB GPS receiver.

The local API exposes state, metrics and an event stream (`outage_predicted`, `path_changed`, `portal_required`, `quota_low`, `pop_changed`). On phones the client app consumes this stream itself (notifications, status). A desktop companion (menu bar) is out of scope; only its interface must be stabilised.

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
| Q25 | Does a specialised, fine-tuned model sign in to unseen portals reliably and safely? | With constrained output and an engine that enforces the rules, a small fine-tuned model clears most click-through portals it has never seen, and resists instructions planted in portal pages | Held-out vendors and real portals; comparison of registry only, vendor templates, a general model with a prompt, and the fine-tuned model; adversarial pages; latency and memory on PoP, companion device and router | Success rate on unseen portals clearly above templates alone; zero rule violations under adversarial pages; sign-in within a few seconds | Vendor templates already cover nearly all cases, or any rule violation that the engine cannot prevent |
| Q26 | How much does replacing TCP on the unstable segment gain? | Streams that do not treat loss as congestion, freeze through outages and restart at a remembered rate deliver several times the goodput of end-to-end TCP at 1–2 % loss, and remove the post-outage stall | Unstable traces and the stressor suite; end-to-end CUBIC and BBR, QUIC end to end, MPTCP proxy, Speedify, and `tresse` streams; goodput, stall after outage, fairness towards other traffic | Clear goodput gain; stall after outage near zero; no harm to competing flows beyond an agreed bound | Gain within noise of BBR or QUIC end to end, or unfair behaviour that cannot be bounded |
| Q27 | Build the reliable transport on an existing QUIC stack, or write a minimal one? | An existing stack with a custom rate controller and freeze logic is sufficient and far cheaper to maintain | Prototype on a Rust QUIC implementation; measure CPU and memory on the router, and whether freeze, instant restart and multipath recovery can be expressed | QUIC-based version meets the targets within the router's budget | It cannot express the outage behaviour, or costs too much on the router: write the minimal protocol |
| Q28 | How far can captive portals be avoided altogether? | Passpoint and roaming federations cover a useful share of the networks actually visited; where they do not, accept-once replay covers almost all the rest | Inventory of the networks met on real trips: which offer Passpoint or a federation, which offer the standard portal API, which need a browser; success rate of replay over repeated visits; support in the router's Wi-Fi stack and on each operating system | A table per network type with the cheapest working method; share of sign-ins needing no user action | Passpoint is absent from the networks that matter and replay breaks too often: keep notification as the default |
| Q29 | Can a phone app really use Wi-Fi and cellular together, reliably, from inside its tunnel? | Yes on both systems, with explicit interface binding and without forcing all traffic into the tunnel; the system's own assistance can be coexisted with | The M0 spikes on iOS, then the same on Android; long sessions, screen locked, low-power mode, network changes; interaction with the system's own use of cellular alongside Wi-Fi | Both paths usable simultaneously for hours, in the background, with no route leak | The system refuses or silently breaks one of the two paths: reduce the phone client to fast failover, or change the first platform |
| Q30 | Do cooperating nodes remove double redundancy without hurting continuity? | With a composite path that advertises "already redundant", data overhead behind a router drops to the router's own, and leaving the router's range causes no session break | A phone behind a `tresse` router, with and without cooperation; overhead, latency, and behaviour when walking away | Overhead close to a single layer of redundancy; no break on leaving | The advertised properties are too stale to schedule on |
| Q31 | How does pooled capacity scale with the number of phones? | Capacity grows with the number of distinct carriers, not with the number of phones; on one carrier the gain saturates after two or three phones; the local wireless link caps the pool before USB does | 1 to 10 phones, all on one carrier, then spread over every carrier; stationary and on the train; Wi-Fi network, personal hotspot and USB as local link; simultaneous per-path measurements as reference | A scaling curve per configuration, and a rule for how many phones are worth pooling | — (the result is the deliverable, favourable or not) |
| Q32 | Can phones pool without any access point? | Peer-to-peer Wi-Fi gives each pair a direct link good enough for relaying, alongside cellular and in the background; a sparse mesh across carriers is enough | 2 to 10 phones, peer-to-peer Wi-Fi against a shared access point: peers reachable at once, rate, jitter, battery, behaviour with the screen locked and from the tunnel extension; iOS–Android pairs | Relaying over peer-to-peer links within a stated margin of the access-point case, for an hour, unattended; rate, delay and jitter measured for one to five hops, and the hop count beyond which a route is not worth using; the pool survives the departure of any device, split included | The system limits peers or background use too much: keep the shared access point as the only supported topology |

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
- iOS: number of cellular lines active for data; memory ceiling of the tunnel extension; binding flows to Wi-Fi and to cellular from inside the extension, and the options that forbid it; interference from the system's own use of cellular alongside Wi-Fi; background and low-power behaviour; local-network permission; peer-to-peer Wi-Fi from an app with a tunnel extension (peers at once, background, pairing); relaying for peers in the background; conditions and delay for the hotspot-helper entitlement.
- Android: binding sockets per network while a VPN service is active; keeping cellular up under Wi-Fi; clearing a captive portal from an app; radio measurements available to apps.
- Windows: interface binding with Wintun, and what the Wi-Fi stack lets a service control.
- macOS: layer-2 possibilities.
- Networks: UDP NAT mapping lifetime per carrier; ports filtered on train Wi-Fi; position API of the train portal; the actual sign-in flow of each targeted portal and whether it can be completed without a browser; Passpoint and OpenRoaming support in the router's Wi-Fi stack and firmware, and their availability on the networks actually used; which system interfaces each operating system offers for hotspot authentication, and under what conditions.
- Speedify: presence of the command line in the router version, format of its statistics.
- Implementations: anti-replay window and maintenance state of boringtun and GotaTun; maturity of the Multipath QUIC stacks used as baselines.

## 17a. Documentary findings on background local links (December 2026)

From vendor documentation and developer forums; none of this replaces the tests of section 1a.

**iOS — established**

- A packet tunnel extension runs in the background for as long as the VPN is up. Paths to the PoP over Wi-Fi and cellular raise no objection of principle.
- Packet tunnel providers always have local-network access, independently of the permission granted to the app.
- Wi-Fi Aware **from the app** does not survive: connections close when the app is suspended, the framework does nothing to prevent suspension, idle connections are closed after a few minutes, and there is no state restoration. Any Wi-Fi Aware link must therefore live in a process that keeps running, and must carry keepalives.
- Wi-Fi Aware needs iOS 26 and an iPhone 12 or later; pairing goes through a system interface, per pair.

**iOS — open or worrying**

- Wi-Fi Aware **from inside the tunnel extension** is not documented either way. This is the decisive unknown.
- A 2024 report on the older peer-to-peer Wi-Fi: links held by a packet tunnel dropped when the screen locked, and the extension could not discover peers. Apple's support answered that no current API covered this, and that infrastructure Wi-Fi is typically dropped on screen lock, background services being expected to use cellular. **The shared-access-point fallback is exposed to the same behaviour.**
- Wi-Fi Aware between iOS and Android: pairing completes on the Android side but no data path is established; no fix confirmed. Pairings between iPhones are also reported to be lost after a while.
- Apple supports packet tunnel providers for VPN use only: expect no vendor help on relaying.

**Android**

- A VPN service promoted to the foreground runs indefinitely; binding a socket to a given network is a supported operation.
- No background restriction is documented for Wi-Fi Aware, but it can become unavailable at any time (Wi-Fi off; on some devices, hotspot or Wi-Fi Direct in use), and all sessions must then be discarded and rebuilt.
- The number of simultaneous data paths is device-dependent and exposed by the system; query it rather than assume it.

**Store acceptance (iOS)**

- VPN apps must use the system VPN interfaces and be published by an organisation account, with a privacy policy that forbids selling or disclosing user data.
- Precedent: Speedify ships on the App Store with cellular sharing between users on one Wi-Fi network.
- Risks: repeated rejections under the VPN guideline are reported even by publishers who believe they comply; relaying for strangers and multi-hop meshes have no precedent. Submit early with the simplest perimeter (one account, shared access point) and widen afterwards.

**Consequences**

- If local links do not survive a locked screen on iOS, pooling on iOS works only with the phone in use or on mains, and Android carries background meshing. Say so in the product rather than hide it.
- Design every local link to be lost and rebuilt at any moment; tokens and reconnection (section 4d) already assume it.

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
- Apple developer forums, to read before the iOS spikes: UDP over both Wi-Fi and cellular within a packet tunnel provider (https://developer.apple.com/forums/thread/692930); binding to the cellular interface (https://developer.apple.com/forums/thread/795079); system use of cellular alongside Wi-Fi and packet tunnels (https://developer.apple.com/forums/thread/860511); hotspot helper (https://developer.apple.com/documentation/networkextension/hotspot-helper).
- RFCs: 8681 (sliding-window FEC), 6330 (RaptorQ), 8985 (RACK-TLP), 9221, 9298, 9484, 3550, 4271 (BGP-4), 8908 and 8910 (captive portals; numbers to be confirmed).
- eBPF and I/O: Linux kernel documentation (`Documentation/bpf`, AF_XDP, `io_uring`), the `aya` project for Rust, DPDK documentation, BIRD and GoBGP for BGP. Locations to be looked up by Claude Code; not verified here.
