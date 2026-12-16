# Network core architecture: review against multipath practice

Date: 2026-12-15. Scope: the per-path congestion model, the scheduler, receiver feedback, probing of
under-used paths and path-failure judgement of `tresse-core` and `tresse-relay`, compared with Multipath
QUIC, MPTCP, MP-DCCP, open and commercial bonding tunnels and the congestion-control literature.
Code references are to the working tree of 2026-12-15 (branch `feat/ffi`).

Reading status matters here, so it is stated per source in section 7. Three levels are used:
**direct** (I read the text or the source code itself), **extract** (the full primary text was fetched
and I read a tool-made extract of it, with exact quotes and section numbers, not every line), and
**not read**. Findings about tresse marked *(code reading)* come from reading the code, not from a
run: each has an acceptance test in section 5 that would confirm or refute it.

## 1. Executive summary

The skeleton is sound: sans-I/O core, per-path numbering and loss detection, class-based duplication,
striping with reorder buffer, reinjection, FQ ingress queue, cross-path FEC. No reference handles
tunnelled inelastic traffic better; MP-DCCP (RFC 9897), the closest, leaves scheduling and reordering
out of scope. Four deviations: (a) two window laws per path where every reference has one congestion
state; (b) delay removes a path from service, which no reference does; (c) the rate estimate is a 40 ms
receiver window with a replace-on-expiry filter and a misaligned app-limited bit, and nothing probes an
under-used path; (d) the stripe window was tuned to avoid tripping (b). Top five, by value over cost:

1. **Failure by silence only** (PR B): delay lowers budget and preference, never changes path state.
2. **Fix app-limited accounting** (PR A): an ECF wait marks the skipped slow path as link-limited, so
   its low samples replace its estimate; likely root cause of the 5–7 % CoDel drops *(code reading)*.
3. **Reserve feedback fields now** (PR F): receive byte counter, receiver timestamp, minimum delay.
4. **Repairs and shadow copies as probes** (PR D), then a per-path probe every 2–3 s (BBRv3 cadence).
5. **One budget per path** (PR C): BBR-style rate model with a delay-driven bound; after device traces.

## 2. Assessment of the current design

### 2.1 Two congestion models per path

Facts:

- `Path::cwnd()` (`crates/tresse-core/src/path.rs:417-433`): `gain × bw × (min_rtt + feedback)`,
  floor `min_cwnd` = 256 KiB (`config.rs:111`). Used by Bulk (`has_room`, `path.rs:644-646`) and tagged
  streams.
- `Path::stripe_window()` (`path.rs:442-461`): one BDP plus the gain's excess capped at
  `delay_threshold/2` of rate, floor `stripe_min_window` = 32 KiB (`config.rs:112`), plus a guard on
  the peer's relative delay (`has_stripe_room`, `path.rs:468-471`).
- Rt and Ctrl ask no window (`session.rs:663-677`); they only count in flight.
- The two laws already leak into each other: `has_spare` judges repairs, which are sent as `Stripe`
  (`engine.rs:535`), against `cwnd()/2` (`session.rs:1367`). On a 4 Mbit/s path the stripe window is
  about 32 KiB while `cwnd()/2` is 128 KiB, so the window half of the spare test is nearly always true
  and only the 10 ms queue test (`SPARE_QUEUE_US`, `session.rs:51`) protects. `record_sent` marks the
  path limited against `min(cwnd, stripe_window)` (`path.rs:817-820`) whatever the class sent.

Assessment. Your diagnosis is right, with two corrections.

- A delay-bounded window on top of a rate model is **not** an invention: MP-DCCP's ACPF scheduler does
  exactly that. It scales the BBR (CCID5) window by a per-path fraction between 30 % and 100 %, driven
  by RTT inflation against a target of max(10 % of min RTT, 5 ms) (`sched_acpf.c`:
  `MPDCCP_ACPFSCHED_TARGET 10`, `MIN_TARGET_US 5000`, `MIN_FRAC 30`). What is unusual in tresse is
  having this bound for one class only, and deriving it from the failure threshold.
- The stripe window's budget is `delay_threshold_us()/2` (`path.rs:446`), and the guard uses the same
  quantity (`path.rs:470`). The window was tuned on "wrongful exits from service" (ADR 0021). That
  metric exists only because delay removes paths (2.3). Candidates rejected on it (SCReAMv2 virtual
  marking: 610 exits; BBRv3 `inflight_longterm`) were rejected against the wrong objective and should
  be measured again once delay no longer changes state.

