# tresse

**The network stack for travellers and unstable networks.**

`tresse` (French for *braid*) weaves every link a device has — cellular,
tethered phones, public Wi-Fi, Ethernet — into one connection that holds:
traffic is spread over all of them, moved off a failing link within
milliseconds, and sessions survive outages. A device talks to a **PoP**
(point of presence) on a server; the PoP is the fixed end of the braid and
the exit to the Internet.

It is meant for the train, the car, the conference hall and the places
where networks fail: a video call should not notice a tunnel, a download
should use every link at once.

> Status: in development. The core, the Linux client and the Linux PoP
> work end to end; the iOS client is next, then Android. See
> [ROADMAP.md](ROADMAP.md).

## How it works

```
 device                                                   PoP (Linux server)
┌──────────────────────────────┐                        ┌──────────────────────────┐
│ apps                         │   UDP, one socket per  │                          │
│  │ TCP   → split proxy ─┐    │   link, IPv4 or IPv6   │  streams → kernel TCP ─┐ │
│  │ UDP   → relay ───────┤    │ ═══ cellular ════════► │  datagrams → UDP ──────┤ │
│  │ other → tunnel ──────┤    │ ═══ Wi-Fi ═══════════► │  packets → TUN ────────┼─► Internet
│                    tresse    │ ═══ tethered phone ══► │                tresse  │ │
│                    session   │                        │                session ┘ │
└──────────────────────────────┘                        └──────────────────────────┘
```

- **One session, many paths.** Every link is a path of one session. A
  sans-I/O core measures each path (delay, loss, rate) and schedules each
  packet by its class: control and real-time packets duplicated on the two
  best uncorrelated paths, bulk spread by flowlets, a single flow striped
  over every path with a reorder buffer at the other end.
- **Fast rerouting.** A path is suspected after about three feedback
  intervals of silence; what was in flight on it is sent again on a path
  still in service (reinjection). Rerouting takes under 50 ms.
- **TCP replaced on the unstable segment.** Application TCP is terminated
  on the device (TPROXY on Linux, a user-space stack on iOS) and carried in
  `tresse` streams, built for links that fail; the PoP opens the real TCP
  connection towards the server.
- **UDP and interactive flows.** UDP (calls, video, games, QUIC) is relayed
  as unreliable datagrams; flows found interactive — by marking, port or
  behaviour, whatever their protocol — are protected by a sliding-window
  forward error correction code whose rate follows the loss.
- **Cryptography off the data path.** Payloads are opaque to the
  transport: a replaceable module seals them (WireGuard's, embedded, or
  none for tests). Headers are authenticated before any state changes.
- **Embeddable core.** `tresse-proto` and `tresse-core` are `no_std`,
  allocate nothing, use no floating point and have no panicking path: the
  same core can run in an app extension, a router or a kernel.
- **Fast on Linux.** TUN and UDP segmentation offloads, batched system
  calls, and a PoP sharded per core with the kernel steering each session's
  datagrams to its core.

## Crates

| Crate | Role |
|---|---|
| `tresse-proto` | Wire format: header, control frames. `no_std`, no I/O |
| `tresse-core` | Paths, sessions, scheduling, rerouting, rate control. `no_std`, no I/O |
| `tresse-adapt` | Classification, flow labels, forward error correction. `no_std`, no I/O |
| `tresse-crypto` | Crypto modules and session establishment (Noise IK) |
| `tresse-stream` | Reliable multiplexed streams over a session |
| `tresse-relay` | The relay engine without I/O: session, crypto, classifier, relayed datagrams and their FEC; tested in simulated time (ADR 0020) |
| `tresse-sim` | Relay engines on seeded links in simulated time: quality tests that replay to the packet |
| `tresse-io` | Sockets bound to interfaces, TUN, the event loop driving the relay engine |
| `tresse-proxy` | Split TCP proxy and UDP relay |
| `tresse-usertcp` | User-space TCP termination (smoltcp), for platforms without TPROXY |
| `tresse-ffi` | C interface to the client tunnel, for the iOS and Android shells (ADR 0022) |
| `tresse-client` | Linux client daemon and `tresse-ctl` |
| `tresse-pop` | PoP daemon |
| `tresse-bench` | Test bench: scenarios, probes, micro-benchmarks |

Everything is Rust. Swift and Kotlin are used only where iOS or Android
leave no choice (the tunnel entry point, a few platform APIs, thin UI).

