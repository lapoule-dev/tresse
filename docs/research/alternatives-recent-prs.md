# Alternatives to the algorithms of PRs 9 to 12 (and 10b in progress)

Date: 2026-12-14. Literature review, no experiment. It covers the mechanisms
introduced by `feat/bench`, `feat/rate-control`, `feat/usb-pooling`,
`feat/profiling` and the work-in-progress `feat/striping`. For each one: what tresse
does now, what the research and the industry propose instead, and a
recommendation.

Caveats:

- Sources were read through search excerpts and abstracts, not always in
  full. Figures quoted are the authors' own claims. Items marked
  *(unverified)* need a check against the primary source before an ADR
  cites them.
- Most papers evaluate end-to-end transports. tresse relays an inner
  transport it does not control (until the TCP proxy lands), which changes
  how much of each result applies.

## Summary

| Mechanism (PR) | tresse today | Main alternatives | Recommendation |
|---|---|---|---|
| Per-path bulk window (9b, ADR 0007) | BBR-like model without phases: `cwnd = 2 × max delivery rate (2 s) × (min RTT (10 s) + 20 ms)`, start-up gain 4 | BBRv3; delay-based (Copa, Sprout, Verus, Reminis); utility-based (PCC Vivace); learned (Orca, Sage, Astraea); explicit (ECN, L4S, ABC) | Keep the model, shorten and harden the estimators for cellular; add ECN marking before any further tuning; evaluate on real cellular traces |
| Feedback to the inner TCP (9b) | Tail drop at ingress when the window is full | AQM over a small driver queue (CoDel / COBALT), ECN CE marking; terminate TCP (PEP) | ECN + sojourn-time AQM now (10c); the TCP proxy is the structural answer |
| Loss detection (9b) | 3-packet threshold and 9/8 smoothed RTT (QUIC) | RACK-TLP adaptive reordering window | Make the reordering window adaptive, driven by detected spurious losses |
| Path suspicion (PR 3, still central) | Silence and one-way delay shift thresholds | Trajectory-based handover prediction (Polycorn) | Keep it; record position with the per-path log to enable prediction later (BRIEF section 13) |
| Single-flow striping (10b, WIP) | Earliest arrival over every path with room, per-lane reorder buffer | minRTT, BLEST, ECF; train-specific schedulers (Polycorn); QoE-driven reinjection (XLINK) | Gate striping on measured path stability; BLEST/ECF-style "skip the slow path" test; reinjection from the receiver's hold state |
| Interactive protection (10d, planned) | Duplication on the two best uncorrelated paths | Streaming-code FEC (Tambur); path-specific FEC (Converge); multi-carrier video striping (LoLa); media-aware multipath (MoMQ) | Duplication stays the base; add cross-path parity with a streaming code rather than block FEC |
| Anti-replay / dedup window (12) | Ring bitmap, clears only skipped words | RFC 6479 (same idea, published 2012) | Cite RFC 6479 in the code and the report |
| Socket I/O (12) | Loop reads sockets, up to 32 datagrams per wake-up | UDP GSO/GRO, TUN offload (kernel ≥ 6.2), `recvmmsg`/`sendmmsg`; `quinn-udp` | GSO/GRO first, before `mmsg` or sharding |
| Tethered phone detection (10) | Poll `/sys/class/net` every 1 s; shell out to `ip` | rtnetlink link and address notifications | Move to netlink when the client becomes a product; fine for the harness |

## 1. Per-path rate control (PR 9b, ADR 0007)

### What tresse does

A window per path for bulk only, from the peer-reported delivery rate (max
over 2 s) and the min RTT (over 10 s), gain 2 in steady state, 4 during
start-up, start-up ended by a 25 % growth plateau over three rounds or loss
above 2 %. Interactive traffic is counted in flight but never blocked.

### BBR itself

- BBRv3 is specified in `draft-ietf-ccwg-bbr`, at revision -07 (November
  2026), intended status Experimental. As of -05 it had not entered IESG
  review. Several QUIC stacks are implementing it.
- Known weaknesses that matter for tresse:
  - **Max-filter overestimation.** With deep buffers, the delivery-rate
    max filter can overestimate the bottleneck by more than 3×, because
    buffers absorb bursts; the proposed fix discounts outliers in the
    filter window.
  - **Slow tracking of fast capacity changes.** BBR-S replaces the max
    filter by an adaptive Kalman-style estimator modelling step changes,
    and reports 40 % lower RTT for more than 90 % of BBR's throughput in
    ns-3 on real traces.
  - **BBRv2 under burst loss on cellular** has been reported to do much
    worse than BBRv1 on replayed cellular traces; the 2 % loss exit of
    tresse's start-up borrows exactly that BBRv2 rule.

