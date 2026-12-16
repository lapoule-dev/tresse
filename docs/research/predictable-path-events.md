# Predictable path events: a generic predictor, Starlink and cellular as first case

Date: 2026-12-16. Status: **framing**, nothing run.

## Question

Some disruptions of a path can be predicted. Starlink reallocates satellites on a global schedule
every 15 s. A cellular radio returns to idle after a fixed inactivity time and delays the next
packet. A train passes the same tunnels on the same route. Cells are congested at the same hours.
Today tresse only reacts: it learns of each event after the fact, judges the path, then recovers.

Can one generic mechanism learn such patterns per path, without knowing the link type, and use them
to protect real-time traffic just before the event? The aim is not a Starlink special case: other
satellite constellations, other radios and other routes must be handled by the same code.

## The generic mechanism

### 1. Events

Every path keeps a bounded ring of **events**, written by the per-path estimator
(`decision-model-safety.md`):
- a delay step (change detection on one-way delay);
- a loss burst;
- a rate drop;
- an outage (silence).

Each event has a timestamp, a kind, a duration and a magnitude. The ring is fixed-size (const
generic, ADR 0003); nothing in it identifies a place unless the position predictor below is
enabled.

### 2. Predictors

Every predictor reads the ring and outputs **risk windows**: a start, an end, the kinds expected, and
a confidence.

| Predictor | Learns | Example | Method |
|---|---|---|---|
| **Periodic** | A period and a phase | Starlink 15 s; other LEO constellations, whatever their period | Histogram of the gaps between events over a bounded set of candidate periods (1–120 s), then epoch folding. Confidence is the concentration of the phases, with a Rayleigh test. |
| **State-triggered** | A delay that follows a known local state | Cellular radio promotion after N s of idle; Wi-Fi power save | Condition the event rate on time since the last packet sent on the path. The action can also be preventive: one small keep-alive packet before the idle timer, within the budget. |
| **Place-triggered** (opt-in) | Events tied to a position | Tunnels and dead zones on a repeated route | Coarse cells (geohash) holding event counts, **stored locally only**, never sent. Off by default. |
| **Time-of-day** | Recurring congestion | Commuter peak on a cell | Event rate per hour bucket, decayed over days. |

The link-type classifier (`link-type-inference.md`) may seed a predictor with a **prior**: for
example a 15 s period when the path is recognised as Starlink. The prior only shortens learning. A
predictor must reach its confidence threshold from observed events alone, and a prior that the
events contradict is dropped.

### 3. Actions in a risk window

Every action is bounded by the global redundancy budget.

1. Duplicate real-time traffic onto another path, preferably an uncorrelated one, from a lead time
   before the window to its end.
2. Stop sending new striped data to the path at risk. Data already in flight stays.
3. Do not count events inside the window as a path failure. Freeze the path's rate and minimum-delay
   estimates across the window, so they are not polluted.
4. After the window, resume at once. There is no warm-up when the path behaved as predicted.

### 4. Safety

- A predictor only **biases** decisions. It never declares a path failed or closes it. Silence
  judgement is unchanged.
- Each predictor scores itself: the share of its windows that held an event (hits) against events
  outside any window (misses). Confidence decays on misses. Below a threshold the predictor is
  silent.
- A predictor whose windows cover more than a set share of time (for example 20 %) is switched off,
  because it is predicting noise.
- The never-worse supervisor (`decision-model-safety.md`) compares against a shadow run with the
  predictors off.
- Every predictor has a configuration switch. All of it is integer arithmetic, with no allocation
  and fixed capacities.

## First case: Starlink and cellular

Why this pair:
- Their failures are uncorrelated: an obstructed sky against cell coverage.
- Their uplinks complement each other: Starlink's uplink is low.
- Cellular data is often metered: backup plus real-time duplication only, `metered = true`
  (ADR 0015).

The mechanism depends on fixes listed in `network-core-hypotheses.md`:
- **H7**: a lasting delay step of 30–60 ms blocks striping. Starlink reallocations produce steps of
  that size. This must be fixed first, by change detection on delay.
- **H11**: every real loss holds the flow for the path delay gap. Starlink's short losses come in
  bursts.

## Hypotheses

- **H-PRED-1.** On Starlink traces, the periodic predictor finds the 15 s period with a stable
  phase within 4 periods (60 s), without any prior.
- **H-PRED-2.** Duplicating real-time traffic in the risk windows cuts real-time deadline misses
  around reallocations by at least half, for at most 5 % extra bytes on the other path.
- **H-PRED-3.** On traces without any periodicity (cellular, Wi-Fi, wired), the predictor stays
  silent. Its windows cover less than 1 % of time.
- **H-PRED-4.** The state-triggered predictor cuts the first-packet delay after idle on cellular,
  with a keep-alive whose cost is stated in bytes per hour.

## Method

1. **Traces.**
   - A Starlink dish, ideally a Mini in motion, and a cellular modem on the same vehicle, on a
     route through forest, villages and a town.
   - Logged on both paths: RTT, loss, rate and wall-clock time. Wall-clock time lets the
     reallocation instants reported in the literature be checked against ours.
   - Further traces for the other predictors: cellular after idle, and a repeated train route for
     the place predictor.
2. **Replay** in `tresse-sim`, with each predictor on and off. N ≥ 20 seeds per case, median and
   IQR (`bench-statistics-baselines.md`).
3. **Baselines:**
   - WireGuard with failover;
   - Speedify;
   - Peplink, if accessible;
   - tresse without predictors.
4. **Demonstration:** a video call along the route, with the counts of freezes and of lost seconds
   shown on screen.

## Success criteria

- H-PRED-1 to H-PRED-3 hold on the recorded traces.
- No scenario is worse with the predictors on, on any metric beyond noise.
- A path type not foreseen when the code was written is learned without code change. This is
  checked with a synthetic periodic disruption of a different period, for example 7 s or 40 s.

## Decision

Pending. Order:
1. Fix H7 and H11.
2. Build the event ring and the self-scoring.
3. Periodic predictor.
4. State-triggered predictor.
5. Place-triggered predictor, later and opt-in.

## Sources

Cited from prior knowledge, not re-read for this sheet.

- N. Mohan et al., *A multifaceted look at Starlink performance*, The Web Conference 2024
  (15 s reallocation period).
- H. B. Tanveer et al., *Making sense of constellations: methodologies for understanding Starlink's
  scheduling algorithms*, 2023 (global scheduler, fixed second offsets in each minute; offsets to be
  checked on our traces).
- D. A. Leahy et al., *On searches for pulsed emission with application to four globular cluster
  X-ray sources*, Astrophysical Journal, 1983 (epoch folding).
- K. V. Mardia, P. E. Jupp, *Directional Statistics*, Wiley, 2000 (Rayleigh test, phase
  concentration).
- J. Huang et al., MobiSys 2012 (LTE radio state promotion delay).
- A. Schulman et al., *Bartendr: a practical approach to energy-aware cellular data scheduling*,
  MobiCom 2010 (predicting signal strength from location along a route).
