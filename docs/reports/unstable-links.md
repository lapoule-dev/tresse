# Unstable links: a call, a video, SSH and a download together

Date: 2026-12-17. ADR 0034.

## How

`cargo run --release -p tresse-sim --example engine 8 101 [alone]`

The real engines at both ends (`tresse-relay`, `tresse-core`,
`tresse-stream`) on simulated links, in simulated time; every run replays.
The PoP sends:

| Traffic | Shape | Mode |
|---|---|---|
| Audio | 160 bytes every 20 ms | interactive |
| Video | 8 × 1100 bytes every 33 ms (2.1 Mbit/s) | striped, with FEC |
| SSH | 100 bytes at random intervals | interactive |
| Download | all it can get, on odd seeds | stream |

Nine scenarios (`tresse_sim::scenario`): `tgv`, `tunnels`,
`same-operator`, `car`, `wifi`, `lossy`, `leo`, `mixed`, `stable`. Each
with 1, 2, 4 and 8 links and 8 seeds: 288 runs of 60 s. The constants were
chosen on seeds 1–2, 11–13, 21–23 and 31–33; the figures below are from
seeds 101–108. "Before" is the main branch with the same bench; "after"
has the window and the resend of ADR 0034, with silences still judged on
three reports. The learnt silences have their own section below.

Delays are above what the best empty link of the moment would give. A
packet that never came counts as 5 s. Triplets are audio / video / SSH.

## Results

| Links | | Mean, ms | > 150 ms late, per 10 000 | Never came, per 10 000 | Download, % of capacity | All that arrived, % of capacity |
|---|---|---|---|---|---|---|
| 1 | before | 124 / 2551 / 119 | 1101 / 6640 / 1105 | 146 / 4698 / 138 | 61.7 | 79.8 |
| | after | 39 / 1397 / 37 | 111 / 4366 / 108 | 34 / 2484 / 31 | 36.8 | 76.9 |
| 2 | before | 54 / 1386 / 55 | 454 / 4781 / 464 | 15 / 2386 / 18 | 73.2 | 86.7 |
| | after | 20 / 254 / 22 | 30 / 1115 / 31 | 14 / 391 / 18 | 58.4 | 83.1 |
| 4 | before | 45 / 659 / 46 | 235 / 3514 / 243 | 7 / 996 / 7 | 78.2 | 88.0 |
| | after | 13 / 55 / 14 | 5 / 119 / 6 | 3 / 31 / 4 | 74.4 | 87.0 |
| 8 | before | 39 / 342 / 37 | 60 / 2465 / 55 | 6 / 449 / 3 | 83.0 | 88.6 |
| | after | 10 / 49 / 10 | 3 / 96 / 4 | 1 / 25 / 1 | 82.7 | 88.9 |

By scenario, two links and more:

| Scenario | Mean before, ms | Mean after, ms | Download before | Download after |
|---|---|---|---|---|
| tgv | 46 / 1075 / 46 | 15 / 295 / 15 | 79.9 | 73.2 |
| tunnels | 46 / 1089 / 43 | 19 / 157 / 20 | 78.0 | 68.0 |
| same-operator | 51 / 1017 / 52 | 18 / 198 / 19 | 75.1 | 65.9 |
| car | 45 / 1054 / 47 | 17 / 191 / 18 | 66.0 | 57.0 |
| wifi | 40 / 534 / 40 | 10 / 36 / 10 | 78.3 | 74.9 |
| lossy | 54 / 518 / 54 | 25 / 87 / 28 | 80.9 | 72.4 |
| leo | 43 / 729 / 43 | 7 / 26 / 7 | 83.6 | 78.8 |
| mixed | 40 / 584 / 42 | 12 / 52 / 14 | 77.8 | 75.3 |
| stable | 49 / 561 / 49 | 8 / 32 / 8 | 83.5 | 81.0 |

A download alone:

| Links | Before, % of capacity | After | Extra bytes before, kB/s | After |
|---|---|---|---|---|
| 1 | 94.3 | 92.7 | 95 | 42 |
| 2 | 91.8 | 90.9 | 228 | 106 |
| 4 | 91.3 | 90.7 | 454 | 209 |
| 8 | 90.5 | 90.5 | 830 | 435 |

On the mobile model of `tresse-stream` (`tests/mobile.rs`, all options on),
a download alone goes from 76 to 78 %, and from 25.6 to 4.7 stalls above
200 ms per run.

## Learnt silences

The same 288 runs, with the silences of each path judged by its own law
instead of three reports, standby paths probed by it, and a returning
path reporting at the fast cadence. "Probes only" has the last two with
a prior so heavy that nothing is learnt (`PRIOR=1000000`): three reports.

