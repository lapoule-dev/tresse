# Mechanism interaction matrix

Date: 2026-12-16. Status: **framing**, nothing run. Companion of `network-core-architecture.md` and
`network-core-hypotheses.md`, which judge each mechanism alone; this sheet is about how they act on
each other.

## Question

Main carries about forty mechanisms (path judgement, standby, warm-up, host-pause detection,
re-evaluation, classes, ECF, queue guard, per-path window, pacing, FQ-CoDel ingress, app-limited
samples, stream credit, reinjection stash, FEC, deduplication, reorder buffers, fragment reassembly,
proxy, relay). Each was tuned and tested alone. Several read a signal that another one writes. The
defects found so far (H1, H6, H7, H10 in `network-core-hypotheses.md`) are all of this kind: one
mechanism's output, read as a measurement by another.

## Hypothesis

H-INT-1. Most of the remaining field defects will come from couplings, not from single mechanisms.
An explicit matrix of who reads and who writes each signal finds the loops before a bench does.

H-INT-2. A few mechanisms bring no measurable gain once the others are present (the reinjection
report already shows no measurable difference). Removing them lowers risk at no cost.

## Method

1. **Signal inventory.** List every shared signal and its single writer: per-path delivery rate,
   minimum RTT, relative one-way delay, loss count, path state (`Active`, `Suspect`, `Standby`),
   window room, stripe room, ingress queue depth, stream credit, FEC repair count, reorder buffer
   occupancy. Code references for each.
2. **Matrix.** Rows are mechanisms, columns are signals; cell = R (reads), W (writes), RW. A signal
   with two writers is a defect to fix first.
3. **Loops.** From the matrix, draw the directed graph mechanism → signal → mechanism and list its
   cycles. For each cycle, state its sign (does it amplify or damp?) and its time constant. Known
   candidates:
   - ECF wait → app-limited flag → low rate sample → lower estimate → more ECF waits (H1, H2);
   - delay shift → stripe room refused → fewer striped packets → fewer samples → stale delay
     baseline (H6, H7);
   - loss → reinjection + FEC repair + stream resend on the same deficit → extra load → more loss;
   - shadow copies and probes → extra load on a weak path → suspect → standby → no samples;
   - FQ-CoDel drop → app-limited or loss signal → scheduler moves traffic → queue moves.
4. **Ablation.** In `tresse-sim`, on the scenario set of `docs/reports/simulator.md`, switch each
   mechanism off one at a time (a config flag per mechanism, default on). Measure goodput, p99
   delay of RT, stream completion time, bytes sent per byte delivered. Seeds: at least 20 per cell.
5. **Pairwise interaction.** For the pairs that share a loop, run the 2×2 (both on, each alone,
   both off) and estimate the interaction term.

## Success criteria

- Every shared signal has exactly one writer, or the second writer is documented and justified.
- Every cycle in the graph has a stated damping (hysteresis, minimum dwell, budget) or is broken.
- Each mechanism either shows a gain whose confidence interval excludes zero in at least one
  scenario it targets, or is proposed for removal.

## Decision

Pending. Expected output: a table in this sheet, one ADR per mechanism removed or merged, and the
per-mechanism flags kept in the simulator so the ablation can be rerun after each change.

## Sources

Cited from prior knowledge, not re-read for this sheet.

- R. Kohavi et al., *Controlled experiments on the web: survey and practical guide*, Data Mining and
  Knowledge Discovery, 2009 (interaction effects, factorial designs).
- D. C. Montgomery, *Design and Analysis of Experiments*, Wiley (2^k factorial designs).
- `docs/research/network-core-hypotheses.md` (couplings H1, H2, H6, H7, H10).
- `docs/reports/reinjection.md` (no measurable gain).