Every reference keeps one state per path and makes all traffic obey it: RFC 10069 §5.3 ("separate
congestion control state is maintained for each path"; a sender may not exceed it), RFC 9897 §3.8
("Senders MUST manage per-path congestion status"), Linux MPTCP (the scheduler only reads each
subflow's pacing rate and write space), XQUIC (`xqc_scheduler_check_path_can_send`).

### 2.2 Stale, low estimate on the slow path

Five separate defects feed this, most of them independent of ECF itself *(code reading)*:

1. **ECF "wait" marks every path as link-limited.** When `ecf()` returns `None` (`session.rs:908-910`),
   `pick_stripe` yields no path, so `stripe_ready` calls `note_limited()` on all paths
   (`session.rs:939-947`; same in `send`, `session.rs:1154-1160`). The slow path had room and was
   skipped on purpose; it is now flagged "the sender was held by this path". Its next delivery sample,
   which measures the little it carried, is treated as a link measurement and replaces the estimate
   once the 1 s window expired (`path.rs:685-689`). It also sets `round_full` (`path.rs:574`), which
   counts plateau rounds and can end start-up early (`path.rs:495-519`). Lower estimate, lower pace
   (`pacing_ready`, used at `session.rs:851`), less traffic, lower samples: a spiral. XQUIC's source notes the
   same class of problem: "BBR does not work well for MPQUIC due to the problem of applimit"
   (`xqc_scheduler_minrtt.c`).
2. **The app-limited bit is not aligned with the sample.** `limited_since_sample` is one bit consumed
   by the next `PATH_STATUS` (`path.rs:685`), but that status reports a rate measured about one RTT
   earlier. BBR ties the flag to packets: after an app-limited moment, samples of the next round trip
   are app-limited (draft-ietf-ccwg-bbr-07 §4.1.1.3).
3. **The "windowed maximum" is not one.** On expiry the estimate is replaced by whatever sample arrives
   (`path.rs:687-689`), not by the maximum of the samples of the window. BBRv3 keeps a real max filter
   over two ProbeBW cycles and applies the rule `rate >= max_bw || !is_app_limited` (§2.11, §5.5.5).
   The minimum RTT has the same shape (`path.rs:657-661`): after 10 s it takes the current sample,
   inflated under load, and nothing drains the queue first (BBR's ProbeRTT, §5.3.4).
4. **The probe gain is mostly invisible to the measurement.** The receiver measures over windows of at
   least 40 ms (`path.rs:925-935`); the sender probes at 125 % for one phase of `max(min_rtt, 10 ms)`
   and then drains at 75 % (`path.rs:524`, `589`). On a 20 ms path a 40 ms window sees at best
   (125 + 100)/2 = 112.5 %, and 100 % when it straddles probe and drain. Growth of the estimate
   therefore depends on window alignment and arrival noise. BBR samples per acknowledged packet over
   that packet's own flight, so a probe is always seen.
5. **No probe of an under-used path.** The cycle only advances when a striped or tagged packet is paced
   on that path (`path.rs:590`). The compensation is `default_rate_kbps` = 10 Mbit/s credited to a
   path "that shows no queue" (`session.rs:724-739`), which helps path choice but not the pacer, and is
   wrong by 5× on a 2 Mbit/s link.

How others keep estimates fresh:

| System | Mechanism | Source |
|---|---|---|
| BBRv3 | Probe up every 2–3 s wall clock (`bw_probe_wait = 2 + rand(0,1)`), gain 1.25, cwnd gain 2.25; DOWN at 0.90; restart from idle at exactly `bw`, cwnd kept | §5.3.3.8, §5.6.1, §5.4.1 |
| BBRv3, app-limited | Old non-app-limited maxima are kept; the draft itself says persistently app-limited traffic is handled poorly | §3.8 |
| MuSher | Perturb the split ratio one step up and down, 200 ms per step, keep the direction with higher total throughput (the curve is unimodal) | MobiCom 2019, §5 |
| Glorytun MUD | Probe message every `beat` = 100 ms on READY paths; rate = 7/8 of receive rate when forward delay grows, +10 % when it does not | `mud.c` |
| Peplink DWB | A link taken out of bonding "still carries redundant monitoring traffic", so it can be bonded again | vendor forum post |
| XQUIC | Optional PING on standby paths (`standby_path_probe_timeout`, off by default); paths re-classed, not removed | `xqc_multipath.c` |
| RFC 7661 | Keep the validated window while usage < 1/2; usage is the **max** over max(3 RTT, 1 s) | existing sheet |
| MP-DCCP SRTT | Nothing: the "give the losing socket a chance after one RTO" code is under `#if 0` | `sched_srtt.c` |

Conclusion: nobody has a clean published answer for per-path BBR under a multipath scheduler. The
workable pattern is: (i) never let scheduler choices count as link limits, (ii) probe on a wall-clock
cadence by **steering** real or redundant traffic to the path, (iii) measure over the probe's own
interval.

### 2.3 Path health judged by delay

Facts: `Active → Suspect` when `owd_rel_us > max(60 ms, 4 × var)` (`path.rs:1108-1116`, `1140`), on the
**instantaneous** relative delay (`path.rs:906`), with return at half the threshold (`path.rs:1142`).
The floor `owd_min` is an all-time minimum (`path.rs:901-902`) rebased only after 2 s of shift
(`path.rs:913-919`).

Assessment:

- No reference removes a path on delay. MPTCP: stale after `stale_loss_cnt` = 4 retransmission
  intervals without progress, un-staled by any reception (`mptcp_subflow_active`). RFC 10069 §5.7:
  per-path QUIC loss recovery. picoquic: candidate paths are those with the fewest PTO retransmits
  (`picoquic_is_path_candidate`); a backup is promoted when every other path is in PTO. XQUIC: a path
  drops a class at `pto_cnt_thr = 2`, loss > 30 %, or sRTT > 2 s, and is still usable. MUD: DEGRADED
  after 5 unanswered probes, LOSSY above a configured loss. MLVPN and Peplink have a latency cut-off,
  manual, with the known failure mode tresse reproduced.
- The delay rule is BRIEF hypothesis Q1 ("adaptive threshold on inter-packet interval and delay
  drift"), whose own abandonment criterion is "false positives cost more than 5 % throughput". The
  load grid (2254 wrongful exits before ADR 0021, 24 after) is evidence against the delay half of Q1.
  The honest record is: Q1's delay part failed; silence detection holds.
- **Clock skew is not handled** *(code reading)*. `owd_min` never ages. With a relative drift of
  50 ppm between the phone's and the PoP's monotonic clocks the offset moves 3 ms per minute. If it
  moves upward, `peer_rel_delay_us` passes `threshold/2` = 30 ms after about 10 minutes and
  `has_stripe_room` refuses **every** path at once (`path.rs:470`; the drift is common to all paths);
  at 60 ms every path goes suspect until the 2 s rebase. Linux `CLOCK_MONOTONIC` is slewed by NTP;
  an iPhone's continuous clock is not. No test covers skew (no match for skew or drift in the tree).
- What mature stacks do to separate self-made queue from failure:
  1. Hold all traffic to the path's congestion state, so the sender's own load does not build a deep
     queue (all of them).
  2. Use delay **trend**, not level: GCC's over-use detector works on the inter-group delay gradient
     with an adaptive threshold (initial 12.5 ms, `K_u` 0.01, `K_d` 0.00018, clamp 6–600 ms) held for
     10 ms (draft-ietf-rmcat-gcc-02 §5.4). A handover step gives one transient; a filling queue gives
     a sustained positive slope.
  3. Use causality: cake-autorate classifies delay only under load > 75 % and updates its baseline
     only below it. NADA (RFC 8698 §4.2): tens of ms are treated as probably self-inflicted, hundreds as
     the sign of a loss-based competitor. SCReAMv2 §4.5.2: loss is congestion only if the queue is also high.
  4. Baseline hygiene: LEDBAT++ filters the current delay as the min of the last 4 samples and forces
     periodic slowdowns to re-measure the base (draft-irtf-iccrg-ledbat-plus-plus-01 §4.4, §4.5); Copa
     uses a 10 s min; CoDel the min sojourn over 100 ms.

### 2.4 Hand-set constants

| Constant (where) | Value | Status | Reference value or derivation |
|---|---|---|---|
| `feedback_interval`, `ack_every` (`config.rs:95-96`) | 20 ms, 16 | In line | SCReAMv2 §5: feedback every 16 packets, 40 ms tested; GCC §3: 30–100 ms |
| `suspect_intervals` (`config.rs:99`) | 3 | In line | MPTCP 4 intervals; XQUIC 2 PTO |
| `delay_shift` (`config.rs:101`) | 60 ms | Hand-set, wrong role | 60 ms is a queue **target** in SCReAMv2 (`QDELAY_TARGET_LO`) and LEDBAT++, never a failure threshold |
| `delay_rebase` (`config.rs:102`) | 2 s | Hand-set | Copa 10 s; Starlink steps every 15 s |
| `min_cwnd` (`config.rs:111`) | 256 KiB | Hand-set | 512 ms of queue at 4 Mbit/s (ADR 0021). BBR floor is a few packets |
| `stripe_min_window` (`config.rs:112`) | 32 KiB | Tuned on the grid | Should be `bw × (loss-detection time)`: what can be lost and not yet known |
| `bandwidth_window` (`config.rs:114`) | 1 s | Short | BBRv3: 2 probe cycles (4–6 s); RFC 7661: max(3 RTT, 1 s) |
| `startup_gain_pct`, `startup_pacing_pct` (`config.rs:116,119`) | 400, 289 | Partly | BBRv3 table §5.6.1: pacing 2.77, cwnd 2. 400 is ADR 0007's own choice |
| `CYCLE` (`path.rs:524`) | 125/75/100×6 | BBRv1 | BBRv3: UP 1.25, DOWN 0.90, cruise 1.0, on a 2–3 s clock |
| `follow_drops` step (`path.rs:693`) | −25 % per sample | Hand-set | BBRv3 β = 0.7 per round (§2.8); GCC 0.85 × received rate |
| `default_rate_kbps` (`session.rs:95`) | 10 Mbit/s | Hand-set | Replace by probing |
| `flowlet_gap` (`session.rs:93`) | 50 ms | Hand-set | Derivable: the largest delay difference between paths in service |
| `LOSS_MOVE` (`session.rs:46`) | 10 % | Plausible | XQUIC 10 % / 30 %; GCC 2 % / 10 % |
| `SPARE_QUEUE_US` (`session.rs:51`) | 10 ms | In line | NADA `QEPS` 10 ms |
| FQ-CoDel target, interval (`fq_codel.rs:54-55`, `engine.rs:209-215`) | 20 ms, 100 ms | Justified | RFC 8290 §5.2.2 |
| FQ-CoDel limit (`fq_codel.rs:56`) | 1 MiB | Hand-set, too deep | 2 s at 4 Mbit/s. RFC 9332 A.1: `limit = rate × 250 ms` |
| Reorder wait (`reorder.rs:57-66`) | 2–200 ms, 20 ms initial | Plausible | MP-DCCP: 15 ms fixed, +5 ms offset, 100 ms max; MLVPN 2.2 × (sRTT + 4 var); Peplink 150 ms |

Rule to adopt: a constant in milliseconds or bytes in the core must be (i) taken from a cited
specification, (ii) derived from measured quantities (RTT, jitter, rate, feedback interval), or
(iii) a per-class deadline. Anything else gets a sensitivity sweep in `tresse-sim` (halve and double
it; report the change of each quality metric) before it is accepted.

### 2.5 Receiver feedback

`PATH_STATUS` carries acknowledgement ranges, a receive count, the echo, one delivery rate and the
latest relative delay (`crates/tresse-proto/src/frame.rs:217-231`, built at `path.rs:1318-1329`).

- The rate is computed by the receiver over its own 40 ms windows (2.2, defect 4), repeated unchanged
  while the path is idle, and includes control packets.
- The delay is the last sample only: one late packet is reported as a queue.
- No ECN counts (RFC 10069 `PATH_ACK` type 0x3f has them), no reorder-buffer state.
- You are right that BLEST's own signal is missing, but BLEST's signal is the shared **send window**
  (existing sheet, §2), which a datagram tunnel does not have. The transposable idea is XLINK's: the
  receiver reports application-side state in the acknowledgement (`QoE_control_signal` in `ACK_MP`,
  §5.2) and the sender gates re-injection on it. For tresse the equivalent state is the reorder
  buffer's hold time and time-outs.
- A large part of the head-of-line problem needs **no feedback**: MP-DCCP's "fast loss detection by
  path sequencing" releases a gap as soon as the path that carried it has moved on (2.6 below, PR E).

### 2.6 Reordering (not in your list)

`Reorder` gives a gap up only when the wait expires (`reorder.rs:255-260`): every real loss costs the
packets behind it the full wait (up to 200 ms). MP-DCCP's active reordering module also infers loss
from sequencing (`ro_active.c`: `detect_fast_loss_oall`: every active path holds a later packet;
`detect_fast_loss_path`: the gap in the overall sequence equals the gap in the path's own sequence).
It also equalises: a packet that came on the slowest path does not wait
(`get_equalized_adatptive_to`: `max_latency − current_latency + offset`). tresse can do the first with
the path identifier the engine already knows on arrival.

### 2.7 Ingress queue (not in your list)

FQ-CoDel is the right structure. Two gaps for inelastic traffic: CoDel's drop rate only grows as
`sqrt(count)` and assumes a responder; CAKE runs BLUE beside CoDel for that reason ("BLUE is more
effective on unresponsive flows", `sch_cake.c`; +1/256 on overflow, −1/4096 on empty). And nothing
bounds the sojourn: a frame older than the receiver's largest reorder wait is delivered for nothing.

## 3. Reference architectures compared

| System | Per-path CC model | Scheduler | Receiver feedback | Reordering | Probing idle paths | Failure detection | Inelastic traffic |
|---|---|---|---|---|---|---|---|
| **tresse today** | Rate model (max rate, min RTT); cwnd for Bulk, separate stripe window; Rt unlimited | Rt duplicated; Bulk flowlets; Stripe earliest arrival + ECF + pacing | Ranges, rate, last relative delay, every 20 ms or 16 packets | Adaptive wait 2–200 ms per flow | Standby probes 100 ms; shadow copies; 10 Mbit/s credit | Silence 3 intervals **and delay > 60 ms** | Queue (FQ-CoDel), pick, drop; FEC |
| MPTCP, Linux upstream | TCP CC per subflow, uncoupled | Lowest linger time (`wmem / pacing_rate`), bursts ≤ 64 KiB, backup only if no active | TCP ACK + DATA_ACK | In-order meta stream | None | Stale after 4 RTO intervals without progress; un-stale on reception | None (reliable only) |
| MPTCP out-of-tree (v0.96) | LIA, OLIA, BALIA coupled; BBR uncoupled | minRTT, BLEST, ECF, redundant, round-robin | Same | Same | Redundant scheduler duplicates | RTO, `pf` flag | None |
| Multipath QUIC, RFC 10069 | One CC state per path; coupling only mentioned (§5.3) | **Out of scope** (§5.5) | `PATH_ACK` with optional ECN counts; no timestamps | Out of scope | Optional PING (§5.9) | Per-path loss recovery, PTO (§5.7) | Not addressed (no mention of DATAGRAM) |
| picoquic | Any CC per path | Round robin over candidates (fewest PTO retransmits) passing pacing and cwnd; stream affinity | ACKs on the "nominal ACK path" (lowest min RTT, hysteresis 1/8) | Streams | Connection keep-alive only, as far as read | PTO count demotes; backup promoted | Datagram-ready flag per path |
| XQUIC / XLINK | Cubic per path, uncoupled; BBR flagged broken by app-limit | minRTT within classes (available/standby × high/mid/low) | `ACK_MP` on the fastest path + QoE signal (cached bytes, frames, bps, fps) | Streams; re-injection of unacked data, gated by double threshold on play-time left | Standby PING | Class drop at 2 PTO, loss > 30 %, sRTT > 2 s | Datagram re-injection after send |
| MP-DCCP, RFC 9897 + Linux | CCID2 or CCID5 (BBR) per subflow | **Out of scope** in the RFC. Code: SRTT, round robin, redundant, OTIAS, CPF, ACPF (delay-scaled BBR window) | DCCP acks, `MP_SEQ` (48 bit), `MP_RTT` (type, value, age) | Out of scope in the RFC. Code: fixed 15 ms, adaptive (latency difference + 5 ms, ≤ 100 ms), equalised, fast loss by sequencing | None | "DCCP timeout, loss threshold, RTT threshold" left to implementation (§3.11.1) | Designed for it (UDP/IP in DCCP tunnels) |
| 3GPP ATSSS | Per steering functionality (MPTCP, MPQUIC, ATSSS-LL) | Steering modes: active-standby, smallest delay, load balancing, priority, redundant, autonomous (Rel-17) | PMF: RTT and loss rate per access | Per functionality | PMF echo | Availability reports; RTT and loss **thresholds set by the operator** | Not covered by what was read |
| Glorytun MUD | Rate only: 7/8 of receive rate on delay growth, +10 % otherwise; capped by configured maxima | Weighted random by `tx.rate` over READY paths | Byte and packet totals, timestamps, loss, MTU every 100 ms | **None** | 100 ms beat; 5 s keepalive when idle; backup not probed | 5 unanswered probes → DEGRADED; loss limit → LOSSY | Native (IP tunnel), no CC towards the source |
| MLVPN | None; **configured** bandwidth | Weighted round robin by configured bandwidth | Timestamps, per-tunnel and global sequence | Buffer with drain timeout 2.2 × max(sRTT + 4 var), 800 ms fallback | Keepalives | Keepalive timeout; loss and latency tolerances, manual | Native |
| engarde | None | Every packet on every link | None | WireGuard's replay window | Always used | None needed | Native; cost × number of links |
| Peplink SpeedFusion DWB | Not published | Weights lowered on congestion (latency > 2× idle by default) | Not published | Jitter buffer 150 ms by default | Removed links carry redundant monitoring traffic | Health checks; optional manual cut-off | WAN smoothing (duplicates), FEC |
| Speedify | Not published | Speed, redundant, streaming modes | Not published | Not published | Not published | Not published | Streaming mode mixes bonding and redundancy |

What the table says: tresse already has more machinery for inelastic traffic than any open system.
The two columns where it stands apart for the worse are "per-path CC model" (two laws) and "failure
detection" (delay). The column where nobody is good is "probing idle paths".

## 4. Target architecture

Constraints kept: `no_std`, no allocation, integers, events in and actions out, the relay can only
queue, pick a path or drop.

### 4.1 One model per path

State (all integers): `bw` (kbit/s), `min_rtt`, standing queue delay `q`, bytes in flight, a bound
fraction `frac` (per-mille), a pacer. One function replaces `cwnd()`, `stripe_window()` and
`has_stripe_room()`:

```
budget = max(floor, frac × gain × bw × (min_rtt + feedback_interval) / 1000)
```

| Element | Rule | Source |
|---|---|---|
| `bw` filter | True windowed max over the current and previous probe cycle (two buckets). Accept a sample iff `rate >= bw` or the sample is not app-limited | BBRv3 §2.11, §5.5.5 |
| App-limited | One sequence number per path, `app_limited_until`. Set to `next_seq + packets in flight` whenever the path had room and pace **and the scheduler sent nothing on it**, ECF waits included. A sample whose largest acknowledged packet is below it is app-limited | BBRv3 §4.1.1.3 |
| Rate sample | Sender-side: bytes the receiver counted between two statuses over the receiver's own elapsed time (4.3), over an interval of at least one round | BBR delivery rate; MUD `rx_bytes / rx_dt` |
| `min_rtt` | 10 s window; on expiry accept a new sample only while `q` ≤ 5 ms, else keep the old one until a drain. No BBR-style ProbeRTT in v1 | BBRv3 `MinRTTFilterLen` 10 s (§2.16.1); cake-autorate baseline rule |
| `q` | `min(peer relative delay filtered as the min of the last 4 reports, last_rtt − min_rtt)`. The second term bounds clock skew: forward queueing cannot exceed the round-trip inflation | LEDBAT++ §4.5 (min of 4); the bound is this sheet's own, to verify by the skew test of PR B |
| Queue target `T` | `clamp(4 × delay variation, 10 ms, 60 ms)` | 10 ms: NADA `QEPS`; 60 ms: SCReAMv2 `QDELAY_TARGET_LO`, LEDBAT++ target |
| Decrease | At most once per sRTT, when `q > T/2` and not falling, **and the path was budget- or pace-limited**: `frac ← frac × (1 − a/2)`, `a = clamp((q − T/2)/(T/2), 0, 1)`. On loss > 2 % in a round with `q > T/4`: `frac ← 0.7 × frac` | SCReAMv2 §4.2.2.1, §4.5.2; BBRv3 `LossThresh` 2 %, `Beta` 0.7 (§2.8) |
| Increase | `frac` returns to 1000 at the next probe (4.2), as BBR resets its short-term bounds | BBRv3 §5.5.10.3 |
| `frac` floor | 300 ‰ | MP-DCCP ACPF `MIN_FRAC` 30 |
| `gain` | 2.0; 2.25 during a probe; start-up as today | BBRv3 §5.6.1 |
| Pacing | `gain_p × bw × 99 %`; gains 1.0 cruise, 1.25 probe, 0.90 after a probe; quantum 1 ms of rate | BBRv3 §5.6.1, §5.6.2, §5.6.3 |
| `floor` | `bw × (9/8 sRTT + feedback_interval)`, at least 4 datagrams: what can be lost and not yet detected | Replaces 256 KiB and 32 KiB; derivation from the loss rule at `path.rs:989-1015` |
| Capacity fell | Delay rises while the path was **not** limited by us (carried < 1/2 of `bw`): external cause. Lower `bw` (today's `follow_drops`, with β 0.7 per round) and raise the path's cost; do not touch `frac` | cake-autorate load test; RFC 7661 threshold 1/2; NADA §4.2 |

Why a rate model and not a window law: Reno, Cubic, LIA and SCReAM's reference window grow on
acknowledgements **while the sender is window-limited**. A relay of inelastic flows is rarely
window-limited, so such a window never learns the capacity (ADR 0021 measured this with SCReAMv2).
A rate model learns from what was delivered and restarts from idle at the known rate (BBRv3 §5.4.1).
MP-DCCP reached the same conclusion: CCID5 (BBR) beats CCID2 "especially for unreliable traffic"
(arXiv 2106.15832, abstract).

Classes over the one budget:

| Class | Admission | Note |
|---|---|---|
| Ctrl | Always; counted in flight | Keep two control packets of room out of the pacer, so a full path can still report (judgement sheet, item C) |
| Rt | Always, duplicated; counted in flight. After v1: above 1/4 of `bw` on a path the excess is treated as Stripe | Share cap is this sheet's proposal, modelled on a priority tin with a rate share |
| Bulk | `in_flight + len ≤ budget` on the flowlet's path | As today with `budget` |
| Stripe | Same test, plus pacer; otherwise the FQ ingress queue | No second window, no delay guard |
| Repairs | `q ≤ 10 ms` on every path in service and total in flight ≤ half the total budget | Same rule as today, on the one budget |

### 4.2 Scheduler and probing

- Keep earliest arrival with budget and pace, and ECF with β = 1/4. This is the family every reference
  ships (Linux: lowest linger time; XQUIC and MP-DCCP: lowest sRTT with window room). Feed ECF the one
  budget. An ECF wait sets `app_limited_until` on the skipped path instead of `note_limited`.
- Path quality classes instead of removal, as XQUIC: a path with loss > 30 % or ≥ 2 timeouts is last
  choice; loss 10–30 % or sRTT above min(500 ms, 3× the session's lowest) is second choice (`xqc_conn.c` defaults).
- **Bandwidth probe, per path** (P1). Every `2 s + rand(0..1 s)` (BBRv3 §5.3.3.8), a path that
  carried less than half its `bw` since the last probe (RFC 7661) gets one probe round of
  `max(min_rtt + feedback_interval, 2 × feedback_interval)`: the scheduler subtracts a bonus from its
  cost so that striped payloads go there first, its pace gain is 1.25 and window gain 2.25. Never two
  paths at once. The sample taken over that round is not app-limited if the pacer or budget held.
  MuSher supports the idea of perturbing the split and observing (200 ms per step).
- **Redundant probe** (P2). When demand is too low to fill the probe, the path carries copies: FEC
  repairs first (they are spare-room traffic already, `engine.rs:532-536`), then shadow copies of
  striped payloads within `probe_bytes`. Nothing depends on them. Precedents: Peplink's monitoring
  traffic, tresse's own shadow copies (`path.rs:633-640`).
- **Age** (P3). An estimate not validated for 10 s is kept (BBRv3 §3.8) but marked unvalidated: first
  use paces at exactly `bw` (BBRv3 §5.4.1) and is a probe round. Remove the 10 Mbit/s credit.
- **Delay difference gate.** A striped flow does not use a path whose one-way delay exceeds the
  fastest path's by more than the reorder buffer's maximum (200 ms; 100 ms in MP-DCCP). Peplink DWB
  (8.3.0) is reported to bond only connections of similar latency (search-result summary of the
  vendor post, not read).

### 4.3 Feedback frame additions

`PATH_STATUS` version 2 (PR F). Fields 1–3 before iOS ships; 4–5 reserved.

| # | Field | Size | Use | Precedent |
|---|---|---|---|---|
| 1 | `rx_bytes`: bytes received on the path, wrapping | u32 | Sender computes the rate over its own interval | MUD `mud_msg` totals |
| 2 | `rx_ts_us`: receiver clock when the status was built | u32 | Denominator of the rate; skew estimate | MUD; RFC 8888 idea |
| 3 | `min_rel_delay_us`: lowest relative delay since the last status | i32 | Standing queue instead of one late packet | CoDel min sojourn; LEDBAT++ |
| 4 | `ce_count`: CE marks received, wrapping | u32 | ECN (roadmap 10e) | RFC 10069 §4.1 `PATH_ACK` 0x3f |
| 5 | Per session, new frame `REORDER_STATUS`: current wait, gaps given up, late arrivals | 8 bytes | Head-of-line signal: stop striping to the slowest path when the wait exceeds the class deadline | XLINK §5.2 (receiver state in the ACK); BLEST's λ (+0.04 / −0.01, clamp 1.0–1.3) as adaptation law |

`delivery_rate_kbps` stays for one version, then goes.

### 4.4 Failure against congestion

- **F1.** `Active → Suspect` on silence only: (a) receiver side as today,
  `max(3 × expected interval, 15 ms)`; (b) sender side, new: the oldest packet in flight is older than
  `sRTT + 4 × rttvar + feedback_interval` and nothing was received since it was sent (the hook exists:
  `oldest_in_flight_age`, `path.rs:1436-1441`). Two such timeouts make the path last choice (XQUIC),
  the silence rule makes it suspect.
- **F2.** Delay never changes state. It acts on `frac` when we filled the queue, on `bw` and cost when
  we did not (4.1), and on class gating: Rt prefers paths with `q ≤ T`.
- **F3.** Trend for early warning (after v1): slope of `min_rel_delay` over the last 8 reports with
  GCC's adaptive threshold. Integer arithmetic; replaces GCC's Kalman filter by a least-squares slope.
- **F4.** Baseline: keep the 2 s rebase as baseline maintenance only. Add the skew bound of 4.1.
- **F5.** The handover case the delay rule was written for (steps of 20–150 ms) is covered by
  duplication for Rt, by cost for Stripe and by FEC; measure it (PR B) rather than assume it.

### 4.5 Reordering and ingress queue

- Fast loss by sequencing (PR E): the reorder buffer keeps, per path, the highest flow sequence number
  seen. A gap is a loss as soon as every path in service has delivered a later number of that flow
  (MP-DCCP `detect_fast_loss_oall`), after a guard of one delay variation for reordering inside a
  path. No wire change.
- Equalised wait (after v1): a datagram that arrived on the slowest path does not wait.
- Ingress: head drop of frames older than the reorder maximum; limit in time,
  `Σ bw × 250 ms` (RFC 9332 A.1) instead of 1 MiB; BLUE beside CoDel after v1.

## 5. Migration plan

Each PR is independent of the others unless stated, and each ends with a report in `docs/reports/`.

| PR | Branch | Content | Acceptance test (all in `tresse-sim` or the core's grid, seeded) | v1? |
|---|---|---|---|---|
| A | `fix/app-limited-accounting` | ECF wait and scheduler skips no longer call `note_limited`; `app_limited_until` by sequence; real two-bucket max filter; min RTT not replaced under queue | New test "asymmetric stripe": 20 and 5 Mbit/s, 10 and 60 ms, striped flow at 22 Mbit/s for 60 s. Slow path's `bandwidth_kbps` stays ≥ 80 % of 5 Mbit/s after start-up; ingress CoDel drops on either direction < 1 % (today 5–7 % on the echo direction). First commit records today's numbers, so the diagnosis of 2.2 is confirmed or refuted. No row of ADR 0021's table gets worse | **Yes** |
| B | `fix/failure-by-silence` | `delay_shifted()` leaves `evaluate()`; sender-side timeout suspect; delay feeds cost only; skew bound on `q` | Gate A and B rerouting tests unchanged (< 50 ms on a cut). Mobile handover model: Rt packets missing or later than 150 ms not above today's figure. New skew test: ±100 ppm for 30 simulated minutes, no state change, striped delivery unchanged. Grid: zero exits without a cut (by construction), so the grid's metric becomes p95 standing queue and delivered ratio; record both | **Yes** |
| F | `feat/status-v2` | Fields 1–3 of 4.3, version bit, old field kept | Codec round-trip and fuzz. Rate estimate against simulator truth within 10 % at 1, 5 and 50 Mbit/s (record today's error first: at 1 Mbit/s a 40 ms window holds 3–4 packets) | **Yes** (wire format) |
| D | `feat/path-probe` | P1–P3 of 4.2; repairs steered to the least recently validated path; `default_rate_kbps` credit removed. Needs A | Capacity step: the slow path doubles at t = 10 s while under-used; estimate within 25 % of truth in ≤ 6 s. Failover: fast path cut; the survivor carries ≥ 90 % of its capacity within 1 s (ADR 0021 accepts losses here today). Probe overhead < 2 % of bytes on the load grid | **Yes** in its P2 form (repairs as probes); P1 may follow |
| E | `feat/reorder-fast-loss` | Per-path highest sequence in `Reorder`; gap released when every path passed it | 5 % random loss on one of two paths, 40 ms delay gap: mean hold of datagrams behind a real loss falls from about the wait to under 5 ms plus one inter-packet time; `late` count not higher | Optional |
| C | `feat/path-budget` | 4.1: `Path::budget()`; `stripe_window`, `has_stripe_room`, `stripe_min_window`, `min_cwnd` removed; `has_spare` on the budget. Needs A, B, F | Every row of ADR 0021's table at or above its recorded value; p95 standing queue ≤ `T` on the grid; three configuration fields fewer; sensitivity sweep of `T` bounds and `frac` floor reported | After first device results |
| G | `feat/ingress-deadline` | Head drop by age; limit in time | Overload test (inelastic 2× capacity for 10 s): p99 sojourn ≤ 250 ms; delivered ratio unchanged | Optional |
| H | `feat/ecn` (roadmap 10e) | `ce_count`, marks into the decrease rule (SCReAMv2 `BETA_ECN` 0.8) | Queue delay lower under an ECN-marking bottleneck in the bench | After v1 |
| I | `feat/reorder-status` | Frame 5 of 4.3; λ-style adaptation of the delay difference gate | Striped interactive flow over 20 and 200 ms paths: p95 delivery delay bounded by the class deadline | After v1 |
| J | — | BLUE in the ingress queue; equalised reorder wait; delay trend (F3); Rt share cap; ProbeRTT by steering; coupled probing of same-carrier paths | One sheet in `docs/research/` each before any code | After v1 |

Order for a fast v1: A, B, F, then D (P2), then iOS. C waits for device traces: it is the largest
change and its targets (`T`, `frac`) are best set on real cellular delay.

## 6. What not to do

| Idea | Why not |
|---|---|
| Coupled congestion control (LIA RFC 6356, OLIA, BALIA) | Its purpose is "do no harm" at a bottleneck shared by subflows. tresse paths are different radios; the inner flows already run their own end-to-end control; RFC 10069 and RFC 9897 only mention it; XLINK ships uncoupled Cubic at scale. Revisit only for two paths of one carrier (`meta.carrier`) |
| An elastic window law per path (Cubic, Reno, SCReAM's reference window, Copa) | Needs a sender that is window-limited; measured in ADR 0021 |
| BLEST as written | Its test is on MPTCP's shared send window |
| DEMS, STMS | DEMS needs chunk boundaries and sends from both ends of a known object. STMS pre-allocates a gap of packets for the fast path, so it must hold a backlog: delay added to inelastic traffic |
| Sender-side delay equalisation | Adds the path difference to every packet; the receiver's adaptive wait costs only the packets behind a gap |
| Learned schedulers (Peekaboo, bandits) now | Floating point, training data, no determinism in the core; BRIEF already places a bandit after the MVP. Not read for this sheet |
| Application QoE feedback as XLINK does | A tunnel does not see the player; use the reorder buffer's state instead |
| BBR's ProbeRTT (in flight cut to half a BDP for 200 ms) | With one path it drops inelastic traffic for 200 ms. With several it can be done by steering, later |
| Full duplication of everything (engarde) | Cost × number of links; keep it for Rt and for probes |
| A latency cut-off that removes paths | Peplink's documented failure mode and tresse's ping-pong |
| Moving the data path to Multipath QUIC | RFC 10069 specifies neither scheduler, nor reordering, nor probing, and does not mention datagrams: none of the five weaknesses is solved by it. Its path management is already taken (ADR 0015) |
| Relying on ECN or L4S on cellular for v1 | BRIEF: ECN markings "may be erased or rewritten in transit". Reserve the field, use it when present |
| GCC's Kalman filter, Sprout's Bayesian forecast | Floating point and per-tick distributions; a slope over 8 integer samples and a max filter do the job |
| More tuning of the stripe window on "wrongful exits" | The metric is an artefact of the delay rule (2.1) |
| Configured per-link bandwidth (MLVPN) | Mobile capacity moves within a second |

## 7. Sources

Status: **direct**, **extract**, **partial** (part of the primary text read directly, named), **not
read**. "Existing sheet" means `docs/research/stripe-window-literature.md`, which records its own
reading status; those sources were not read again today.

| Source | Status | What was read |
|---|---|---|
| RFC 10069, Managing Multiple Paths for a QUIC Connection (Nov 2026; was draft-ietf-quic-multipath-21) | Extract | Whole text: §3.3, 3.4, 4.1–4.7, 5.3–5.9 |
| RFC 9897, MP-DCCP (Jan 2026) | Extract | First 100 000 of 127 000 characters (through §3 and into §4); IANA and appendix not read |
| draft-ietf-ccwg-bbr-07 (2 Nov 2026) | Extract | Characters 0–200 000 of 231 000: §2–§5.6.3. The end (after §5.6.3) not read |
| draft-ietf-ccwg-rfc8298bis-screamv2-03 (2 Nov 2026) | Extract | First 100 000 of 112 000 characters |
| RFC 8698 (NADA) | Extract | §4.1–4.3, §5.1, §5.3, §6.3, constants table |
| draft-ietf-rmcat-gcc-02 | Extract | §3–§6 |
| draft-irtf-iccrg-ledbat-plus-plus-01 | Extract | §3.3, §4.2–4.5 |
| RFC 9332 (DualQ Coupled AQM) | Extract | First 100 000 of 154 000 characters: §2.5, §4.2, appendix A.1 |
| RFC 6356 (LIA) | Extract | §1, §3 |
| RFC 9330, RFC 9331 (L4S architecture, ECN protocol) | Not read | — |
| RFC 8289, RFC 8290, RFC 7661, ECF paper, BLEST code, Copa, Sprout, cake-autorate | Existing sheet | Not read again |
| RFC 8684 (MPTCP), RFC 9002 (QUIC recovery), RFC 6817 (LEDBAT), RFC 8888 | Not read today | Cited only for well-known constants; verify before quoting in an ADR |
| OLIA, BALIA | Not read | Only through the survey below |
| Linux `net/mptcp/protocol.c` (master) | Extract | First 100 000 characters: `mptcp_subflow_get_send`, `mptcp_subflow_active`, `mptcp_subflow_get_retrans`. Where `stale` is set was not seen |
| Linux MPTCP sysctl documentation | Extract | All entries |
| mptcp.dev | Extract | Front page only; it has little on schedulers |
| picoquic (`private-octopus/picoquic`, HEAD of 2026-12-15) | Direct | `picoquic/paths.c` lines 480–700; start of `doc/multipath.md`. `sender.c` by extract |
| XQUIC (`alibaba/xquic`, HEAD) | Direct | `scheduler/xqc_scheduler_minrtt.c`, `reinjection_control/xqc_reinj_dgram.c`, path classes in `xqc_multipath.c`, defaults in `xqc_conn.c` |
| XLINK, Zheng et al., SIGCOMM 2021 | Partial | PDF text: §1, §3.2, §5.1–5.3, §9 passages on congestion control. Evaluation not read |
| MP-DCCP Linux (`telekom/mp-dccp`, HEAD) | Direct | `scheduler/sched_srtt.c`, `non_gpl_scheduler/sched_acpf.c` (to line 330), `non_gpl_reordering/ro_active.c` (header, constants, timeout and loss-detection functions), `reordering/ro_default.c` |
| draft-amend-iccrg-multipath-reordering-03 (expired 2022) | Extract | Whole text; it has no constants |
| Amend et al., "A Framework for Multiaccess Support for Unreliable Internet Traffic using MP-DCCP", arXiv 1907.04567 | Partial | Introduction and the scheduler and reordering descriptions |
| Romo Moreno et al., CCID5, arXiv 2106.15832 | Abstract only | — |
| 3GPP TS 23.501 clause 5.32 (ATSSS) | Not read | Only through arXiv 2302.05439 (partial: introduction and background) |
| Glorytun MUD, `angt/mud` `mud.c` | Extract | Whole file |
| MLVPN, `zehome/MLVPN` `src/mlvpn.c` | Extract | Whole file; the WRR and reorder functions are in other files, not read |
| engarde README | Extract | Whole |
| OpenMPTCProuter README | Extract | Whole; it only names its components (MPTCP, Glorytun UDP, MLVPN) |
| Peplink, "[8.2.0] SpeedFusion Dynamic Weighted Bonding Explained" (vendor forum) | Extract | Vendor description, no algorithm |
| Speedify | Secondary | Search-result summaries of vendor pages only; nothing on congestion control or reordering is published there |
| Linux `net/sched/sch_cake.c` (COBALT) | Extract | COBALT comments and constants |
| CAKE paper, arXiv 1804.07617 | Partial | Short version; it does not describe COBALT |
| STMS, Shi et al., USENIX ATC 2018 | Partial | §1–§3.1 |
| MuSher, MobiCom 2019 | Partial | §4.4, start of §5 |
| DEMS, MobiCom 2017 | Partial | Abstract, introduction, §4 opening |
| Dimopoulos et al., MPTCP schedulers and CC evaluation, arXiv 2511.14550 | Partial | Abstract, the two algorithm tables |
| Converge, SIGCOMM 2023 | Not read | No accessible copy; only its abstract through search results |
| Peekaboo, QAware, MTPUT | Not read | — |
| Cloudflare quiche multipath | Not found | No branch or pull request located |
| Apple MPTCP modes (handover, interactive, aggregate), Tailscale, WireGuard | Not read | Not used in this sheet |
| MPQUIC, De Coninck and Bonaventure, CoNEXT 2017 | Existing sheet | Marked there as unverified |
