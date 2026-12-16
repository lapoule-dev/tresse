# Network core: hypotheses, benches and metrology

Date: 2026-12-15. Working tree: branch `feat/ffi`. This sheet re-examines
`docs/research/network-core-architecture.md` (the "first review", written from code reading), turns
each claim into a falsifiable hypothesis with a bench, and specifies the metrology needed to control
the algorithms in the simulator, on Linux and on a phone.

Three evidence levels are used and never mixed:

- **code**: I read the lines cited and the claim follows from them;
- **measured**: a number from a run I made today (section 2 says how);
- **designed**: a bench specified here and not run.

## 1. Summary

1. **Two defects stop a striped flow completely, with every path `Active`.** Both come from
   `has_stripe_room` refusing a path whose reported relative delay is above half the delay threshold
   (30 ms), while the baseline is only rebased above the full threshold (60 ms).
   - Clock skew (measured): with the PoP clock 50 ppm fast, striped delivery client to PoP is 0 for
     10 minutes out of every 20; 44 % of the datagrams of a 45-minute run are lost. The first review
     predicted the mechanism; the outage is longer than it said (it lasts until the drift reaches
     60 ms, not "until the 2 s rebase").
   - Delay step (measured, **not in the first review**): a lasting +40 ms step of one-way delay on the
     only path (handover, satellite reconfiguration) gives 0 striped datagrams for the 15 s the step
     lasts. A +80 ms step costs nothing (it triggers the rebase).
2. **The app-limited finding is confirmed, and is wider than stated.** A scratch patch that marks only
   the paths that really held the sender raises round-trip delivery from 93.3 % to 98.4 % (20 + 5 Mbit/s,
   22 Mbit/s offered) and removes the collapse of the slow path's estimate to 26 kbit/s. The cause is
   every refused drain of the ingress queue, not only ECF waits.
3. **ECF waits far too long (not in the first review).** It models the fast path's rate as
   `stripe_window / sRTT`, 3.5 times the real rate on a 20 ms path. Measured: the slow path is free
   (room and pace) during 52–70 % of the time a backlog exists, while ingress sojourn reaches
   p95 = 274 ms.
4. **"Delay removes a path from service" is true in code but is not what limits delivery today.**
   Removing the delay rule from the state machine (scratch patch) changes delivery by under one point
   in the asymmetric scenario; paths are out of service 0–4 % of backlog time. The first review ranks
   this first; my measurements do not support that rank. The delay *guard* (item 1) is the real damage.
5. Confirmed with numbers: replace-on-expiry bandwidth filter (estimate falls to 17–77 kbit/s on a
   5 Mbit/s path), ingress queue without a time bound (standing sojourn 1.03–1.07 s under 1.5–2×
   overload), reorder buffer waiting on real loss (p50 10 → 26 ms, p95 10 → 53 ms at 5 % loss).
6. Not measured, confirmed by code only: one-RTT misalignment of the app-limited bit, the 125 % probe
   against the 40 ms receiver window, `has_spare` on `cwnd()/2`.
7. One security observation outside the brief, by code reading: the header MAC does not cover the
   body of control packets, so `PATH_STATUS` and `PATH_ABANDON` frames can be rewritten on path
   (section 3, H17). It needs a test before anyone relies on it either way.

Metrology comes first in the plan (section 7): without reason codes for "why was this path not used"
and a sojourn histogram, items 2–4 took scratch patches to see.

## 2. How the numbers were obtained

Nothing in the repository was modified. I copied `crates/tresse-sim` (and, for counterfactuals, the
five crates it needs) to a scratch directory and built there with a separate target directory.

| Scratch tree | Content |
|---|---|
| `/tmp/claude-0/s/460275088706/scratchpad/hyp/simx` | `tresse-sim` plus two additions: `WorldConfig::skew_ppm` (the PoP engine is called with `t + t·ppm/10⁶`, its timers converted back) and `LinkSpec::step(at, rate_kbps, delay_ms)` (rate and delay schedule). Unmodified core. Tests `tests/skew.rs`, `asym.rs`, `steps.rs` |
| `.../hyp/px1` | Same, with `Session::stripe_ready` and the refusal branch of `Session::send` calling `note_limited` only on paths where `!(has_stripe_room(len) && pacing_ready(now))` |
| `.../hyp/px2` | Same as `simx`, with `delay_shifted()` and `delay_settled()` removed from `Path::evaluate` (delay never changes state) |
| `.../hyp/px3` | Unmodified logic, with `Engine::ingress_bytes()` and a list of sojourn times recorded in `FqCodel::do_dequeue`. Test `tests/gates.rs` |

The scratch directory is session storage and may be cleared; the patches are described fully enough
above to be redone in minutes. `px1` and `px2` are probes, **not proposed fixes**.

Limits of these measurements, stated plainly:

- Links are the simulator's: fixed rate with tail drop, uniform jitter that keeps order, no
  cross-traffic, no cellular scheduler. Without jitter or loss the link seed changes nothing, so
  "3 seeds" gave 3 identical rows; only the jitter rows are 3 independent draws.
- One workload: constant bit rate, 1200-byte datagrams, class `Stripe`, no FEC unless said.
- Latency is application to application at the PoP (after the reorder buffer), from the scheduled
  send instant.
- Payload capacity is about 95 % of the link rate (32-byte header, AEAD and relay framing on 1200
  bytes; measured: 3.6 Mbit/s offered on a 4 Mbit/s link is delivered at 99.8 %, 4.4 at 84.3 %).
  "22 Mbit/s on 20 + 5" is therefore 93 % load, and 24 Mbit/s is overload.
- Existing tests were run unchanged with a separate target directory:
  `cargo test --release -p tresse-sim -p tresse-core --test judgement --test stripe --test fec --test load -- --include-ignored`:
  all passed. `sweep_video` printed 3 of 32 runs under 98.5 % up and 6 of 32 round trip (the target of
  `docs/reports/simulator.md` is still missed).

## 3. Verdict on each claim of the first review

Line numbers are those of the working tree today.

| # | Claim | Verdict | Evidence |
|---|---|---|---|
| 1 | An ECF wait marks every path link-limited, so the skipped slow path's low samples replace its estimate | **Confirmed, code and measured; wider than stated** | `session.rs:946-953` (`stripe_ready`), `1162-1167` (`send`), `1379-1383` (`note_congested`) call `note_limited` on every path, in any state; `path.rs:573-576`, `685-689`. `engine.rs:597-612`: every drain of a non-empty queue ends on a refused `stripe_ready`, so the marking happens on pace refusals too, not only ECF. Measured: section 4, H1. The review's "5–7 % CoDel drops on the echo direction" was 2.71 % in my scenario |
| 2 | The app-limited bit is one RTT out of step with the sample | **Confirmed by code; effect not measured** | One `bool` (`path.rs:237`), set at send time (`817-820`) or by `note_limited`, consumed by the next status (`685`), whose rate was measured by the receiver one path delay plus up to 40 ms earlier (`925-935`) |
| 3 | The "windowed max" replaces the estimate on expiry | **Confirmed, code and measured** | `path.rs:686-689`. Measured: estimate of a 5 Mbit/s path at 17, 26, 77 kbit/s in four scenarios (H3) |
| 4 | Minimum RTT has no ageing rule and no drain | **Confirmed, code and measured; small effect** | `path.rs:657-661`. Measured on the 20 Mbit/s path at 93 % load: stripe window 175 130 → 198 417 bytes at t = 12 s, i.e. minimum RTT 20 → 29.4 ms (+47 %), held about 8 s, twice in 60 s. Window +13 % |
| 5 | The 125 % probe is averaged away by the 40 ms receiver window | **Arithmetic confirmed by code; consequence unknown** | `path.rs:928` (window ≥ 2 × `feedback_interval`), `524` (`CYCLE`), `589-593`. Also: phases advance only inside `pace()`, i.e. when a striped or tagged payload is sent on that path. Measured but not attributed: a doubling of the slow path's capacity is found after 6–8 s (H5) |
| 6 | `owd_min` never ages; 50 ppm of skew blocks `has_stripe_room` on all paths | **Confirmed, measured; worse than stated** | `path.rs:901-902`, `468-471`, `913-922`. Section 4, H6 |
| 7 | Delay, not only silence or loss, removes a path from service | **Confirmed by code; measured impact small after ADR 0021** | `path.rs:1140`, `1142`. Section 4, H7 |
| 8 | `has_spare` judges Stripe repairs on `cwnd()/2` | **Confirmed by code; effect not measured** | `session.rs:1362-1377`, `engine.rs:525`, `535`. On a 4 Mbit/s, 20 ms path: stripe window ≈ 35 KB (BDP 20 KB + excess capped at 15 KB), `cwnd()/2` = 128 KiB (the `min_cwnd` floor), so `flight <= window` cannot fail for striped traffic and only `SPARE_QUEUE_US` protects |
| 9 | Ingress limit 1 MiB = 2 s at 4 Mbit/s | **Upper bound right; measured 1.0–1.1 s** | `fq_codel.rs:56`. H9 |
| 10 | CoDel does not control unresponsive flows | **Confirmed, measured** | `fq_codel.rs:324-328` (`interval / sqrt(count)`). H9 |
| 11 | The reorder buffer waits the full timer on a real loss | **Confirmed, code and measured; the wait is 1.25 × lateness + 1 ms, 200 ms is only the clamp** | `reorder.rs:118-120`, `255-272`. H11 |