| Links | | Mean, ms | > 150 ms late, per 10 000 | Never came, per 10 000 | Download, % of capacity | All that arrived, % of capacity |
|---|---|---|---|---|---|---|
| 1 | three reports | 39 / 1397 / 37 | 111 / 4366 / 108 | 34 / 2484 / 31 | 36.8 | 76.9 |
| | probes only | 39 / 1392 / 37 | 111 / 4355 / 110 | 34 / 2473 / 31 | 36.9 | 77.0 |
| | learnt | 39 / 1391 / 37 | 111 / 4353 / 110 | 34 / 2473 / 31 | 36.9 | 77.0 |
| 2 | three reports | 20 / 254 / 22 | 30 / 1115 / 31 | 14 / 391 / 18 | 58.4 | 83.1 |
| | probes only | 19 / 247 / 22 | 29 / 1099 / 32 | 12 / 377 / 17 | 58.4 | 83.1 |
| | learnt | 20 / 252 / 22 | 28 / 1116 / 33 | 14 / 387 / 18 | 58.2 | 83.0 |
| 4 | three reports | 13 / 55 / 14 | 5 / 119 / 6 | 3 / 31 / 4 | 74.4 | 87.0 |
| | probes only | 13 / 54 / 14 | 5 / 119 / 6 | 3 / 29 / 4 | 74.5 | 87.1 |
| | learnt | 13 / 54 / 14 | 4 / 121 / 6 | 3 / 29 / 4 | 74.5 | 87.1 |
| 8 | three reports | 10 / 49 / 10 | 3 / 96 / 4 | 1 / 25 / 1 | 82.7 | 88.9 |
| | probes only | 10 / 49 / 11 | 4 / 98 / 4 | 2 / 24 / 2 | 82.7 | 88.9 |
| | learnt | 11 / 52 / 11 | 4 / 111 / 3 | 2 / 29 / 2 | 82.8 | 88.9 |

Two links and more, all scenarios: 14 / 119 / 15 ms with three reports,
14 / 117 / 15 with the probes only, 15 / 119 / 16 learnt. A download
alone: 90.8 % of capacity over two links and more, against 90.7 %;
92.7 % on one link, unchanged.

**Learning brings nothing here**: it is 1 ms of audio and 2 ms of video
behind the probes alone, within the noise of the bench (a few
milliseconds of video between two settings that should not differ) but
never ahead. By scenario, learnt against probes only:

| Scenario | Mean, ms | > 150 ms late, per 10 000 |
|---|---|---|
| tgv | 14 / 286 / 15 against 14 / 290 / 14 | 5 / 964 / 6 against 8 / 927 / 6 |
| tunnels | 20 / 156 / 21 against 18 / 152 / 18 | 24 / 511 / 28 against 32 / 472 / 35 |
| lossy | 27 / 91 / 32 against 24 / 85 / 30 | 39 / 182 / 47 against 32 / 206 / 46 |
| wifi | 10 / 37 / 10 against 10 / 36 / 10 | 4 / 104 / 3 against 3 / 62 / 3 |
| mixed | 11 / 57 / 11 against 12 / 52 / 13 | 7 / 229 / 17 against 11 / 218 / 13 |

A path that learnt to wait for late reports is left later when it does
fail: that is `lossy` and `wifi`. The bench hardly sees detection
otherwise: audio and SSH leave on two paths, video is protected, and
what is late is late for want of capacity.

Detection itself, on two paths carrying a call
(`tresse-core/tests/reroute.rs`, `--nocapture`):

| | Three reports | Learnt |
|---|---|---|
| Path left after its first cut | 61 ms | 61 ms |
| After its seventh cut | 61 ms | 22 ms |
| Left wrongly in 120 s, 30 % loss and up to 45 ms of jitter, never cut | 40 times | once |

## Protected video under loss

`tresse-sim/tests/fec.rs`, video alone on lossy links, 1000 seeds instead of
32: 99.72 % up and 99.52 % round trip, before and after.

## Not met, and limits

- **Video at 2 links: 11 % more than 150 ms late**, 44 % at one link.
- Rerouting is faster only on a path that has already failed, and the
  bench above does not show it.
- 8 links at most (`P = 8`); 10 were only tried in the model of
  `docs/research/path-decision-rule.md`.
- The links are models, not recorded traces, and the CPU is not simulated.
- `tresse-proxy/tests/load.rs::many_flows_at_once_each_reply_finds_its_socket`
  fails on the Mac used, on the main branch as well (3022 and 3378 of 5120
  datagrams leave the PoP).