For tresse, a 2 s max filter and a 10 s min-RTT window are long next to
cellular capacity changes of a factor 10 in a few hundred milliseconds. The
window will over-admit right after a capacity drop, which on a cell with a
deep buffer means seconds of queueing for bulk.

### Delay-based and cellular-specific schemes

- **Sprout** (NSDI 2013): stochastic forecast of the link's delivery over
  the next ~100 ms, sends only what will very likely be delivered. Pantheon
  reports it does well on the US network it was designed on, less well in
  India or Colombia.
- **Verus**: learns a delay/window profile on the fly for cellular links.
- **Copa** (NSDI 2018): target rate inversely proportional to queueing
  delay, with a TCP-competitive mode. Later work shows the mode switch
  misclassifies constant-bit-rate cross-traffic; Copa+ (IEEE TNET 2023)
  reports 14.6 % lower queueing delay and 2.4 % more throughput than Sprout
  on emulated cellular links.
- **Reminis** (IFIP Networking 2025): heuristic delay-target scheme for
  5G, 2.2× lower p95 delay than BBRv2 at the same utilisation; reports
  that Orca still queues significantly.

### Utility-based and learned schemes

- **PCC Allegro / Vivace** (NSDI 2015 / 2018): online gradient ascent on a
  utility of throughput, delay gradient and loss; robust to random loss.
- **Orca** (SIGCOMM 2020): RL agent tuning Cubic's window every ~20 ms.
- **Sage** (SIGCOMM 2023): learns offline from traces of existing schemes.
- A 2025 experimental study of Orca, Sage, Astraea and Vivace finds Sage
  unstable outside its training range (oscillating rate, slow
  convergence), and argues reproducible comparison of learned schemes is
  hard. A 2026 Stanford course report finds none of the learned schemes
  best both in and out of distribution.

Reading: learned congestion control is a legitimate research topic for
tresse (BRIEF section 14), but only as a tuner of a classical controller
(Orca-style), trained on real cellular traces and judged on unseen ones.

### Explicit signals

- **L4S** (RFC 9330–9332): fine-grained ECN with a low-latency queue.
  T-Mobile announced network-level support in 2025; Ericsson positions it
  for 5G SA; 3GPP intends to standardise L4S in the RAN. L4Span (CoNEXT
  2025) marks ECN from a 5G RAN by estimating each user's queueing delay.
  An individual draft on L4S in mobile devices (July 2026) notes that DSCP
  is often bleached at carrier interconnects and that ECN is the most
  reliable classifier on mobile networks. TCP Prague has weaker
  fairness and throughput in partial deployment.
- **ABC** (NSDI 2020): routers mark "accelerate" or "brake" on wireless
  links; evaluated on Verizon, AT&T and T-Mobile LTE traces.

Implications for tresse:

