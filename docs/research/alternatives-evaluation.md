# Evaluation of the alternatives review, and what was taken now

Date: 2026-12-14. Follow-up to the literature review on branch
`feat/research-alternatives` (`docs/research/alternatives-recent-prs.md`).
That review was written against the work-in-progress `feat/striping`, which
the streams of PR 10b (ADR 0009) have since replaced. This sheet:

- says, for each recommendation, where it stands now;
- reports the experiments run in the three-mobile-link simulator;
- records what was adopted.

## Method

Each variant ran on 16 runs:

- 8 seeds × upload and download;
- three unstable mobile links over 40 s, with a 3 s blackout of all links;
- `cargo test -p tresse-stream --release --test mobile -- --ignored --nocapture`.

**The new stall metric.** The previous report gave only the longest stall
per run. That figure depends on one event, so it is noisy. The matrix now
also counts the stalls longer than 200 ms and their total duration.

This change shows something the longest stall had hidden:

- every variant has 20–30 such stalls per 40 s run, adding up to 6–9 s;
- most last 200–300 ms, which is the time to repair one lost payload at the
  head of the stream, at the RTTs of the simulated cells (100–200 ms with
  queueing);
- they cluster around handovers and outages.

## Results

| Variant | Efficiency (mean / min) | Longest stall | Stalls > 200 ms per run | Stalled per run |
|---|---|---|---|---|
| Before (commit 5f43140) | 75 % / 69 % | 847 ms | 25.4 | 7159 ms |
| Slowed paths kept in use (rejected) | 76 % / 71 % | 1058 ms | 27.4 | 8265 ms |
| Fixes 1–2 below, no urgent copy | 76 % / 72 % | 838 ms | 25.1 | 7333 ms |
| + urgent copy of the head resend, 2 s window | 76 % / 71 % | 1022 ms | 23.0 | 6457 ms |
| **+ 1 s bandwidth window (adopted)** | 76 % / 71 % | 990 ms | 22.6 | **6176 ms** |
| Same, 500 ms bandwidth window | 75 % / 68 % | 732 ms | 21.6 | 5966 ms |
| Same, no drop following | 79 % / 75 % | 743 ms | 27.4 | 7666 ms |
| Same, no probing | 73 % / 67 % | 1362 ms | 23.7 | 6763 ms |

**Net effect of what was adopted:** stall time −14 % (7159 → 6176 ms per
run), efficiency +1 point, worst-case efficiency +2 points. The longest
single stall moves within noise (847 → 990 ms).

## Recommendations of the review, one by one

### Adopted now

**Reinjection of head-of-line bytes (§5, XLINK).** Partly adopted, in its
cheapest form.

- A payload that resends the head of a stream is *urgent*
  (`Transmit::urgent`).
- `Session::send_tagged_urgent` sends it on the earliest path and a copy on
  the next path with room. The receiver keeps the first copy by
  `global_seq`.
- A second loss of the head therefore no longer costs another round trip.
- Measured: −11 % stall time, no cost in efficiency. Redundancy is limited
  to head resends.
- Not adopted: reinjection *before* the loss is declared (on a timer, as
  XLINK does from the playback buffer). At these RTTs, loss detection
  (9/8 smoothed RTT after a later acknowledgement) is already close to the
  earliest moment a timer could act. The remaining gain lies in redundancy
  ahead of loss, which belongs to the parity work of PR 10f.

**Shorter bandwidth window (§1).** Adopted: 2 s → 1 s.

- 1 s: −4 % stall time, efficiency unchanged.
- 500 ms: −8 % stall time, but the worst run loses 3 points of efficiency.
- The window applies to every path, not only cellular ones. On stable links
  the maximum filter is barely affected.
- Not re-measured: the `netem` bench of the bulk window (gate B). It must be
  re-run before the PR leaves draft.

**RFC 6479 (§7).** Cited in `dedup.rs`.

### Already covered by 10b

- **"Fast-down" path of the bandwidth estimate (§1).** This is the drop
  following of ADR 0009. It trades about 3 points of efficiency for fewer
  stalls: 7666 → 6176 ms per run.
- **The TCP proxy as the structural answer (§2).** This is 10c, and the
  streams are its base.
- **Gate striping on stability, fall back to pinning (§5).** Superseded:
  streams repair losses and order bytes by offset, so there is no reorder
  buffer to bound. "Never worse than the best single path" is a test
  criterion, and it is met on every run.

### Rejected after measurement

**Keeping a "slowed" path in use.** This is not in the review; the trace of
the longest stall suggested it.

- A path made suspect by a delay jump (a handover) still receives feedback.
- The idea was to keep it for tagged payloads and not give back what it
  carries.
- Measured: +13 % stall time against the same code without it. The delayed
  path holds the head of the stream for its whole delay jump; giving the
  data back and resending it elsewhere is faster.
- Removed from the code.

### Found while testing, fixed

1. **Stale in-flight records after an outage.** When a path returned to
   service, records from before the outage stayed counted in flight. They
   filled the probe budget (16 KiB), so the path received neither probes nor
   shadow copies: 450 ms lost in one traced case. They are now dropped on
   return.
2. **Probing a warming path only when no path was usable.** A path back in
   service now always gets its small probe of real data. Earliest arrival
   decides whether it is worth it.

Together, these two make the variant without probing almost as good as the
default (6763 against 6176 ms). Before, it was much worse (10724 ms).

### Not now: later PRs or research sheets

| Item of the review | Where |
|---|---|
| ECN read on the outer path, CE marking with a sojourn-time AQM (§1, §2) | PR 10e |
| UDP GSO/GRO and TUN offload before `mmsg` and sharding (§8) | With the PoP per-core work (10c), which the profiling report already left open. `quinn-udp` would be a new dependency, to agree first |
| Adaptive reordering window, RACK style (§3) | Not needed by the streams. Each path keeps its own sequence numbers, so cross-path reordering never reads as loss. To revisit if per-path jitter shows false losses on real traces |
| Streaming-code parity for video (§6, Tambur) | PR 10f. It is also the next lever for the head-of-line stalls measured here |
| Real cellular traces, replay, position logging (§4, research sheet 1) | Before tuning further: every result above comes from a synthetic model |
| Kalman-style estimator (BBR-S), learned tuning (§1) | Research, after real traces |
| rtnetlink for tethered phones; "unknown carrier" treated as correlated (§9) | Linux client as a product; the carrier point deserves a fix with the duplication work of 10f |

## Caveats

- Everything here is simulated, with a synthetic mobile model. The ranking
  of variants may change on real traces.
- Differences of a few per cent between variants are within the variation
  across seeds.
- The review flags some of its own citations as unverified (dates of
  RFC 10069 and of the BBR draft). Nothing adopted here depends on them.
