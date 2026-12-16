# Statistical benches, real traces and real baselines

Date: 2026-12-16. Status: **framing**, nothing run. Complements `test-practices.md`.

## Question

Several reports give a target as "met" from a single run on a shared machine (aggregation in
`gate-b.md`), or miss it on some seeds (FEC in `interactive-fec.md`). Comparisons are against
tresse's own earlier versions, not against the products a user would otherwise choose. What bench
discipline makes a "met" trustworthy, and what should tresse be compared with?

## Hypotheses

H-BENCH-1. Run-to-run variance on the current bench host is large enough to flip some verdicts.
N repeated runs with median and interquartile range, on a dedicated or isolated machine, will
change at least one verdict.

H-BENCH-2. Synthetic loss and delay models flatter multipath schedulers; recorded cellular and
train traces will lower the measured gains.

H-BENCH-3. The value of tresse is only established against real alternatives on the same traces:
plain WireGuard on the best path, Linux kernel MPTCP, OpenMPTCProuter, and Speedify's Linux client.

## Method

1. **Repetition.** Every report figure: N ≥ 10 runs (≥ 20 for the simulator, one seed per run),
   median, IQR, min and max; a verdict is "met" only if the lower quartile meets the target.
2. **Host.** A dedicated machine, or a cloud VM of fixed type with CPU pinning and frequency scaling
   off; record kernel, CPU model and offloads in each report. Cloud resources only with the
   maintainer's go-ahead.
3. **Traces.** Replay recorded link traces with Mahimahi-style shells (rate traces per direction) or
   in `tresse-sim`: the public Mahimahi cellular traces, LTE and 5G datasets, and our own traces from
   trains and tunnels (`interference-resilience.md`).
4. **Baselines** on the same traces and topology:
   - WireGuard alone on the best path, and with failover;
   - Linux kernel MPTCP (in-kernel path manager), for TCP traffic;
   - OpenMPTCProuter (MPTCP plus a proxy, its own VPS);
   - Speedify Linux client against its self-hosted server, within its licence;
   - optionally an MPTCP ingress adapter in front of tresse, only as a baseline, after 10c.
5. **Metrics.** Goodput, flow completion time for short flows, RT p50/p99 delay and delivery,
   bytes sent per byte delivered, CPU per Gbit at the PoP, recovery time after a path cut.

## Success criteria

- Every target of BRIEF section 13 reported with N runs and its IQR.
- At least three real-trace scenarios in CI-runnable form (simulator) and two in the Linux e2e bench.
- A comparison table against at least WireGuard, kernel MPTCP and one commercial product.

## Decision

Pending. First: rerun the gate-b aggregation figure and the FEC figure with N runs, since they
carry verdicts today.

## Sources

Cited from prior knowledge, not re-read for this sheet.

- A. Georges, D. Buytaert, L. Eeckhout, *Statistically rigorous Java performance evaluation*,
  OOPSLA 2007.
- T. Hoefler, R. Belli, *Scientific benchmarking of parallel computing systems*, SC 2015.
- R. Netravali et al., *Mahimahi: accurate record-and-replay for HTTP*, USENIX ATC 2015.
- F. Y. Yan et al., *Pantheon: the training ground for Internet congestion-control research*,
  USENIX ATC 2018.
- D. Raca, J. J. Quinlan, A. H. Zahran, C. J. Sreenan, *Beyond throughput: a 4G LTE dataset with
  channel and context metrics*, MMSys 2018.
- RFC 8684 (MPTCP v1); OpenMPTCProuter project documentation.