## Measured

On one 4-vCPU machine, client and PoP in network namespaces joined by two
virtual links, WireGuard encryption (`tests/e2e/netns.sh`):

| | Before offloads | Now |
|---|---|---|
| TCP through the tunnel, both links | 0.81 Gbit/s | 3.2 Gbit/s |
| CPU per Gbit carried, client / PoP | 0.87 s / 1.60 s | 0.25 s / 0.31 s |

Other results, each with its method and its misses, are in
[docs/reports](docs/reports): rerouting (`gate-a.md`, `gate-b.md`),
aggregation of one TCP flow and of one UDP flow (`tcp-proxy.md`,
`udp-stripe.md`), error correction of calls (`interactive-fec.md`),
offloads (`offloads.md`).

## Build and test

Rust 1.97 (pinned in `rust-toolchain.toml`).

```sh
cargo build --release
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo deny check
```

End-to-end tests run as root in network namespaces (Linux):

```sh
sudo tests/e2e/netns.sh target/release wireguard   # tunnel, link cut, throughput
sudo tests/e2e/proxy.sh target/release wireguard   # split TCP proxy
sudo tests/e2e/probes.sh target/release wireguard tproxy  # ping, traceroute, UDP, IPv6
sudo tests/e2e/apps.sh target/release wireguard tproxy    # DNS, HTTP(S), RTP call, QUIC, sizes
scripts/wireshark-check.sh                                # a simulated capture read by tshark
tresse-ctl metrics                                        # per-path figures, Prometheus text format
```

## Running it

```sh
tresse-pop keygen        # on the server, and tresse-client keygen on the device
tresse-pop run -c pop.toml
tresse-client run -c client.toml
tresse-ctl -s /run/tresse.sock status
```

```toml
# pop.toml
listen = "0.0.0.0:51820"
private_key = "…"
crypto = "wireguard"
[tun]
name = "tresse0"
address = "10.77.0.1"
prefix = 24
[[device]]
name = "laptop"
public_key = "…"
address = "10.77.0.2"
```

```toml
# client.toml
private_key = "…"
pop_public_key = "…"
crypto = "wireguard"
control = "/run/tresse.sock"
routes = ["0.0.0.0/0"]
[tun]
name = "tresse0"
address = "10.77.0.2"
prefix = 24
[[path]]
id = 0
interface = "wlan0"
pop = "203.0.113.10:51820"
[[path]]
id = 1
interface = "wwan0"
pop = "203.0.113.10:51820"
```

On macOS the same daemon runs (`sudo tresse-client run -c client.toml`): utun
for the tunnel, paths bound by interface index, routes through `/sbin/route`.
With no `[[path]]` and a top-level `pop`, the Mac pools its uplinks by itself:
physical interfaces with a default route of their own, as they appear (Wi-Fi,
Ethernet, a phone tethered over USB-C); `tresse-ctl paths|enable|disable`.
`[proxy]` needs Linux.

macOS app: `scripts/build-macos-pkg.sh` builds `Tresse-<version>.pkg` (the daemon,
a launchd job and the menu bar app, `apps/macos`). The packet tunnel variant
(`TresseTunnelApp`, same Rust library as iOS) needs a paid Apple developer
team; see `apps/macos/project.yml`. A PoP on GCP: `scripts/deploy-gcp-pop.sh`.

A PoP on a Mac that stays home: `scripts/build-macos-pop-pkg.sh` builds
`Tresse-PoP-<version>.pkg` (`tresse-pop`, a launcher that sets up forwarding
and NAT with `pf`, and a launchd job). Write `/usr/local/etc/tresse/pop.toml`
from `pop.toml.example`, forward UDP 51820 from the router, then
`sudo launchctl bootstrap system /Library/LaunchDaemons/dev.tresse.pop.plist`.
Use a PoP with dedicated cores in the cloud (GCP `e2-highcpu-2`, not a
shared-core `e2-micro`: 5 MB/s against 50 MB/s measured). The tunnel MTU
is 1340: at 1380 each full packet is cut in two datagrams.

NAT at the PoP is the host's: `scripts/pop-nat.sh`. Capture of TCP and UDP
for the proxy and relay: `scripts/client-tproxy.sh`.

## Literature

The network core takes its mechanisms from published work rather than
inventing them. What each source gave, and where it lives
(`docs/adr/0021-stripe-window.md`,
`docs/research/stripe-window-literature.md`):