## 4. Hypotheses

Each has: statement, mechanism, prediction if true and if false, the decision it drives, the bench,
and the first number when one exists. Benches are named B-n and collected in section 5.

### H1. Refused drains mark paths that did not hold the sender (confirmed)

- **Mechanism.** `drain_ingress` loops on `stripe_ready` until it refuses; the refusal calls
  `note_limited` on every path. A path skipped by ECF, or out of service, is flagged "held the
  sender"; its next sample, which measures control packets only (`update_rx_rate` counts every packet,
  `path.rs:876`), replaces the estimate once `bandwidth_window` (1 s) expired. Pace then falls to that
  rate (26 kbit/s is one datagram every 0.4 s).
- **If true:** marking only the paths without room or pace keeps the slow path's estimate near its
  link rate and lowers ingress drops. **If false:** no change.
- **Decision:** fix the accounting before anything else in the rate model (first review's PR A).
- **Measured (B3, `asym.rs` and `px1`), 20 Mbit/s / 10 ms + 5 Mbit/s / 60 ms, 60 s, echo on:**

| Offered | Tree | Up | Round trip | CoDel drops client / PoP | Slow path estimate, kbit/s (min / p10 / p50 after 5 s) | p95 latency up |
|---|---|---|---|---|---|---|
| 19 Mbit/s | today | 99.4 % | 98.6 % | 265 / 61 | 26 / 26 / 3291 | 78 ms |
| 19 Mbit/s | `px1` | 99.8 % | 99.7 % | 152 / 4 | 4852 / 4852 / 4852 | 62 ms |
| 22 Mbit/s | today | 99.0 % | 93.3 % | 934 / 3722 (0.68 % / 2.71 %) | 780 / 5000 / 5000 | 222 ms |
| 22 Mbit/s | `px1` | 99.1 % | 98.4 % | 840 / 98 (0.61 % / 0.07 %) | 3379 / 5000 / 5000 | 222 ms |
| 22 Mbit/s, 3 ms jitter, 3 seeds | today | 91.9–94.1 % | 87.3–89.5 % | 955–1777 / 93–110 | 54–76 / 1971–3092 / 5071–5138 | 207–279 ms |
| 22 Mbit/s, 3 ms jitter, 3 seeds | `px1` | 94.1–94.7 % | 89.5–91.6 % | 941–1754 / 57–417 | 60–76 / 3488–4247 / 5077–5126 | 280–317 ms |
| 24 Mbit/s (overload) | today / `px1` | 86.8 / 87.5 % | 83.9 / 83.1 % | no real change | | |

  Confirmed without jitter. With jitter the gain is about one to two points: something else binds
  there (H2, H12).

### H2. ECF waits because it over-estimates the fast path's rate (new; first numbers)

- **Mechanism.** `ecf()` (`session.rs:881-923`) takes `n = 1 + k / W_f` round trips to send the
  backlog `k` on the fast path, with `W_f = stripe_window()`. The stripe window is
  `bw × (min_rtt + feedback_interval + up to 30 ms)`, not `bw × RTT`: on a 20 ms path it is 3.5 BDP.
  With `W_f` = 175 KB, RTT 20 ms and 120 ms, the first test holds while `k < 5 W_f` (6.5 `W_f` once waiting), about
  0.9–1.1 MB, the size of the whole queue limit: ECF waits for nearly any backlog above the second
  test's 35 KB.
- **If true:** while a backlog exists the slow path often has room and pace and gets nothing; replacing
  `k / W_f × RTT_f` by `k × 8 / bw_f` cuts ingress sojourn at 90–95 % load. **If false:** the slow path
  is refused by window, guard or pace, not free.
- **Decision:** feed ECF a rate, not a window; then re-measure H1 and H12.
- **Measured (B4, `gates.rs`, echo off, sampled every 1 ms while the ingress queue is not empty):**

| Scenario | Backlog present | Slow path: out of service / window / delay guard / pace / free | Ingress sojourn p50 / p95 / p99 | Up |
|---|---|---|---|---|
| 20 + 5 Mbit/s, 19 offered | 4 % of time | 4 / 0 / 4 / 23 / **70 %** | 25 / 35 / 35 ms | 99.9 % |
| 20 + 5, 22 offered | 66 % | 2 / 2 / 1 / 43 / **52 %** | 77 / 274 / 323 ms | 93.6 % |
| 20 + 5, 22 offered, 3 ms jitter (2 seeds) | 57–59 % | 0 / 5 / 5–6 / 54–57 / **32–35 %** | 12–16 / 80–151 / 99–179 ms | 96.1–96.6 % |
| 4 + 4 Mbit/s (10 and 50 ms), 6 offered | 32 % | 1 / 0 / 0 / 43 / **57 %** | 104 / 153 / 159 ms | 92.7 % |

  The fast path is pace-limited 93–100 % of that time. In the second row the slow link carried
  2.4 of its 5 Mbit/s while 3.75 % of frames were dropped by CoDel. "Free" is read as an ECF wait; the
  bench must count ECF decisions directly (metric `ecf_wait_total`) to make that exact.

### H3. The bandwidth filter replaces instead of taking a maximum (confirmed)

- **Mechanism.** `path.rs:686-689`: after `bandwidth_window`, any sample not flagged app-limited
  becomes the estimate, whatever its value.
- **If true:** the estimate shows falls far below the link rate while the link is unchanged.
  **If false:** it stays within the samples' maximum over the window.
- **Decision:** a two-bucket maximum (BBRv3 §2.11) with H1's accounting.
- **Measured:** minimum estimate of the 5 Mbit/s path: 26 kbit/s (19 Mbit/s offered, for more than
  10 % of the samples), 77 (24 Mbit/s), 54–76 (jitter), 26 at the moment the other path is cut (B5),
  26 six seconds after its capacity doubled (B6).

### H4. The estimate follows demand downward above half the window (new; one indirect number)

- **Mechanism.** `record_sent` (`path.rs:817-820`) sets `limited_since_sample` whenever
  `2 × in_flight ≥ min(cwnd, stripe_window)`, for any data class. A path carrying a little over half
  of what its window allows is therefore "link-limited", and by H3 its estimate becomes what it
  carried.
- **If true:** a path loaded at 55–90 % of capacity for more than 1 s reports an estimate equal to its
  load, and the survivor of a cut starts from that. **If false:** the estimate stays at capacity.
- **Decision:** define "limited" as "refused for window or pace", not by occupancy.
- **Measured (B5):** before the cut the 5 Mbit/s path's estimate was 1296 kbit/s (what it carried);
  100 ms after the cut 26 kbit/s; 5000 kbit/s after 400 ms. Not separated from H1 by a counterfactual.

### H5. Capacity that appears is found slowly (first number; cause not attributed)

- **Statement.** With demand above the estimate, a doubled link rate is tracked in more than 2 s.
- **Mechanism candidates:** the probe phase is shorter than the receiver's 40 ms window (first
  review's defect 4); phases advance only on sends (`path.rs:590`); start-up is re-entered only on a
  25 % growth seen in a "full" round (`end_round`).
- **If the probe is the cause:** a receiver-side rate over the sender's probe interval (status v2)
  cuts the time below 2 s. **If not:** it stays above.
- **Measured (B6):** 20 + 5 Mbit/s, 26 Mbit/s offered, slow link 5 → 10 Mbit/s at t = 10 s: estimate
  5393 at 12 s, 5624 at 14 s, **26** at 16 s, 10 000 at 18 s; delivery under 90 % of offered during
  14 of the 22 s observed (t = 8 to 30 s).

### H6. Clock skew blocks striping (confirmed, measured)

- **Mechanism.** `update_owd` (`path.rs:898-923`) keeps the all-time minimum of
  `receiver clock − sender timestamp`. If the receiver's clock is the faster one the offset only
  grows. The receiver reports it as `relative_delay_us`; the sender's `has_stripe_room` refuses the
  path above `delay_threshold_us()/2` = 30 ms (`path.rs:470`). The rebase needs `delay_shifted()`,
  i.e. 60 ms, for 2 s. Between 30 and 60 ms nothing recovers. The drift is common to every path.
- **Prediction if true:** outage starts at `30 ms / skew`, ends at `60 ms / skew + 2 s`, repeats with
  period `60 ms / skew`; duty cycle 50 %. **If false:** delivery is flat.
- **Decision:** baseline ageing must not depend on the suspect threshold; skew must be bounded by RTT
  inflation or tracked (first review 4.1). Must be fixed before any device test: a phone's and a
  VM's monotonic clocks are not disciplined against each other. I did not verify what skew real
  iPhones show; 20–50 ppm is the usual crystal tolerance, not a measurement.
- **Measured (B1, `skew.rs`), 10 and 20 ms paths without rate limit, 300 pps × 1000 bytes striped,
  echoed:**

| Skew (PoP clock) | Run | First outage | Each outage | Striped datagrams delivered client → PoP | Marked call (class `Rt`, 50 pps) |
|---|---|---|---|---|---|
| 0 | 60 s | none | — | 17 999 of 18 000 | — |
| +500 ppm | 300 s | t = 60 s | 60 s at 0 pps, twice | 54 257 of 90 000 (60 %) | — |
| −500 ppm | 300 s | t = 60 s (PoP → client direction) | 60 s, twice | up 90 000; round trip 54 095 | — |
| +50 ppm | 45 min | t = 601 s | 10 min, twice (1199 s under 10 %) | 451 821 of 810 000 (56 %) | 135 000 of 135 000 both ways |

  At the end of each outage every path of the receiving side is `Suspect` for about 2 s (4 s counted
  in 45 min). Interactive duplicated traffic is not affected.

### H7. A lasting delay step between 30 and 60 ms blocks striping on that path (new, measured)

- **Mechanism.** Same guard as H6. A route change that adds 30–60 ms of one-way delay is neither
  "settled" (≤ 30 ms) nor "shifted" (> 60 ms): `owd_shift_since` is never set, the baseline is never
  rebased, `has_stripe_room` refuses the path for as long as the step lasts. The path stays `Active`,
  so no reinjection, no fallback (`pick_stripe` returns nothing while any path is usable,
  `session.rs:866-870`), and its estimate decays to 0.
- **If true:** a +40 ms step gives 0 striped delivery on that path until the delay returns; a +80 ms
  step costs at most the 2 s rebase. **If false:** both recover within seconds.
- **Decision:** same fix as H6. With several paths the cost is the capacity of the stepped path; with
  one path (a phone on cellular only) it is a blackout of class `Stripe`.
- **Measured (B2, `steps.rs`), one path 10 Mbit/s, 2.4 Mbit/s striped, echo off:**

| Step at t = 10 s, back at 25 s | Delivery during the step | Path state | Estimate |
|---|---|---|---|
| 20 → 60 ms (+40) | 30 pps in the first second, then **0 pps for 14 s** (offered 250); 58.7 % of the run delivered; 2908 over-limit drops | `Active` throughout | 2810 → 26 → 0 kbit/s |
| 20 → 100 ms (+80) | 230 pps in the first second, then 250 pps; 99.9 % delivered | `Suspect` about 2 s, then `Active` | kept |

  A Starlink-like schedule (delay steps every 15 s of a few tens of ms) therefore alternates between
  "works" and "dead" depending on each step's size. Designed, not run: B2b.

### H8. Removing paths from service on delay is not today's limiter (measured)

- **Statement of the first review:** delay exits are the top defect; delay should never change state.
- **If true:** removing the delay rule raises delivery and lowers latency where exits occur.
  **If false:** no material change.
- **Measured (`px2` against today, 22 Mbit/s on 20 + 5, 3 ms jitter, seeds 1–3):** exits of the slow
  path 2 / 11 / 4 → 0; up 93.9 / 91.9 / 94.1 % → 94.3 / 95.4 / 94.0 %; round trip 89.0 / 87.3 / 89.5 %
  → 90.0 / 91.1 / 89.5 %; p95 latency 279 / 207 / 270 ms → 335 / 249 / 276 ms. Without jitter the two
  trees give identical rows.
- **Decision:** keep "failure by silence only" as a design goal (it removes H6's 2 s suspect phase
  and the 60 ms constant), but do not expect delivery gains from it alone, and do not schedule it
  before H6/H7, H1 and H2. The existing grid (`judgement.rs::survey`) remains the regression test.

### H9. The ingress queue delivers second-old frames under overload (confirmed, measured)

- **Mechanism.** Limit in bytes (1 MiB, `fq_codel.rs:56`), CoDel drop rate growing as
  `sqrt(count) / interval`: after `t` seconds in the dropping state about `(t / 0.2 s)²` drops have
  been made, so about 50 drops per second after 1 s and 200 after 4 s, against an excess of 208 pps when
  6 Mbit/s enter a 4 Mbit/s path: for the first seconds the queue only grows, and nothing afterwards
  drains what has built up.
- **If true:** p50 sojourn exceeds any interactive deadline (150 ms) within seconds of an overload.
  **If false:** it stays near the CoDel target (20 ms).
- **Decision:** a bound in time on sojourn (head drop of frames older than the class deadline or the
  reorder maximum) and a limit of `Σ bw × 250 ms`; first review's PR G, moved up because one user
  starting a 2× video on a degraded path is the ordinary case.
- **Measured (B7, `gates.rs::b_overload`, 10 s, echo off):**

| Paths | Offered | Delivered | Ingress sojourn p50 / p95 / max | CoDel / over-limit drops |
|---|---|---|---|---|
| one 4 Mbit/s | 3.6 Mbit/s | 99.8 % | 4 / 8 / 9 ms | 0 / 0 |
| one 4 Mbit/s | 4.4 | 84.3 % | 46 / 223 / 229 ms | 681 / 0 |
| one 4 Mbit/s | 6.0 | 61.8 % | **837 / 1069 / 1073 ms** | 2254 / 0 |
| one 4 Mbit/s | 8.0 | 46.0 % | **1034 / 1035 / 1035 ms** | 2301 / 1330 |
| two 4 Mbit/s | 12.0 | 61.6 % | 689 / 690 / 690 ms | 2276 / 1604 |
| two 4 Mbit/s | 16.0 | 46.3 % | 517 / 517 / 518 ms | 2290 / 5750 |

  The "2 s at 4 Mbit/s" of the first review is the bound without drops; CoDel's drops consume the
  head too, which halves it. Every delivered frame of rows 3–6 is useless to a call.

### H10. One late packet closes a path to striped traffic for a feedback interval (code; partly measured)

- **Mechanism.** `build_status` reports the instantaneous `owd_rel_us` (`path.rs:1327`), not the
  smoothed `owd_queue_us` nor a minimum over the interval; `has_stripe_room` compares it to 30 ms.
- **If true:** with jitter, the fraction of backlog time a path is refused by the guard alone is not
  zero and grows with jitter. **If false:** it is zero.
- **Measured:** guard alone refuses the path 5–7 % of backlog time at 3 ms jitter, 0–4 % without
  (B4 table). Small today; it becomes the binding gate once H2 is fixed, so it is measured again then.
- **Decision:** report the minimum relative delay since the last status (first review 4.3, field 3).

### H11. Every real loss holds the flow for the path delay gap (confirmed, measured)

- **Mechanism.** `Reorder::pop` gives a gap up only at `oldest_at() + wait_us()`
  (`reorder.rs:255-272`); `wait_us` = 1.25 × the largest recent lateness + 1 ms, which converges to the
  delay gap between the paths.
- **If true:** with loss on the faster of two paths, median latency rises by a fraction of the gap
  and p95 by about the gap. **If false:** only the lost datagrams are affected.
- **Decision:** loss inference by path sequencing (first review's PR E): the engine knows the arrival
  path; no wire change.
- **Measured (B8, `gates.rs::c_reorder_loss`), paths 10 and 50 ms without rate limit, 2.4 Mbit/s:**

| Loss fast / slow | Latency p50 / p95 / p99 / max | Reordered | Skipped |
|---|---|---|---|
| 0 / 0 | 10 / 10 / 10 / 10 ms | 0 | 0 |
| 5 % / 0 | **26 / 53 / 56 / 68 ms** | 4965 of 8226 | 463 |
| 0 / 5 % | 10 / 10 / 10 / 10 ms (the slow path carries 33 packets) | 0 | 0 |
| 5 % / 5 % | 26 / 54 / 56 / 68 ms | 4959 | 488 |

### H12. Delivery at 90–95 % load is sensitive to reverse traffic (new, unexplained)

- **Observation.** Same scenario (20 + 5 Mbit/s, 22 offered, no jitter): 99.0 % up with the echo,
  93.6 % up without it. With 3 ms jitter the order reverses (91.9–94.1 % with, 96.1–96.6 % without).
- **Candidate mechanisms, none verified:** feedback cadence (statuses ride with reverse data or wait
  for `ack_every`); reverse data inflating RTT samples and so ECF's `δ` and the stripe window; the
  `note_limited` calls of the reverse direction's own drains.
- **Bench:** B3 with `echo` on and off, with the event log of section 6 enabled; the decision
  threshold is "the same up delivery within 1 point". This is the hypothesis that most needs
  metrology: I cannot explain it from counters that exist today.

### H13. App-limited bit misalignment (first review, defect 2)

- **If true:** in a workload alternating 200 ms at 30 % and 200 ms at 110 % of a path's capacity, the
  share of status samples classified against their own ground truth (the simulator knows whether the
  packets measured were sent while refused) is above 20 % wrong. **If false:** under 5 %.
- **Decision:** `app_limited_until` by sequence number, in the same PR as H1/H3. Not worth its own.

### H14. Minimum RTT replaced under load (first review, defect 3b)

- **If true:** on one 4 Mbit/s path with a 250 ms buffer at 98 % load for 60 s, `min_rtt` after each
  10 s expiry exceeds the true minimum by more than 25 % and the standing queue (p50 of
  `owd_queue_us`) grows from one expiry to the next. **If false:** it returns to the true value
  within 1 s.
- **First number:** +47 % for about 8 s on a 20 Mbit/s path, window +13 %, no visible growth.
- **Decision:** keep the old minimum unless the queue estimate is under 5 ms. Low priority.

### H15. Repairs judged on the wrong window (first review 2.1)

- **If true:** in `tresse-sim/tests/stripe.rs`' scenario (2 × 4 Mbit/s, 6 Mbit/s protected), the count
  of repairs sent while any path has `in_flight > stripe_window()/2` is above 10 % of `repairs_tx`,
  and tail drops rise with FEC on. **If false:** under 1 %.
- **Decision:** `has_spare` on the stripe window. Needs the counter `fec_repairs_sent_over_half_window`.

### H16. The reorder buffer costs O(N) per datagram (new, code only)

- **Mechanism.** `oldest_at()` and `lowest_held()` scan all `N` slots (`reorder.rs:214-216`,
  `237-243`); `pop` calls `oldest_at` on every call, `deadline_us` on every poll; `N` = 512 in the
  simulator's receiver.
- **Bench:** a micro-benchmark in `crates/tresse-bench/src/micro.rs` (`reorder_push_pop_512`), 2000
  datagrams per second with 2 % loss. **Threshold:** under 1 µs per datagram on the bench host;
  otherwise keep the oldest arrival incrementally. Matters for the iOS extension's CPU budget only.

### H17. Control frames can be rewritten on path (security, outside the brief; code only)

- **Mechanism.** `mac.rs:54-75`: for `Data` and `Control` packets the MAC covers bytes 0..24 of the
  header only. `Session::emit` copies control frames in clear (`session.rs:1118-1121`). An on-path
  attacker who holds back one control packet could replace its body with any frames: a `PATH_STATUS`
  with a relative delay above 30 ms (H7's blackout on demand), false acknowledgements, a
  `PATH_ABANDON`.
- **Bench:** in `crates/tresse-core/tests/`, capture a control datagram from the client, replace the
  frame bytes by an encoded `PATH_ABANDON`, hand it to `sim::World::inject_to_pop`. **True** if the
  path closes. I did not run it; if a higher layer I did not read protects control frames, this is
  refuted. It also means a capture shows `PATH_STATUS` in clear, which the dissector of section 6 uses.

## 5. Benches

All in simulated time unless said. "Extend" names the file and helper to start from. Run times are
those I measured for the scratch versions on this host (release build), or estimates marked ~.

Simulator additions needed first (PR S1, section 7): `LinkSpec::steps` (rate and delay schedule,
which also expresses Starlink-like steps and capacity changes), `LinkSpec::rate_up/rate_down`
(asymmetric directions; today one `LinkSpec` is "the same each way"), `WorldConfig::skew_ppm`, a
`Timeline` sampler (per-path state every 100 ms) and `app::latency(w, host, flow)` percentiles.

| Bench | Hypothesis | Extend | Scenario | Workload, seeds, duration | Metric and threshold that decides | Run time |
|---|---|---|---|---|---|---|
| B1 skew | H6 | new `crates/tresse-sim/tests/skew.rs`; `WorldConfig::skew_ppm` | 2 paths 10 and 20 ms, no rate limit | Stripe 300 pps × 1000 B and Rt 50 pps × 160 B, echoed; skew ±50, ±100, ±500 ppm; 45, 30, 5 simulated minutes; 1 seed (no randomness) | Seconds with striped delivery under 90 % of offered: **0**; path state changes after start-up: **0**; Rt delivered ≥ 99.9 %. Today: 1199 s of 2700 at +50 ppm | 18 s for 45 min; < 1 s for 5 min |
| B2 delay step | H7 | new `tests/steps.rs`; `LinkSpec::step` | One path 10 Mbit/s 20 ms; steps of +10, +25, +35, +40, +55, +65, +80, +150 ms lasting 15 s; then the same on one of two paths | Stripe 2.4 Mbit/s, 30 s; 8 step sizes × {1, 2 paths} | Striped delivery under 10 % of offered for at most **500 ms** per step, at every size. Today: 14 s at +40 ms | < 1 s each |
| B2b Starlink | H7, H14 | same | 2 paths: A 40 ms with a step of ±U(5, 45) ms every 15 s and 100 ms of 30 % loss at each step, 100 Mbit/s down / 15 up; B cellular 30 ms 20/5 Mbit/s with `Loss::mobile(10, 5)` | Stripe 8 Mbit/s down, 2 up; Rt 50 pps; 10 min; 8 seeds | Per-second striped delivery ≥ 95 % in ≥ 99 % of seconds; Rt gap p99 < 60 ms | ~20 s per seed |
| B3 asymmetric stripe | H1, H3, H4, H12, H13 | `crates/tresse-sim/tests/stripe.rs` (`world`, `flow`) | 20 Mbit/s 10 ms + 5 Mbit/s 60 ms, 60 ms buffers; jitter 0 and 3 ms | Stripe at 40, 60, 76, 88, 96 % of 25 Mbit/s; echo on and off; seeds 1–8 for jitter; 60 s | After 5 s: slow path `bw_est` p10 ≥ **80 %** of 5 Mbit/s whenever it carried > 10 % of the flow; never under **1 Mbit/s**; up ≥ 99 % and round trip ≥ 98 % at ≤ 88 % load; echo on/off within 1 point. Today: p10 = 26 kbit/s at 76 %; round trip 93.3 % at 88 % | 40 s for 21 runs |
| B4 scheduler gates | H2, H10 | same, with the metrics of section 6 | As B3, and 4 + 4 Mbit/s at 10 and 50 ms | Stripe at 88 % and 75 %; jitter 0, 3 ms; 60 s; seeds 1–4 | While the ingress queue is not empty: time a path in service has room and pace and is not chosen ≤ **10 %**; ingress sojourn p95 ≤ **60 ms** at ≤ 90 % load. Today: 32–70 %; 274 ms | 8 s |
| B5 failover | H4, underlay timeline | `crates/tresse-sim/tests/fec.rs` (`world(.., cut)`), `crates/tresse-core/tests/reroute.rs` | 20 + 5 Mbit/s; fast path cut at 10 s for 10 s, then restored; variants: cut one direction only; cut both paths 300 ms apart | Stripe 4 Mbit/s (fits the survivor), Rt 50 pps; 30 s; seeds 1–8 with 1 ms jitter | Timeline from the event log: `t_detect − t_cut` ≤ 60 ms + path delay; `t_reroute − t_detect` ≤ 20 ms; survivor ≥ 90 % of offered within **300 ms** of the cut; datagrams lost ≤ 100 ms worth; after restoration, the path carries ≥ 50 % of its share within 2 s. Today (one run): Suspect seen within 100 ms, ≥ 90 % only from about t + 1.2 s, 1.4 % of the 15 s run lost (≈ 210 ms of traffic), survivor's estimate 26 kbit/s at t + 100 ms | < 1 s |
| B6 capacity step | H5 | `tests/steps.rs` | 20 + 5 Mbit/s; slow path to 10 Mbit/s at 10 s; reverse: 10 → 5; also a fall to 1 Mbit/s for 3 s (fade) | Stripe 26 Mbit/s (needs the new capacity) and 15 (does not); 30 s | Rise: `bw_est` ≥ 75 % of the new rate within **3 s** when demanded; never below 50 % of the old rate meanwhile. Fall: `bw_est` ≤ 125 % of the new rate within 500 ms. Today: rise 6–8 s, dip to 26 kbit/s | < 1 s |
| B7 overload | H9 | `tests/load.rs` | One path 4 Mbit/s; two paths 4 + 4 | Stripe (video) at 0.9, 1.1, 1.5, 2 × capacity for 10 s, plus one Rt call 50 pps and one sparse flow 20 pps × 200 B | Ingress sojourn p99 ≤ **250 ms** at every load; sparse flow sojourn p99 ≤ 25 ms; delivered ≥ (capacity / offered) − 3 points. Today: p50 837–1034 ms | 8 s |
| B8 reorder under loss | H11 | `crates/tresse-adapt/src/reorder.rs` tests for the unit part; `tests/fec.rs` world for the system part | Paths 10 and 50 ms, no rate limit; loss 0, 1, 5 % on the fast, the slow, both; then `Loss::mobile(50, 10)` | Stripe 2.4 Mbit/s, 30 s, seeds 1–8; with and without FEC | Hold time of datagrams delivered behind a real loss: p50 ≤ 5 ms + one inter-packet time; `late` not above today's; latency p95 ≤ 20 ms at 5 % loss on the fast path. Today: p50 26 ms, p95 53 ms | 1 s |
| B9 app-limited alternation | H13 | `crates/tresse-core/tests/judgement.rs` (`Case`, `run`) | One path 5 Mbit/s 30 ms, a second 20 Mbit/s 10 ms | Stripe alternating 200 ms at 30 % and 200 ms at 110 % of the sum; 60 s; seeds 1–4 | Share of bandwidth samples whose app-limited flag disagrees with the simulator's truth ≤ 5 % | ~2 s |
| B10 min RTT | H14 | `judgement.rs` | One path 4 Mbit/s 20 ms, buffer 250 ms | Stripe at 98 % for 60 s | `min_rtt` ≤ 1.25 × true at every sample; p50 standing queue not growing between 10 s windows | ~1 s |
| B11 repairs | H15 | `crates/tresse-sim/tests/stripe.rs` | 2 × 4 Mbit/s, 5 and 25 ms, jitter 0–5 ms | 6 Mbit/s protected, 3 s, seeds 1–8 | Repairs sent over half the stripe window ≤ 1 % of `repairs_tx`; FEC on does not raise tail drops by more than 5 % | 1 s |
| B12 load grid | H8, regression | `judgement.rs::survey` (216 cases) | As today | As today | No row of ADR 0021's table worse; with H6/H7 fixed, exits ≤ 24 | as today |
| B13 netem parity | all | `bench/run.sh`, `crates/tresse-bench/src/probe.rs` | B2 (+40 ms step with `tc qdisc change ... netem delay`), B5 (cut with `ip link set down` and with `netem loss 100%`), B7; skew cannot be made with netem: run the client in a time namespace or with a clock-skew `LD_PRELOAD` shim, or leave skew to the simulator and the device | Same workloads through `probe` | Each metric within 20 % of the simulator's, or the difference is explained in the report | minutes, real time |
| B14 control-frame forgery | H17 | `crates/tresse-core/tests/sim/mod.rs` (`inject_to_pop`) | One path | One forged `PATH_ABANDON` body under a captured control header | Path state unchanged and the datagram counted as rejected | ms |

Workloads still missing from every harness, to add to `tresse_sim::app` (designed, not run): a
bursty QUIC-like sender (10-packet bursts every 10 ms, rate halving on > 2 % loss in 100 ms, +5 % per
second otherwise), a video sender with keyframes (a 30 KB burst every 2 s over a 1.5 Mbit/s stream),
and a bulk flow of class `Bulk` beside them. B3, B4 and B7 are repeated with them once they exist;
the thresholds above are for constant-rate flows.

## 6. Metrology

Principle: **one record format, produced by the core and the relay through a sink the caller owns**,
so the simulator, the Linux daemons and the phone emit byte-identical records for identical event
sequences. Text formats (JSON, Prometheus) and pcapng are renderings of those records or of counters
read at the same points.

### 6.1 The sink

```
// tresse-core, no_std, no alloc. Same pattern as `Stash` / `NoStash`.
pub trait Probe { fn record(&mut self, r: Record); }
pub struct NoProbe;                       // default type parameter: compiles to nothing
#[repr(C)] pub struct Record {            // 16 bytes, little-endian when stored
    pub t_us: u32,                        // `Instant::wire_us()` of the host that records
    pub kind: u8,                         // table below
    pub path: u8,                         // 0xFF: session-level
    pub a: u16,
    pub b: u32,
    pub c: u32,
}
pub struct Ring<const N: usize> { .. }    // overwrite-oldest, counts `dropped`; N = 4096 → 64 KiB
```

Cost in the core: one branch and a 16-byte store per event; no formatting, no clock read (time is the
`now` already passed in), no allocation. With `NoProbe` the calls disappear at compile time;
acceptance is the existing micro-benchmarks (`tresse-bench micro`) within ±2 %.

### 6.2 Events (records)

| `kind` | Name | Emitted at | `path` | `a` | `b` | `c` |
|---|---|---|---|---|---|---|
| 1 | `path_state` | `Path::evaluate`, on change (`path.rs:1192`) | id | from (4 bits) \| to (4 bits) \| reason << 8 | silence, µs | `owd_rel_us` |
| 2 | `path_sample` | every 100 ms per path, from `Session::on_timeout` | id | flags: app_limited, startup, draining, in_service(Stripe), has_stripe_room, pacing_ready; cycle phase << 8 | `bw_est_kbps` | `in_flight` bytes |
| 3 | `path_sample2` | same instant | id | `loss_q16 >> 4` | `srtt_us` | `min_rtt_us` |
| 4 | `path_sample3` | same instant | id | `rttvar_us / 16` | `owd_queue_us` (ours) | peer `relative_delay_us` |
| 5 | `path_sample4` | same instant | id | — | `stripe_window` bytes | `pacing_rate_kbps` |
| 6 | `bw_sample` | `Path::bandwidth_sample` | id | flags: app_limited, expired, fell, replaced | sample, kbit/s | estimate after |
| 7 | `owd_rebase` | `Path::update_owd`, rebase branch (`path.rs:913-919`) | id | — | old relative delay, µs | shift duration, ms |
| 8 | `sched_refuse` | `Session::stripe_ready` returning false, at most one per ms | 0xFF | backlog, KiB | per-path reason, 4 bits × 8 paths (0 chosen, 1 not in service, 2 window, 3 delay guard, 4 pace, 5 ECF wait, 6 probe budget) | sojourn of the head, µs |
| 9 | `ecf_wait` | `Session::ecf` returning `None` | slow id | fast id | backlog, bytes | `rtt_s − rtt_f`, µs |
| 10 | `loss` | `Path::on_status`, when `lost_n > 0` | id | lost count | acked count | flags: queue above `SPARE_QUEUE_US` at that time (congestive) or not |
| 11 | `reinject` | `Session::reinject` | new path | old path | `global_seq` | age, µs |
| 12 | `ingress_drop` | `FqCodel` (relay) | 0xFF | cause: 1 CoDel, 2 over limit, 3 flushed, 4 deadline | flow id | sojourn, µs |
| 13 | `fec` | `FecFlows` (relay) | 0xFF | event: 1 repair sent, 2 repair skipped (no spare), 3 held, 4 recovered, 5 repair useless (nothing missing), 6 unrecovered | flow id | sequence |
| 14 | `reorder` | reorder owner (proxy; `Receiver` in the simulator) | arrival path | event: 1 gap opened, 2 filled, 3 given up, 4 late, 5 forced | flow id (low 16 bits) \| seq << 16 | hold or lateness, µs |
| 15 | `host_pause` | `Session`, where `on_host_resume` is called | 0xFF | — | pause, µs | — |
| 16 | `probe` | `can_probe` / `can_shadow` sends, and future bandwidth probes | id | kind: 1 warm-up probe, 2 shadow copy, 3 rescue, 4 bandwidth probe | bytes | — |
| 17 | `underlay` | the driver or adapter (not the core): interface up, down, address change, socket error | id | event code \| errno << 8 | interface index | — |

`path_state` reason codes: 1 silence, 2 delay shift, 3 heard again, 4 delay settled, 5 standby
timeout, 6 close timeout, 7 abandoned by peer, 8 closed locally, 9 validated.

Rate: 4 sample records per path per 100 ms = 640 bytes/s per path; events add tens per second under
load (`sched_refuse` is rate-limited to 1 per ms, `ingress_drop` and `reorder` are the heavy ones and
can be masked by a 32-bit kind mask in the sink). A 64 KiB ring holds about 30 s at 3 paths under
load, minutes when idle.

### 6.3 Counters and gauges (names, units, where computed)

Per path, label `path`:

| Name | Unit | Type | Period | Source |
|---|---|---|---|---|
| `tresse_path_state` | enum 0–4 | gauge | on change + scrape | `Path::state` |
| `tresse_path_state_transitions_total{from,to,reason}` | 1 | counter | — | `path_state` records |
| `tresse_path_bw_est_kbps`, `tresse_path_bw_app_limited` | kbit/s, 0/1 | gauge | 100 ms | `Path::bandwidth_kbps`; new getter for the flag |
| `tresse_path_bw_sample_kbps` | kbit/s | histogram (log2 buckets 16 kbit/s–1 Gbit/s) | per status | `bandwidth_sample` |
| `tresse_path_rtt_us{stat=min\|srtt\|var\|last}` | µs | gauge | 100 ms | `Path::rtt`, new getter `min_rtt_us` |
| `tresse_path_owd_rel_us`, `tresse_path_owd_queue_us`, `tresse_path_owd_min_age_ms`, `tresse_path_peer_rel_delay_us` | µs, ms | gauge | 100 ms | `update_owd`; new getters for the age of `owd_min` and `peer_rel_delay_us` |
| `tresse_path_jitter_us` | µs | gauge | 100 ms | `owd_var_us` (new getter) |
| `tresse_path_sent_packets_total`, `_acked_`, `_lost_total{congestive}` | 1 | counter | — | `Path::counters`, `loss` records |
| `tresse_path_loss_ratio` | 1/65536 | gauge | 100 ms | `Path::loss_q16` |
| `tresse_path_in_flight_bytes`, `tresse_path_stripe_window_bytes`, `tresse_path_cwnd_bytes` | bytes | gauge | 100 ms | existing getters |
| `tresse_path_pacing_rate_kbps`, `tresse_path_pacing_phase` | kbit/s, 0–7 | gauge | 100 ms | `pacing_rate_kbps`; new getter |
| `tresse_path_refused_total{reason}` | 1 | counter | — | `sched_refuse` records |
| `tresse_path_ecf_wait_total`, `tresse_path_ecf_wait_us_total` | 1, µs | counter | — | `ecf_wait` records |
| `tresse_path_probe_bytes_total{kind}` | bytes | counter | — | `probe` records |
| `tresse_path_tx_bytes_total{class}`, `tresse_path_rx_bytes_total{class}` | bytes | counter | — | `Session::emit`, `Session::on_datagram` (new, 8 × u64 per path) |

Session and relay:

| Name | Unit | Type | Source |
|---|---|---|---|
| `tresse_ingress_sojourn_us` | µs | histogram, bounds 1, 2, 5, 10, 20, 50, 100, 200, 500, 1000, 2000 ms | `FqCodel::do_dequeue` (`fq_codel.rs:238`) |
| `tresse_ingress_bytes`, `tresse_ingress_flows` | bytes, 1 | gauge | `FqCodel::bytes` |
| `tresse_ingress_drops_total{cause=codel\|overlimit\|flushed\|deadline}` | 1 | counter | `FqCodelStats`, already there except `deadline` |
| `tresse_fec_frames_total{event=protected\|repair_tx\|repair_skipped\|repair_rx\|recovered\|useless\|unrecovered\|unprotected}` | 1 | counter | `FecStats` (`fec.rs:98-117`); `useless` = repairs received that gave nothing back (today `repairs_rx − recovered` minus pending, to count explicitly) |
| `tresse_reorder_depth`, `tresse_reorder_wait_us` | 1, µs | gauge per flow, exported as max over flows | `Reorder::held`, `wait_us` |
| `tresse_reorder_hold_us` | µs | histogram, same bounds as sojourn | new in `Reorder::push` / `pop`: hold time of each datagram released; this is the head-of-line delay |
| `tresse_reorder_events_total{event=in_order\|reordered\|skipped\|late\|forced}` | 1 | counter | `ReorderStats` |
| `tresse_reinjected_total`, `tresse_reinject_age_us` | 1, µs histogram | counter, histogram | `Session::reinjected`, `reinject` records |
| `tresse_class_bytes_total{class,dir=tx\|rx\|delivered}` | bytes | counter | goodput per class = rate of `delivered` |
| `tresse_dedup_duplicates_total{class}` | 1 | counter | `Dedup` |
| `tresse_host_pause_us_total` | µs | counter | `host_pause` records |

Histograms in the relay use fixed arrays of `u32` (12 buckets), no allocation.

### 6.4 Underlay failure timeline

Derived offline from the records of **both ends** (each end records in its own clock; the pair is
aligned with the echo of `PATH_STATUS`: `echo_ts_us`, `echo_delay_us` give the offset to within half
the RTT asymmetry, and its slope gives the skew, which is how H6 is observed in the field).

| Instant | Definition | Record |
|---|---|---|
| `t_fail` | Last datagram received on the path before a gap longer than `suspect_after`, or the `underlay` event if the OS reported one, or the scheduled cut in the simulator | last rx before `path_state`, `underlay` |
| `t_detect` | `Active → Suspect` at each end, with its reason | `path_state` |
| `t_reroute` | First striped or Rt datagram of the affected flows sent on another path after `t_detect`; first `reinject` | `reinject`, per-path tx counters |
| `t_recover` | First 100 ms window in which per-class delivered bytes are ≥ 90 % of the 1 s before `t_fail` | `path_sample`, class counters |
| `t_back` | `→ Active` of the failed path; then first window where it carries ≥ 50 % of its former share | `path_state`, tx counters |

Reported per failure: `detect_gap = t_detect − t_fail`, `reroute_gap`, `recover_gap`, datagrams lost
per class in `[t_fail, t_recover]`, and the largest inter-arrival gap of class `Rt` at the receiver
(`sim::World::max_gap_at_pop` does this in the core's test harness today). A report is one row per
failure; `tresse-bench report` renders it.

### 6.5 Export formats

1. **Binary event log** (driver, FFI, simulator). File = header `"TRSSLOG1"`, `u32` record size (16),
   `u32` session id, `u8` role, `u64` wall-clock µs at the first record (not used by replay), then
   records. The driver drains the ring every 200 ms into a bounded file or a Unix socket; over FFI,
   `tresse_trace_drain(buf, len) -> written` (the app decides where it goes) and
   `tresse_trace_mask(u32)`.
2. **JSON** (`tresse-ctl stats --json`, and the existing `status_json` of `crates/tresse-ffi/src/lib.rs:439`):
   one object per scrape with the gauges and counters of 6.3 under the same names without the
   `tresse_` prefix. `PathInfo` (`crates/tresse-io/src/driver.rs:98`) gains `min_rtt`, `rttvar`,
   `owd_queue_us`, `peer_rel_delay_us`, `pacing_rate_kbps`, `bw_app_limited`, `cwnd`, `refused` by
   reason.
3. **Prometheus text** from `tresse-pop` and `tresse-client` only (not the phone): a `/metrics`
   endpoint on the control socket, labels `session`, `path`, `class`. A new dependency would need
   agreement; the text format is simple enough to write by hand.
4. **pcapng of outer datagrams.** Written by the driver (`--capture file`, or FFI) and by the
   simulator (`World::capture(path)`), never by the core.
   - One Interface Description Block per path and direction-neutral: `if_name` = `path<N>`,
     `if_description` = OS interface name, `if_tsresol` = 6, link type `LINKTYPE_USER0` (147): the
     packet data is the tresse datagram itself, no fabricated IP header.
   - One Enhanced Packet Block per datagram. `epb_flags` bits 0–1: 1 inbound, 2 outbound. Captured
     length: the whole datagram for `Control` (frames are in clear and are the feedback), the header
     only (32 or 24 bytes) for `Data` and `Compact`; original length kept. No payload byte of user
     traffic is ever written.
   - Path id, class, `global_seq`, `path_seq`, `ts_tx_us` and flow label are **already in the clear
     header**; nothing needs decrypting and no comment is needed for them. `opt_comment` carries only
     what the wire does not: on outbound data `sojourn_us=<n> reason=<why this path>`; for compact
     headers the expanded `path_seq` and `global_seq`.
   - The simulator stamps packets with simulated time, so a simulated and a real capture open the
     same way.
   - Real captures taken with `tcpdump` (Ethernet/IP/UDP) work with the same dissector through
     "Decode As" or a registered UDP port.
5. **Wireshark Lua dissector**, `tools/wireshark/tresse.lua` (new file, about 150 lines):

```lua
local p = Proto("tresse", "tresse multipath tunnel")
local f = p.fields
f.version  = ProtoField.uint8 ("tresse.version", "Version", base.DEC, nil, 0xF0)
f.kind     = ProtoField.uint8 ("tresse.kind", "Kind", base.DEC,
               {[0]="Data",[1]="Control",[2]="Compact",[3]="Hop"}, 0x0F)
f.flags    = ProtoField.uint8 ("tresse.flags", "Flags", base.HEX)
f.f_prot   = ProtoField.bool  ("tresse.flags.already_protected", "Already protected", 8, nil, 0x01)
f.f_dup    = ProtoField.bool  ("tresse.flags.duplicate", "Duplicate", 8, nil, 0x02)
f.f_probe  = ProtoField.bool  ("tresse.flags.probe", "Probe", 8, nil, 0x04)
f.f_phase  = ProtoField.bool  ("tresse.flags.key_phase", "Key phase", 8, nil, 0x08)
f.path     = ProtoField.uint8 ("tresse.path_id", "Path")
f.class    = ProtoField.uint8 ("tresse.class", "Class", base.DEC,
               {[0]="Ctrl",[1]="Rt",[2]="Bulk",[3]="Stripe"})
f.session  = ProtoField.uint32("tresse.session_id", "Session", base.HEX)
f.pseq     = ProtoField.uint32("tresse.path_seq", "Path sequence")
f.gseq     = ProtoField.uint32("tresse.global_seq", "Global sequence")
f.ts       = ProtoField.uint32("tresse.ts_tx_us", "Transmit timestamp (us)")
f.label    = ProtoField.uint16("tresse.flow_label", "Flow label", base.HEX)
f.frag     = ProtoField.uint8 ("tresse.frag", "Fragment", base.HEX)
f.ptype    = ProtoField.uint8 ("tresse.payload_type", "Payload type", base.DEC,
               {[0]="None",[1]="IP",[2]="WireGuard",[3]="Ethernet",[4]="tresse",
                [5]="Stream",[6]="Stream (clear)",[7]="Datagram",[8]="Datagram (clear)"})
f.mac      = ProtoField.bytes ("tresse.header_mac", "Header MAC")
f.ftype    = ProtoField.uint8 ("tresse.frame.type", "Frame type", base.HEX)
f.flen     = ProtoField.uint16("tresse.frame.len", "Frame length")
f.st_path  = ProtoField.uint8 ("tresse.status.path_id", "Status: path")
f.st_larg  = ProtoField.uint32("tresse.status.largest", "Status: largest acknowledged")
f.st_first = ProtoField.uint32("tresse.status.first_range", "Status: first range")
f.st_cnt   = ProtoField.uint8 ("tresse.status.ranges", "Status: more ranges")
f.st_rcvd  = ProtoField.uint32("tresse.status.received", "Status: packets received")
f.st_echo  = ProtoField.uint32("tresse.status.echo_ts_us", "Status: echoed timestamp")
f.st_hold  = ProtoField.uint32("tresse.status.echo_delay_us", "Status: echo delay (us)")
f.st_rate  = ProtoField.uint32("tresse.status.delivery_rate_kbps", "Status: delivery rate (kbit/s)")
f.st_owd   = ProtoField.int32 ("tresse.status.relative_delay_us", "Status: relative delay (us)")

function p.dissector(buf, pinfo, tree)
  if buf:len() < 24 then return 0 end
  local kind = buf(0,1):bitfield(4,4)
  if buf(0,1):bitfield(0,4) ~= 1 or kind > 3 then return 0 end
  pinfo.cols.protocol = "tresse"
  local t = tree:add(p, buf())
  t:add(f.version, buf(0,1)); t:add(f.kind, buf(0,1))
  if kind == 3 then return buf:len() end            -- hop envelope: 24 bytes, then an inner packet
  local fl = t:add(f.flags, buf(1,1))
  fl:add(f.f_prot, buf(1,1)); fl:add(f.f_dup, buf(1,1))
  fl:add(f.f_probe, buf(1,1)); fl:add(f.f_phase, buf(1,1))
  t:add(f.path, buf(2,1))
  if kind == 2 then                                   -- compact, 24 bytes
    t:add(f.class, buf(3,1), buf(3,1):bitfield(0,4))
    t:add(f.ptype, buf(3,1), buf(3,1):bitfield(4,4))
    t:add(f.session, buf(4,4))
    t:add(f.pseq, buf(8,2)); t:add(f.gseq, buf(10,2))
    t:add(f.ts, buf(12,2), buf(12,2):uint() * 128)    -- units of 128 us, low 16 bits
    t:add(f.label, buf(14,2)); t:add(f.mac, buf(16,8))
    pinfo.cols.info = string.format("Compact path=%d pseq16=%d gseq16=%d",
      buf(2,1):uint(), buf(8,2):uint(), buf(10,2):uint())
    return buf:len()
  end
  if buf:len() < 32 then return 0 end
  t:add(f.class, buf(3,1)); t:add(f.session, buf(4,4))
  t:add(f.pseq, buf(8,4)); t:add(f.gseq, buf(12,4)); t:add(f.ts, buf(16,4))
  t:add(f.label, buf(20,2)); t:add(f.frag, buf(22,1)); t:add(f.ptype, buf(23,1))
  t:add(f.mac, buf(24,8))
  pinfo.cols.info = string.format("%s path=%d class=%d pseq=%d gseq=%d",
    kind == 1 and "Control" or "Data", buf(2,1):uint(), buf(3,1):uint(),
    buf(8,4):uint(), buf(12,4):uint())
  if kind == 1 then                                   -- frames: type u8, length u16, body
    local o = 32
    while o + 3 <= buf:len() do
      local ty, len = buf(o,1):uint(), buf(o+1,2):uint()
      if o + 3 + len > buf:len() then break end
      local ft = t:add(buf(o, 3 + len), string.format("Frame 0x%02x", ty))
      ft:add(f.ftype, buf(o,1)); ft:add(f.flen, buf(o+1,2))
      if ty == 0x03 and len >= 30 then               -- PATH_STATUS
        local b = o + 3
        ft:add(f.st_path, buf(b,1)); ft:add(f.st_larg, buf(b+1,4))
        ft:add(f.st_first, buf(b+5,4)); ft:add(f.st_cnt, buf(b+9,1))
        local q = b + 10 + 8 * buf(b+9,1):uint()      -- each further range: gap u32, len u32
        if q + 20 <= o + 3 + len then
          ft:add(f.st_rcvd, buf(q,4)); ft:add(f.st_echo, buf(q+4,4)); ft:add(f.st_hold, buf(q+8,4))
          ft:add(f.st_rate, buf(q+12,4)); ft:add(f.st_owd, buf(q+16,4))
        end
      end
      o = o + 3 + len
    end
  end
  return buf:len()
end
DissectorTable.get("wtap_encap"):add(wtap.USER0, p)   -- captures written by tresse and the simulator
DissectorTable.get("udp.port"):add_for_decode_as(p)   -- captures taken with tcpdump
```

   Field offsets are those of `crates/tresse-proto/src/header.rs` (`Header::encode`,
   `CompactHeader::encode`) and `frame.rs` (`PathStatus` encoding at lines 436-449). The other frame
   types (0x01, 0x02, 0x09, 0x0A, 0x0B…) are added the same way. I wrote this dissector from the
   codec; it was **not run in Wireshark**: its acceptance test is `tshark -X lua_script:tresse.lua -r`
   on a capture produced by the simulator, comparing `tresse.path_seq` of every packet with the
   simulator's own list. With it, per-path loss, reordering, one-way delay variation
   (`frame.time − tresse.ts_tx_us`) and the peer's reported rate are plain Wireshark I/O graphs.

### 6.6 Same metrics in the simulator, on Linux and on a phone

| | Simulator | Linux (netem bench, daemons) | iPhone extension |
|---|---|---|---|
| Sink | `Ring` drained after every event into a `Vec`; tests query it (`w.trace(host)`) | `Ring` of 4096 records per session in `tresse-io`'s driver, drained every 200 ms to a file or socket | `Ring` of 4096 records (64 KiB, allocated once at start), drained by the app through `tresse_trace_drain`; written to the app group container, capped at 8 MiB with rotation |
| Clock | simulated `Instant` | driver's monotonic `Instant` | same driver code |
| Text metrics | not needed | JSON by `tresse-ctl`, Prometheus on the PoP | `status_json` only, on request from the app |
| pcapng | `World::capture`, headers only | driver `--capture`, or `tcpdump` | headers only, off by default, cap 4 MiB; a 32-byte header at 1000 pps is 60 KiB/s with block overhead, so about one minute |
| Ground truth | `LinkStats`, scheduled cuts, link queue | `tc -s qdisc`, interface counters, `probe` | none: the PoP's log of the same session is the other half |
| Memory | free | free | ring 64 KiB + histograms < 1 KiB + capture buffer 64 KiB: under 0.3 % of the 50 MiB ceiling; no growth with time |

**Replay of a field trace in the simulator.** Two inputs are extracted from a pair of logs (phone and
PoP) of the same session:

1. *Workload*: per class and flow, arrival instants and sizes of payloads handed to the engine
   (`tresse_class_bytes_total` deltas give a 100 ms approximation; exact replay needs a record
   kind 18 `ingress_arrival {a: len, b: flow, c: class}`, masked by default because it is one record
   per datagram).
2. *Links*: per path and direction, in 100 ms steps: delivered rate when the path was limited
   (a lower bound of capacity otherwise), base one-way delay from the receiver's offset series
   corrected for the skew slope, loss ratio from `loss` records and header captures, outages from
   `path_state` and `underlay`. These become `LinkSpec::steps` plus a loss schedule.

Replay then runs the recorded workload over the reconstructed links and compares the simulated event
log with the recorded one: per-path share within 10 points, state transitions within ±200 ms, p95
latency within 25 %. Limits to state plainly: capacity is only observed when the path was loaded
(under-used paths give lower bounds), and queue depth of the real bottleneck is unknown (assumed
60 ms, to be swept). `bench/traces/train.csv` exists; I did not examine its format.

## 7. Plan

Branch names follow `CLAUDE.md`. Each row is one small pull request and needs its line in
`ROADMAP.md`. "First" means before any on-device iPhone test: the device adds unknowns (radio, clock,
extension scheduling) that cannot be told apart from H1, H2, H6, H7 without the log.

| Order | Branch | Content | Acceptance |
|---|---|---|---|
| 1 | `feat/sim-scenarios` (S1) | `LinkSpec::steps`, per-direction rates, `WorldConfig::skew_ppm`, `Timeline` sampler, latency percentiles; benches B1, B2, B3, B5, B6, B7, B8 added as tests that **assert today's failing numbers are reproduced** and are marked as expected failures of their target thresholds (the report lists target against measured) | Each bench replays bit-identically twice; the numbers of section 4 are reproduced within 1 % (they come from scratch copies, so a difference must be explained); report `docs/reports/network-core-baseline.md` |
| 2 | `feat/trace-core` (M1) | `Probe`, `Record`, `Ring`, `NoProbe`; records 1–10, 15, 16 in `tresse-core`; 12–14 in `tresse-relay` and the proxy; the simulator's sink; new getters of 6.3 | `tresse-bench micro` within ±2 % with `NoProbe`; identical log bytes for identical seeds; B4's gate percentages computed from `sched_refuse` and `ecf_wait` alone match section 4 within 5 points |
| 3 | `fix/delay-baseline` | H6 and H7: the stripe guard and the rebase share one baseline rule that cannot leave a dead band, with ageing of `owd_min` and a skew bound. The rule comes from the literature the first review cites (LEDBAT++ base-delay history, the RTT-inflation bound), not from a new constant | B1: 0 s under 90 % at ±50, ±100, ±500 ppm; B2: at most 500 ms under 10 % for every step size; B12 unchanged |
| 4 | `fix/app-limited-accounting` | H1, H3, H4, H13: limited = refused for window or pace on that path; two-bucket maximum; control packets excluded from the delivery rate, or a floor; `app_limited_until` | B3 thresholds; B9; B5's survivor estimate never under 50 % of its last link-limited value; B12 unchanged |
| 5 | `fix/ecf-rate` | H2: ECF's drain time from the pacing rate; H10: minimum relative delay in the status if the wire format allows it in this PR, else with `feat/status-v2` | B4: free-but-unused ≤ 10 %, sojourn p95 ≤ 60 ms at ≤ 90 % load; B3 echo on/off within 1 point, or H12 documented with the log as still open |
| 6 | `feat/pcap-export` (M2) | pcapng writer in `tresse-io` and `tresse-sim`, `tools/wireshark/tresse.lua`, the forgery test B14 (and its fix if H17 holds, as its own `fix/` branch) | `tshark` with the dissector reads a simulator capture; every `path_seq` matches; no user payload byte in the file (test) |
| 7 | `feat/metrics-export` (M3) | JSON and Prometheus renderings, `PathInfo` additions, `tresse_trace_drain` / `tresse_trace_mask` in `tresse-ffi`, failure timeline in `tresse-bench report` | Same scenario in the simulator and on the netem bench gives the same metric names; B13 run and reported; ring and capture memory measured under 256 KiB in `scripts/ffi-smoke.sh` |
| — | iPhone tests start here | | Each device session produces a phone log, a PoP log and the timeline report |
| 8 | `feat/ingress-deadline` | H9: sojourn bound, limit in time | B7 |
| 9 | `feat/reorder-fast-loss` | H11, H16 | B8; micro-benchmark |
| 10 | `feat/trace-replay` (M4) | Record 18, extraction of workload and links, replay comparison | A simulator-made log replays to itself within the tolerances of 6.6; then the first device log |
| later | `fix/failure-by-silence`, `feat/status-v2`, `feat/path-probe`, `feat/path-budget`, min RTT (H14), repairs (H15) | As in the first review, re-ordered by H8 and H5: measure again after rows 3–5, which change their baselines | Their own benches (B6, B10, B11, B12) |

What can wait, and why: the single-budget rewrite (first review's PR C) and "failure by silence only"
change the most code for gains I could not measure today (H8); min RTT ageing moved the window by
13 %; ECN, BLUE and reorder feedback frames are after v1 as the first review says. Rows 6 and 7 could
be swapped with rows 3–5 if a device test is urgent; rows 1 and 2 cannot.

## 8. What I could not verify

- Any behaviour on real radio links, real phones or under real clock skew; the skew values are
  assumptions, the mechanism is measured.
- H2's reading of "free" time as ECF waits (inferred from path state, not from ECF's own decisions).
- H4 and H5 causes (no counterfactual run); H12 (no explanation).
- H13, H14 (beyond one number), H15, H16, H17: designed only. H17 in particular rests on reading
  `mac.rs` and `Session::emit`; a protection elsewhere would refute it.
- The Lua dissector was written from the codec and not executed.
- The first review's literature claims were not re-read; this sheet tests its claims about tresse only.
- `crates/tresse-bench` netem scenarios and `bench/run.sh` were located, not run (they need
  privileges and real time). BRIEF.md and the ADRs were consulted only where a claim depended on them
  (ADR 0021's result table, the iOS memory ceiling), not read end to end.