1. ECN from the outer path (CE marks on tresse's UDP datagrams) is a
   usable congestion signal where the carrier supports it, and costs
   nothing where it does not. Read it in the per-path controller.
2. Do not rely on DSCP surviving across the carrier: classification must
   stay inside the tunnel (already the case with `tresse-adapt`).

### Recommendation

- Keep the BBR-shaped model: it fits the `no_std`, integer-only core.
- Shorten the bandwidth window on paths flagged as cellular (for example
  0.5–1 s) and add a fast-down path: when the delivery rate falls sharply
  over two feedback intervals, cut the estimate without waiting for the max
  filter to expire. Compare a Kalman-style estimator (BBR-S) in the
  simulator.
- Stop tuning against `netem`. Collect real cellular traces (Mahimahi
  format, Paris–Bordeaux trip) and replay them; the bench already supports
  trace replay.
- Write down which of the BRIEF numeric targets the controller is judged
  on (bulk ≥ 90 % of the sum of paths stationary; > best single path in
  mobility; no p99 regression for interactive traffic).

## 2. Relaying an inner TCP: drop, mark or terminate

### What tresse does

A bulk packet that fits no window is dropped at ingress (tail drop, queue
of one window). The inner TCP reads the drop as congestion.

### What the research says

- **Nested congestion control in multipath tunnels.** Pieska et al. (Future
  Internet, 2024) model end-to-end TCP carried in a multipath tunnel with
  one controller per path in the proxy (the 3GPP ATSSS setting), and find
  BBRv2 the best tunnel controller; the effect of nesting depends on the
  scheduler.
- **Connection splitting.** Yuan, Rossman and Winstein (USENIX ATC 2025)
  find that BBRv1 gains little from a PEP, while BBRv2/v3 and Cubic, which
  behave more like loss-based schemes, do gain; they conclude PEPs stay
  relevant. Earlier work reports BBR reaching high bottleneck utilisation
  only with a PEP.
- **AQM instead of tail drop.** CAKE combines COBALT (CoDel + BLUE), a
  deficit-mode shaper without the token-bucket burst, and flow isolation
  (DRR++), and marks ECN when possible. A sojourn-time AQM drops or marks
  early, before the queue is a full window.

### Recommendation

- 10c (ECN + pacing) is the right next step and is supported by the
  literature: mark CE on ECN-capable inner packets when the path queue's
  sojourn time exceeds a target, drop only beyond the window.
- A small driver-side queue with a CoDel-like sojourn rule is a better
  signal than tail drop at a full window; it stays outside the `no_std`
  core.
- The TCP proxy (planned) is the structural fix: once tresse is the
  sender, its controller drives the rate directly, and the ATC 2025 result
  says splitting still pays with modern controllers.

## 3. Loss detection and reordering

### What tresse does

A packet is lost when three later packets are acknowledged **and** it is
older than 9/8 of the smoothed RTT (RFC 9002's time threshold). This fixed
the 20–28 % false losses under `netem` jitter.

### Alternative

- **RACK-TLP** (RFC 8985) uses time only, with a reordering window that
  starts at a fraction of min RTT (min RTT / 4) and grows each round in
  which a spurious retransmission is detected (DSACK in TCP), up to SRTT;
  the window is zero until reordering is seen *(details from draft-stage
  text, unverified against the final RFC)*.

### Recommendation

Make the reordering window adaptive per path: start small, widen it when a
packet declared lost is later acknowledged (the `PATH_STATUS` ack ranges
already show this), shrink it slowly. Striping (10b) will create far more
reordering across paths than `netem` jitter does, so a fixed 9/8 rule will
be tested much harder there.

## 4. Path suspicion and outage anticipation

### What tresse does

A path is suspect after a silence of several expected inter-arrival
intervals, or when one-way delay rises above max(fixed shift, 4 × delay
variation).

### What the research says

- **Polycorn** (NSDI 2023), on Chinese high-speed rail: 1.79 TB of
  GPS-labelled TCP/LTE traces over 28 800 km; handover failures, which
  disconnect for several seconds, can be predicted from the train's
  trajectory. Its composable schedulers beat state-of-the-art multipath
  schedulers by up to 242 % in goodput.
- **MPTCP on high-speed rail** (Li et al., SIGCOMM 2018): MPTCP is more
  robust than TCP but often less efficient than TCP on the better path,
  because subflow set-up, congestion control and scheduling adapt poorly
  to frequent handovers.

### Recommendation

The reactive design is right for the MVP. The per-path log with position
(BRIEF 1a) is the dataset Polycorn shows is worth having; make sure its
format allows replay as a trace and supervised learning later.

## 5. Single-flow striping (10b, work in progress)

### What the branch does

Bulk is scheduled per packet on the path with the earliest arrival among
those with room; the receiver keeps a reorder buffer per lane, releases a
gap when every path has delivered something sent later, on a hold bounded
by the delay skew, or when full. Lost packets are left to the inner
transport.

### Alternatives

- **Schedulers for heterogeneous paths.** minRTT is MPTCP's default;
  **BLEST** (IFIP Networking 2016) skips a slow subflow when using it would
  cause head-of-line blocking at the receiver; **ECF** (CoNEXT 2017) also
  considers how much data is left and waits for the fast path when that
  finishes sooner. Comparative studies keep finding that the scheduler's
  effect depends on receive-buffer size and heterogeneity (a 2025 arXiv
  study evaluates scheduler × congestion-control combinations).
- **Multipath QUIC** is now RFC 10069 (November 2026, Standards Track)
  *(publication date unverified)*. It uses per-path packet number spaces
  and per-path loss recovery and congestion control, and explicitly leaves
  scheduling to the implementation.
- **XLINK** (Alibaba, SIGCOMM 2021): multipath QUIC for video; the client
  reports playback-buffer state and the server re-injects unacknowledged
  packets on another path only when head-of-line blocking would hurt
  playback. Over 3 million plays: 19–50 % better p99 chunk completion,
  23–67 % less rebuffering, for 2.1 % redundant traffic.

### Recommendation

- Keep earliest-arrival scheduling, but add a BLEST-style check: do not
  put a packet on a slow path if its predicted arrival exceeds what the
  receiver can hold.
- Gate striping on measured stability (BRIEF 1a) and on the never-worse
  rule: fall back to pinning when striped goodput is below the best single
  path.
- Reinjection belongs next to the reorder buffer: when a lane holds a gap
  past a threshold, the sender re-sends the missing packet on the fastest
  path (XLINK's lesson: only when the hold would hurt, which keeps
  redundancy near 2 %).

## 6. Protection of interactive traffic (10d, planned)

### What tresse does

Duplicates interactive traffic on the two best uncorrelated paths, first
copy wins.

### Alternatives

- **Tambur** (NSDI 2023, CMU and Microsoft): streaming codes for
  videoconferencing that handle variable-size frames; on Microsoft Teams
  traces, 26 % fewer frame decoding failures and 35 % less redundancy
  bandwidth than block-code FEC; open-source library.
- **Converge** (SIGCOMM 2023): multipath WebRTC with a video-aware
  scheduler, receiver QoE feedback and path-specific FEC; reports that a
  naive multipath WebRTC can do worse than single-path WebRTC, and 1.2×
  throughput, 20 % lower latency over WebRTC with its design.
- **LoLa** (arXiv 2023): stripes conferencing video over several cellular
  carriers from continuous link-quality estimates; trace-driven results on
  four operators. Preprint.
- **Media over Multipath QUIC** (TU Delft thesis, 2026; arXiv 2608.10741):
  argues transport-only multipath scheduling is not enough for real-time
  media; reports a 63–71 % cut in p99.9 frame completion time against the
  best single path, sending about 8–11 % on a metered backup path (figures
  differ between versions).

### Recommendation

- Duplication stays the base for audio and small packets: it is the only
  zero-delay protection.
- For video, cross-path parity with a streaming code (Tambur-like) gives
  more protection per byte than a third copy, and lets video use the
  summed capacity as the plan for 10d requires.
- Without application knowledge (tresse sees packets, not frames), the
  gains of Converge and MoMQ are only partly reachable. Detecting frame
  boundaries from RTP headers in `tresse-adapt` is a cheap step towards
  them.

## 7. Anti-replay and deduplication window (PR 12)

The ring bitmap that clears only the skipped words is the algorithm of
**RFC 6479** (IPsec anti-replay without bit shifting, 2012): the window is
split into blocks, a block is cleared when the sequence number enters it,
and updates happen 1/N as often as with shifting. Nothing to change; cite
it in `dedup.rs` and in the profiling report.

## 8. Socket and TUN I/O (PR 12)

### What tresse does

The event loop reads its own sockets, up to 32 datagrams or device packets
per wake-up, one timer. Remaining cost is per system call.

### Alternatives

- **UDP GSO/GRO.** Mozilla's measurements for Firefox's QUIC stack:
  segmentation offload beats `sendmmsg`/`recvmmsg` on Linux and Android;
  GRO reads often return two or more packets.
- **wireguard-go (Tailscale)**: UDP GSO/GRO on the sockets plus TUN offload
  (virtio extensions in the TUN driver from kernel 6.2) took wireguard-go
  to about 10 Gbit/s on bare-metal Linux, above in-kernel WireGuard on that
  hardware; UDP throughput ×4.
- **`quinn-udp`** (Rust): implements GSO, GRO and `recvmmsg` with runtime
  detection of support; a candidate dependency rather than writing this
  again.

### Recommendation

GSO/GRO on the UDP sockets and TUN offload before `mmsg` and before PoP
sharding. On a small GCP VM the gain per vCPU is what matters, and this is
where the published gains are.

## 9. Detection of tethered phones (PR 10)

Polling `/sys/class/net` every second and shelling out to `ip` works for
the harness, and DHCP dominates the delay. For the Linux client as a
product, rtnetlink notifications (link and address groups) remove the
polling and the subprocess, and react in milliseconds (standard Linux
practice; no specific source consulted). The ADR 0008 default "unknown
carrier = uncorrelated" deserves a second look: for duplication, "unknown"
should be treated as possibly correlated.

## Proposed research sheets

In priority order, each as its own sheet in this folder:

1. Real cellular traces: capture and replay format, first Paris–Bordeaux
   set.
2. Rate estimator on cellular traces: current max filter vs short window
   with fast-down vs Kalman-style (BBR-S), in the simulator.
3. ECN marking at the path queue vs tail drop, ECN and non-ECN inner TCP.
4. Adaptive reordering window (RACK-style) under striping.
5. Streaming-code parity across paths for video, against triple
   duplication, at equal overhead.
6. Learned tuning of the controller (Orca-style), trained and tested on
   disjoint trace sets: research only, after the MVP.

## Sources

- BBRv3 draft: [draft-ietf-ccwg-bbr-07](https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html), [datatracker](https://datatracker.ietf.org/doc/draft-ietf-ccwg-bbr/), [IETF 123 ccwg minutes](https://datatracker.ietf.org/doc/minutes-123-ccwg/)
- BBR on fast-varying links: [BBR-S](https://vbn.aau.dk/ws/files/434877576/BBR_S_A_Low_Latency_BBR_Modification_for_Fast_Varying_Connections.pdf), [max-filter overestimation](https://par.nsf.gov/servlets/purl/10286811), [BBRv2 under burst loss](https://par.nsf.gov/servlets/purl/10555455)
- Learned congestion control: [Mazilu et al. 2025](https://arxiv.org/abs/2510.25105), [Reminis, IFIP Networking 2025](https://dl.ifip.org/db/conf/networking/networking2025/1571120511.pdf), [Sage](https://cs538.github.io/readings/yen23.pdf), [Jury, EuroSys 2025](https://cse.hkust.edu.hk/~kaichen/papers/jury-eurosys25.pdf), [Stanford CS244C report](https://www.scs.stanford.edu/26wi-cs244c/proj/learned_cc.pdf)
- Delay-based: [Copa](https://www.usenix.org/conference/nsdi18/presentation/arun), [elasticity detection](https://arxiv.org/pdf/1802.08730), [Copa+](https://unpaywall.org/10.1109%2FTNET.2023.3278677), [Pantheon FAQ](https://pantheon.stanford.edu/faq)
- Explicit signals: [ABC](https://arxiv.org/pdf/1905.03429), [mobile L4S draft](https://datatracker.ietf.org/doc/draft-sporeba-tsvwg-mobile-l4s/), [L4Span](https://arxiv.org/html/2510.02682v1), [Ericsson L4S brief](https://www.ericsson.com/49be30/assets/local/differentiated-connectivity/doc/l4s-solution-brief.pdf), [L4S overview](https://en.wikipedia.org/wiki/L4S)
- Tunnels and PEPs: [Pieska et al. 2024](https://mdpi.com/1999-5903/16/7/233), [Yuan, Rossman, Winstein, ATC 2025](https://www.usenix.org/conference/atc25/presentation/yuan)
- AQM: [tc-cake(8)](https://man.archlinux.org/man/tc-cake.8.en), [CAKE paper](https://arxiv.org/pdf/1804.07617.pdf)
- Loss detection: [RFC 8985 RACK-TLP](https://www.rfc-editor.org/rfc/rfc8985.html)
- Multipath: [RFC 10069 Multipath QUIC](https://www.rfc-editor.org/rfc/rfc10069.html), [draft-ietf-quic-multipath](https://datatracker.ietf.org/doc/draft-ietf-quic-multipath), [BLEST](https://dl.ifip.org/db/conf/networking/networking2016/1570234725.pdf), [MPTCP scheduler × CC study 2025](https://arxiv.org/abs/2511.14550), [MPTCP survey](https://arxiv.org/pdf/2309.09372), [XLINK](https://conferences.sigcomm.org/sigcomm/2021/files/papers/3452296.3472893.pdf), [XLINK summary](https://blog.apnic.net/2021/12/08/efficient-multipath-transport-with-quic-video-services/)
- High-speed rail: [Li et al., SIGCOMM 2018](https://www.cs.purdue.edu/homes/chunyi/pubs/sigcomm18-li.pdf), [Polycorn, NSDI 2023](https://www.usenix.org/conference/nsdi23/presentation/ni)
- Real-time video: [Tambur](https://www.usenix.org/conference/nsdi23/presentation/rudow), [Tambur code](https://github.com/Thesys-lab/tambur), [Converge](https://api.crossref.org/works/10.1145%2F3603269.3604822), [LoLa](https://arxiv.org/abs/2312.12642), [Media over Multipath QUIC](https://arxiv.org/pdf/2608.10741), [MoMQ thesis](https://repository.tudelft.nl/record/uuid:d6d7b324-862d-441d-b4ef-ffe40ebe2b2b)
- Anti-replay: [RFC 6479](https://www.rfc-editor.org/rfc/rfc6479.html)
- I/O: [Tailscale, UDP throughput](https://tailscale.com/blog/quic-udp-throughput), [Tailscale, more throughput](https://tailscale.com/blog/more-throughput), [Mozilla fast UDP talk 2025](https://www.ce.cit.tum.de/fileadmin/w00cgn/cm/mir-2025/talks/2025-inden-talk-fast-udp.pdf), [quinn-udp](https://docs.rs/quinn-udp/latest/src/quinn_udp/unix.rs.html)
