# Per-path windows for a drop-only striped relay: literature

Date: 2026-12-15. Sources read for ADR 0021. BBRv3 (draft-ietf-ccwg-bbr-07) and SCReAMv2 (draft-ietf-ccwg-rfc8298bis-screamv2-01, EricssonResearch/scream) were read alongside (BBRv3 up to §5.5, SCReAMv2 and its reference code in full); ADR 0021 says what was taken from them.

Scope: problems (a) bottleneck queues fill without a per-path window, so the path is judged degraded;
(b) a window derived from delivered rate collapses when the flow is app-limited, which breaks failover.
For each source: the exact rule, its constants, and whether it assumes an elastic (backlogged, window-obeying) source.

## Access notes (read first)

| Source | Primary text read? | What was read |
|---|---|---|
| ECF (CoNEXT 2017) | Yes | Full paper (CoNEXT '17 version, pp. 147-159) via the IBM copy linked from the DAIS-ITA page; also the authors' Linux code `net/mptcp/mptcp_ecf.c` (multipath-tcp/mptcp, v0.96). |
| BLEST (IFIP Networking 2016) | **No** | dl.ifip.org answers with a Cloudflare challenge (HTTP 403); no other copy found. I used the BLEST Linux module `net/mptcp/mptcp_blest.c` instead (design credited to Ferlin, Alay, Mehani, Boreli; written by Ferlin). Constants below come from that code. The paper's equations may differ in notation. |
| RFC 8289, RFC 8290, RFC 7661 | Yes | rfc-editor.org plain text. |
| Copa (NSDI 2018) | Yes | USENIX PDF. |
| Sprout (NSDI 2013) | Yes | USENIX PDF. |
| cake-autorate | Yes | `master` branch: `cake-autorate.sh`, `defaults.sh`, `README.md`, `CHANGELOG.md` (v3.6.0, 2026-12-13). |
| MPQUIC (CoNEXT 2017) | **No** | inl.info.ucl.ac.be reset every connection. I read only the authors' CoNEXT slides and draft-deconinck-multipath-quic-00. Scheduler details below are partial. |
| Starlink 15 s | Yes | Tanveer et al., arXiv 2307.00402; Mohan et al., WWW '24, arXiv 2310.09242. |

---

## 1. ECF: Lim, Nahum, Towsley, Gibbens, CoNEXT 2017

**Rule (§4, Algorithm 1).** The fastest subflow x_f is the one with the smallest RTT. If x_f has CWND space, send on x_f. Otherwise take x_s from the default scheduler and compute:
- `n = 1 + k / CWND_f`. Here k is the number of packets in the connection-level send buffer that are not yet assigned to a subflow.
- `δ = max(σ_f, σ_s)`, where σ is the RTT variation.
- If `n · RTT_f < (1 + waiting·β) · (RTT_s + δ)`:
  - if `(k / CWND_s) · RTT_s ≥ 2·RTT_f + δ`, set `waiting = 1` and **send nothing** (wait for x_f);
  - otherwise send on x_s.
- Otherwise set `waiting = 0` and send on x_s.
- β is a hysteresis term, **β = 0.25** (§5.1: "other values ... similar results"). In the code it is `mptcp_ecf_r_beta = 4`.
- The code (`mptcp_ecf.c`) uses `srtt` for RTT and `rttvar` for σ. It sets `x_f = max(unassigned_bytes, cwnd_f·mss)`, which means "at least one full window on the fast path".

**Bearing on (a).** ECF's availability test is purely "CWND has space". The CWND is the per-path window, and ECF adds nothing to bound the bottleneck queue. The per-path inflight cap is assumed to come from TCP congestion control.

**Bearing on (b).** §3.2: when a subflow idles longer than the RTO, "the congestion controller resets the CWND to the initial window value and restarts from the slow-start phase" (RFC 2861-style restart). The fast subflow is then under-used on the next burst. Disabling the reset gave higher throughput, but the authors keep it "to ensure correct detection of the amount of congestion" (§3.2). ECF compensates in the scheduler (wait for the fast path) rather than in the window.

**Source assumption.** Elastic and window-controlled. k is a send-buffer backlog, and "waiting" means holding data in the sender's buffer. The workloads are DASH and wget (ON-OFF but backlogged within a chunk).

## 2. BLEST: Ferlin, Alay, Mehani, Boreli, IFIP Networking 2016 (paper not read; code read)

**Rule (from `mptcp_blest.c`).** It applies only when the default (min-RTT) scheduler would pick a slower subflow s while the fastest subflow f is full:
- Slow linger time: `t_s = max(srtt_s, min_srtt_s + (max_srtt_s − min_srtt_s)·inflight_s/cwnd_s)`, or `max_srtt_s` if `inflight_s ≥ cwnd_s`. The idea is that RTT is assumed to grow linearly with occupancy.
- Bytes f will send during t_s: with `r = t_s/avg_rtt_f + 1`,
  - in congestion avoidance: `packets = (max(cwnd_f, ssthresh_f+1) + (r−1)/2) · r`;
  - in slow start: `cwnd_f·(2^r − 1)`, with r capped at 16.
  - `fast_bytes = packets · MSS · λ`.
- Skip s, and send nothing, if `fast_bytes > snd_wnd_meta − (skb_len + inflight_bytes_s)`. This is the "HoL blocking of the receive/send window" test.
- λ adaptation, at most once per min-RTT of s: `λ += 0.04` if the meta socket has a retransmission pending, else `λ −= 0.01`. It is clamped to **[1.0, 1.3]** and initialised at **1.2**.

**Bearing on (a) and (b).** Like ECF, BLEST relies on each subflow's cwnd for the per-path cap. Its signal is the shared connection window (`snd_wnd`), not path queues.

**Source assumption.** Elastic, with a shared flow-control window (MPTCP meta window). It has no meaning for a drop-only tunnel without receiver window.

## 3. CoDel (RFC 8289) and FQ-CoDel (RFC 8290)

**Estimator (RFC 8289 §3.1).** CoDel uses the **minimum** sojourn time over a sliding window of length INTERVAL. The minimum separates the "good queue" (a burst that drains within an RTT) from the "bad queue" (a standing queue). The window "SHOULD be at least" the expected burst drain time (one RTT).

**Setpoint (§3.2, §4.3).** TARGET is 5-10% of the RTT, with the low end preferred. The default is **TARGET = 5 ms**, and it MUST allow at least one MTU in the buffer (§4).

**Interval (§4.2).** The default is **INTERVAL = 100 ms**, "slightly larger than the RTT seen by most connections". Longer-RTT paths overdrop unless INTERVAL grows. §4.3 says INTERVAL MAY be increased for link-layer burstiness, but TARGET SHOULD NOT be.

**Control law (§3.3, §5.6).**
- Enter the drop state when the minimum sojourn has stayed above TARGET for at least INTERVAL.
- The first drop is followed by drops at `next = t + INTERVAL/√count`. The √ comes from TCP throughput ∝ 1/√p.
- The initial drop spacing equals INTERVAL (§3.3).
- On re-entry within 16·INTERVAL, restart from `count = count − lastcount` (§5.5, Linux variant).
- Leave the drop state as soon as sojourn < TARGET, or when less than one MTU is queued (§4.1, non-starvation).

**FQ-CoDel (RFC 8290).**
- Packets are hashed into 1024 flow queues by default (§5.2.5), served by DRR with **quantum = 1514 B** (§5.2.4). Sparse flows get priority (§1.3, §4).
- CoDel runs per queue with interval 100 ms and target 5 ms. Target "should be at least the transmission time of a single MTU-sized packet at the prevalent egress link speed (~15 ms for 1 Mbps)" (§5.2.2).
- At the hard limit (10240 packets in Linux), packets are dropped **from the head of the largest queue** in bytes (§5.2.3).

**Source assumption.** The control law assumes elastic TCP-like responders (√p). The estimator itself (min sojourn over a window, compared with a small target) does not assume elasticity. CoDel needs sojourn time at the queue it controls, which we do not have at the bottleneck. Our equivalent is OWD offset above the path minimum.

## 4. Copa: Arun & Balakrishnan, NSDI 2018

**Target rate (§2, Eq. 1, p. 330).** `λ_t = 1/(δ·d_q)` packets/s, where d_q is the queuing delay and 1/δ is in MTU-sized packets. **δ = 0.5** in default mode (§2.2).

**Queuing-delay estimate (Eq. 2).** `d_q = RTT_standing − RTT_min`.
- `RTT_standing` is the minimum RTT over the last **τ = srtt/2**. The minimum gives robustness to ACK compression and jitter.
- `RTT_min` is the minimum over the last **10 s**, or over the flow's life if shorter. The 10 s window handles route changes.

**Update (§2, steps 1-4, p. 331).**
- Compute `λ = cwnd/RTT_standing`. If `λ ≤ λ_t`, set `cwnd += v/(δ·cwnd)`; otherwise `cwnd −= v/(δ·cwnd)`. That is about ±v/δ packets per RTT.
- The velocity v doubles each RTT once the direction has stayed the same for 3 RTTs; it resets to 1 on a direction change.
- Pacing is at `2·cwnd/RTT_standing`.

**Consequences (§3, p. 332).**
- The equilibrium standing queue is about 1/δ packets per flow; the mean over a cycle is 1.25/δ̂.
- The median queuing delay is `1/(λδ)`. For example, at δ=0.5 the delay is 20 ms at 1.2 Mbit/s and 2 ms at 12 Mbit/s.
- The queue empties at least once every 5 RTTs. If d_q < 0.1·(RTT_max − RTT_min) is not seen within 5 RTTs, Copa switches to competitive mode (AIMD on 1/δ) (§2.2).

**Source assumption.** Elastic: Copa is the sender's congestion controller and sets cwnd. Two parts are usable without elasticity: the delay estimator (standing min over srtt/2 minus a 10 s min) and the "target standing queue = a constant number of packets" idea.

## 5. Sprout: Winstein, Sivaraman, Balakrishnan, NSDI 2013

**Model (§3.1, p. 462-463).** Packet deliveries are modelled as a Poisson process whose rate λ follows Brownian motion with **σ = 200 MTU/s per √s**. A "sticky" outage state has escape rate **λ_z = 1**. Both are fixed for all networks. λ takes **256 discrete values in [0, 1000] MTU/s** (about 11 Mbit/s) with a uniform prior.

**Inference (§3.2, p. 463).** One Bayesian update per **20 ms tick**: evolve λ, multiply by the Poisson likelihood of the bytes observed in the tick, normalise.

**Forecast (§3.3).** At each tick, compute the **5th percentile** of cumulative deliveries over the next **8 ticks** (160 ms).

**Window (§3.5, p. 464).** The sender looks **5 ticks (100 ms)** ahead in the forecast and takes the bytes expected to drain. It subtracts the current queue estimate (bytes sent minus bytes received-or-lost reported by the receiver). The remainder is "safe to send": each packet then has a 95% chance of leaving the queue within 100 ms. Between forecasts, the sender keeps decrementing its queue estimate by the forecast amount per tick and may look ahead up to 160 ms.

**Bearing on (b) (§3.2, p. 463).** An under-sending sender looks the same as an outage to the receiver. Sprout fixes this in two ways:
- each packet carries a "time-to-next" field, and the receiver skips the observation step until that timer expires;
- the sender sends heartbeats when idle.

So an app-limited period does not lower the capacity estimate.

**Source assumption.** The control output is a window that the application must respect, so Sprout assumes a window-obeying (elastic) application. The estimator does not assume that. Thanks to the time-to-next marking, it is valid for app-limited traffic.

## 6. cake-autorate (lynxthecat), v3.6.0, `defaults.sh` and `cake-autorate.sh`

**Signals.**
- OWD per reflector every **0.3 s** (`reflector_ping_interval_s`).
- `owd_delta = owd − baseline`.
- Baseline EWMA: α = **0.001 when the sample is above the baseline and 0.9 when below**. The baseline falls fast and rises very slowly.
- Baseline and delta-EWMA are updated **only when load is below `high_load_thr` in both directions**, so a self-induced queue is not absorbed into the baseline (`cake-autorate.sh` ~l.1578).

**Bufferbloat detection.**
- A sample counts as "delayed" if `owd_delta > 30 ms` (`*_owd_delta_delay_thr_ms`).
- Bufferbloat is declared when **≥ 3 of the last 6** samples are delayed.
- The thresholds are compensated by one max wire packet's serialisation time at the current rate (`compensation_us = 1000·pkt_bits/rate_kbps`), which matters below about 12 Mbit/s.

**Rate update per sample (~l.1766-1830).**
- **Bufferbloat** (outside a **300 ms** refractory period): `rate *= f`, where f slides linearly from **0.99** (average delta = 30 ms) to **0.75** (average delta ≥ 60 ms).
- **High load**, meaning achieved > **75 %** of the current shaper rate, with no bloat: `rate *= g`, where g slides from **1.04** (average delta ≤ 10 ms) to **1.00** (average delta = 30 ms). Increases happen only on fresh load samples.
- **Low or idle load** (every **1000 ms**): decay **towards `base_rate`**, by ×0.99 from above or ×1.01 from below. The rate does not move towards the achieved rate.
- Clamped to [min, max]. Defaults: dl 5/20/80 Mbit/s, ul 5/20/35 Mbit/s.

**Starlink.**
- v1 (2022-07) shrank the rate pre-emptively before satellite switches.
- v3.2.0 (2024-05) **removed** that code "given insufficient evidence that it helps" (CHANGELOG).
- Current Starlink handling is the generic loop with tuned thresholds. No 15 s schedule is built in.

**Source assumption.** None about elasticity: cake-autorate shapes and lets CAKE drop. It does assume enough load to saturate when probing up; with low load it never increases.

## 7. RFC 7661: New Congestion Window Validation (Experimental)

**pipeACK (§4.2).**
- pipeACK is the volume acknowledged per RTT.
- The pipeACK variable is at most the **maximum** sample over the **pipeACK Sampling Period = max(3·RTT, 1 s)**.
- It is not updated during fast recovery.

**Phases (§4.3).**
- Validated if `pipeACK ≥ cwnd/2` (or pipeACK is undefined).
- Non-validated if `pipeACK < cwnd/2`. The 1/2 matches slow-start doubling.

**Non-validated phase (§4.4).**
- cwnd is **preserved**: it neither grows nor shrinks.
- It may grow only if the sender is actually cwnd-limited.
- Bursts SHOULD be paced (§4.4.2).

**Congestion in the non-validated phase (§4.4.1).**
- During recovery: `cwnd = max(pipeACK, LossFlightSize)/2`.
- After recovery: `cwnd = (max(pipeACK, LossFlightSize) − R)/2`, where R is the data retransmitted, and never below 1 MSS.
- pipeACK is then reset to undefined.

**End of the non-validated period (§4.4.3).**
- The NVP SHOULD NOT exceed **5 minutes** (§4.4, rationale in §5).
- After it: `ssthresh = max(ssthresh, 3·cwnd/4)` and `cwnd = max(cwnd/2, IW)`.
- §5 notes wireless paths can vary "on the order of a few seconds", which argues for a shorter NVP there.

**Source assumption.** This RFC is built for a rate-limited (inelastic-at-times) sender. It answers exactly (b): keep the last validated window, do not grow it on unused capacity, and cut only on real congestion evidence.

## 8a. MPQUIC: De Coninck & Bonaventure, CoNEXT 2017 (paper not read)

From the slides (CoNEXT 2017, slides 34-38) and draft-deconinck-multipath-quic-00:
- The scheduler is the MPTCP default: lowest RTT among paths with cwnd space.
- A path whose RTT is not yet known gets **duplicated** packets.
- Congestion control is OLIA.
- I could not verify the paper's exact text on "potentially failed" paths after an RTO or on handover behaviour. **Unverified; do not cite.**

**Source assumption.** Elastic, the same as MPTCP.

## 8b. Starlink 15 s reconfiguration

**Tanveer et al., arXiv 2307.00402, §3.** Latency characteristics change every 15 s, at **:12, :27, :42 and :57** past each minute. This holds at all their vantage points, and consecutive windows differ significantly (Mann-Whitney, p < .05). §5: a global scheduler assigns satellites every 15 s.

**Mohan et al., WWW '24, §6.2.**
- RTT and up/down throughput are "relatively stable within each reconfiguration interval but potentially changing between intervals".
- The intervals are globally synchronised and also occur with only one satellite in view, so they are **not** caused by handover.
- Reconfigurations cause "brief sub-second connection disruptions" (Takeaway #4). Real-time apps see frame-rate drops at the boundaries (§5).

**Implication.** On Starlink the base OWD can step at each boundary. A 10 s min window (Copa) can straddle a step: if the base steps down, it is followed within one sample; if it steps up, the "queue" is overestimated for up to the window length.

---

## What applies to us (inelastic source, actions = choose path or drop)

**General point.** None of the schedulers (ECF, BLEST, MPQUIC) define a per-path window; they borrow TCP's cwnd. We must build our own per-path inflight budget, and the sources that help are the AQM, delay-target and CWV ones. What does not carry over:
- CoDel's √count control law, and Copa's and ECF's "wait in the send buffer", both assume the source slows down or that we can hold data.
- Our "wait" equals "drop" (or a short bounded hold).
- Drops do help when the inner flow is QUIC, since its own congestion control reacts. For RTP they only shed load.

**For (a): a per-path budget plus a correct degradation test.**

1. **Budget = capacity estimate × (base OWD-RTT + target).** Copa §3 and Sprout §3.5 both define the window as "what drains within a delay bound".
   - Copa: about 1/δ = 2 packets of standing queue per flow.
   - Sprout: 5th-percentile drain over 100 ms, minus the queue estimate.
   - Sprout fits our setting closely. It uses **20 ms ticks**, the same cadence as our receiver report. Its queue estimate (sent − received-or-lost) is computable from our feedback, and it needs no elasticity on the estimation side.
   - Sprout's fixed constants (σ = 200 MTU/s/√s, λ ≤ 1000 MTU/s) are cellular-sized. For 50 Mbit/s and satellite paths they need rescaling: the 1000 MTU/s ceiling is about 11 Mbit/s.
2. **Judge degradation on the persistent part of the delay, not on instantaneous OWD.**
   - CoDel §3.1: use the minimum over a window of about 1 RTT (100 ms default; larger for 600 ms paths).
   - Copa: `RTT_standing` = minimum over srtt/2.
   - cake-autorate: a k-of-n vote (3 of 6 samples > 30 ms).
   - Degradation is when that minimum exceeds the target for a whole interval: CoDel uses target 5 ms (at least one MTU serialisation time, RFC 8290 §5.2.2), cake-autorate 30 ms on LTE and Starlink.
   - Queue built by our own over-assignment shows up first as a *rising* standing delay within budget. React to it by assigning less to that path (cake-autorate ×0.99 to ×0.75), not by marking the path degraded.
3. **Protect the baseline.**
   - cake-autorate updates the baseline only when load is below 75 %, with a fast-down (0.9) and slow-up (0.001) EWMA.
   - Copa uses a 10 s min.
   - Either keeps a self-made queue from being learned as the new base.
   - On Starlink, also allow a base step at 15 s boundaries (8b) so a step-up is not read as queue for 10 s.
4. **ECF's per-packet rule carries over as a path choice when the fastest path's budget is full.** Use `n·RTT_f < (1+w·0.25)(RTT_s+δ)` with δ = max RTT variation.
   - k (the backlog) must be replaced by the stripe's expected arrivals within RTT_f, estimated from the ingress rate.
   - The "wait" branch becomes "drop or bounded hold".
   - This is an adaptation and has not been validated in the sources.

**For (b): keep the window through app-limited periods.**

5. **RFC 7661 is the direct answer.**
   - Keep the last *validated* per-path capacity/budget while usage is below half of it (`pipeACK < cwnd/2`). Do not grow it and do not shrink it.
   - Compute "used" as the **maximum** delivery-rate sample over max(3·RTT, 1 s), never the mean.
   - Grow only when the path is actually budget-limited, which is what a failover produces on the survivor.
   - Shrink only on congestion evidence. In our case that is a standing-OWD excess or loss: `budget = max(used, inflight_at_loss)/2`.
   - After the NVP: `budget = max(budget/2, initial)`. The RFC allows up to 5 min; §5 suggests seconds-scale for wireless, so pick per path class.
6. **Do not infer lost capacity from deliveries we never offered.** Sprout §3.2 skips observation while the sender is known idle (time-to-next) and sends heartbeats.
   - Our scheduler knows what it offered each path, so delivery-rate samples taken while offered < budget must be marked app-limited. These samples may raise the estimate but must not lower it (the same principle as RFC 7661's pipeACK max).
   - Light probes on idle paths keep the OWD baseline fresh.
7. **Floor and decay target.** cake-autorate decays an idle path towards a configured *base* rate, not towards the achieved rate, and never below *min*.
   - A per-path-class floor (for example, a configured or historically validated rate) bounds how small the survivor's budget can be at failover.
   - Combined with multiplicative probing (×1.04 per update when load > 75 % and delay below the lower threshold), the budget recovers about 7× per second at 20 ms updates, if updates are per report.
8. **ECF §3.2 warns** that restarting the window after idle (the RFC 2861 behaviour) is what made the fast path under-used. Its authors kept the restart only because TCP needs it for safety. Our tunnel does not carry that obligation inside a validated non-validated period, so we should *not* reset the budget on idle.

**Not applicable as-is.**
- BLEST (its test is on a shared receive window we do not have).
- CoDel's √count drop law and Copa's competitive mode (both tuned to TCP-like responders).
- MPQUIC duplication on unknown-RTT paths (this one is cheap to adopt for the first packets on a newly validated path, but it is unverified here).