| Source | Idea taken | Where |
|---|---|---|
| BBRv3, draft-ietf-ccwg-bbr-07 (Cardwell et al.) | Model the path by delivery rate and minimum RTT; startup gain; pacing first, window second; **app-limited samples never lower the bandwidth estimate**; restart from idle at the known rate. Per path: only the paths that refused a payload are link-limited (ADR 0024) | `tresse-core::path`, `session` |
| SCReAMv2, draft-ietf-ccwg-rfc8298bis-screamv2 (Johansson, Ericsson) | Queue delay as the congestion signal; loss counted as congestion only when the queue is also high. Its window law is not used: it drives an elastic encoder, a relay can only queue or drop | `tresse-core::path` (delay judgement) |
| RFC 3550 (RTP) | Interarrival jitter estimator, behind the adaptive delay threshold | `tresse-core::path` |
| CoDel, RFC 8289 (Nichols, Jacobson) | Judge a queue by its minimum sojourn time over an interval, not its length; drop spacing by `interval/sqrt(count)` | `tresse-relay::fq_codel` |
| FQ-CoDel, RFC 8290 (Høiland-Jørgensen et al.) | Per-flow queues, deficit round robin, priority to sparse flows, overflow drops from the fattest flow | `tresse-relay::fq_codel` |
| ECF, Lim, Nahum, Towsley, Gibbens, CoNEXT 2017 | With a backlog, skip the slow path when waiting for the fast one finishes sooner; hysteresis β = 1/4, margin from RTT variance. The wait is bounded by the age of the oldest queued payload: a stream that exceeds the fast path is not a backlog that ends (ADR 0026) | `tresse-core::session` (`ecf`) |
| BLEST, Ferlin, Alay, Mehani, Boreli, IFIP Networking 2016 | Estimate head-of-line blocking before using a slow path. Read, not implemented: its correction factor needs a receiver signal tresse does not carry; ECF makes the same choice from sender state | ADR 0021 |
| RFC 7661 (Fairhurst et al.) | Keep a validated window through application-limited periods | `tresse-core::path` |
| LEDBAT, RFC 6817 (Shalunov et al.), and LEDBAT++ (draft-irtf-iccrg-ledbat-plus-plus) | A delay floor with a bounded memory, because clocks drift and routes change (base delay history) | `tresse-core::path` (ADR 0023) |
| Copa (Arun, Balakrishnan, NSDI 2018) | A 10 s window for the delay floor (its minimum RTT window). Its rate law is not used | `tresse-core::path` (ADR 0023) |
| NTP, RFC 5905 (Mills et al.), and Moon, Skelly, Towsley, "Estimation and removal of clock skew from network delay measurements" (INFOCOM 1999) | The peer's clock offset and skew from the four timestamps the packets already carry; the shortest round trip of each period (clock filter). Measured, not corrected | `tresse-core::clock` (ADR 0029) |
| Sprout (Winstein et al., NSDI 2013) | Read for its forecast of deliverable bytes; not implemented | research sheet |
| cake-autorate | Rate tracking on variable links (LTE, Starlink) from delay deltas; reference for the satellite scenario to come | research sheet |
| Tanveer et al. 2023, Mohan et al. WWW 2024 | Starlink reconfigures every 15 s: delay steps that are not congestion | research sheet |
| Sliding-window random linear codes (RLNC; cf. RFC 8681) | Sliding-window random linear repair at an adaptive rate for interactive flows | `tresse-relay::fec` |
| DPLPMTUD, RFC 8899 (Fairhurst et al.), and RFC 9000 section 14 | Each path's datagram size searched with padded probes that are not counted as traffic, a base every path carries, black-hole detection, a periodic raise; no reliance on ICMP | `tresse-core::pmtu` (ADR 0032) |
| RFC 9000 / RFC 9002 (QUIC), Multipath QUIC drafts | Path validation by challenge, 3× anti-amplification limit, per-path loss detection and packet number spaces | `tresse-core::path` |

## Documents

- [BRIEF.md](BRIEF.md): the specification — the promise, principles,
  targets.
- [ROADMAP.md](ROADMAP.md): the sequence of pull requests.
- [docs/adr](docs/adr): one record per architecture decision.
- [docs/reports](docs/reports): one report per measurement.
- [CLAUDE.md](CLAUDE.md): working rules for contributors.

## License

MIT or Apache-2.0, at your option.
