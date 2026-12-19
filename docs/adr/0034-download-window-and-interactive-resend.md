# 0034 — Learnt silences, the download's window, interactive payloads sent again

Status: accepted.
Date: 2026-12-18

Amends ADR 0001 (silence judged on three reports), ADR 0007 (window of
tagged payloads) and ADR 0013 (interactive traffic was not stashed).

## Context

Aims set by the project: throughput for downloads, latency for video,
audio and SSH, on links that drop all the time (a train first of all), for
any number of links, and no duration built in where the path can tell.

The real engine, simulated on such links, showed two faults:

- **A download starves a video next to it.** Both count the same bytes in
  flight, against different windows. A download (tagged payloads, ADR 0009)
  had ADR 0007's: twice the bandwidth-delay product (BDP), at least
  256 KiB. A video (striped) has ADR 0021's: one BDP and a capped excess,
  at least 32 KiB. On a 4 Mbit/s link the download alone keeps the bytes
  above the video's window. A third of the video came more than 150 ms
  late, an eighth never came. The same queue delays the audio.
- **A lost interactive packet stays lost** when it had no copy: one link,
  or no second path fit to carry it.

And two rules compared a duration with a constant, the same for every
path: suspect after three missed reports, a standby path probed every
100 ms.

## Decision

### Silences are judged by what the path showed

Each path keeps the law of its own silences (`tresse-core/src/law.rs`):
how many lasted at least each length, in report intervals, four buckets
per doubling. Silences shorter than one interval are not counted; no
answer depends on them.

- **Suspect.** A path is suspect once its silence would last as long
  again as a return to service takes (`warmup_rt` report intervals) with
  a probability of `suspect_pct` = 37 %: leaving then costs less than
  staying. A path that often fails is left sooner, one whose reports come
  late is kept.
- **Before anything was seen**, a prior answers, whose survival halves
  when the duration doubles. It has no scale. With it alone, 37 % is
  reached at three intervals: BRIEF section 4, "about three intervals".
- **Probes.** A standby path with traffic to carry is probed each time
  its outage had one chance in `probe_share` = 256 to end: often where
  its outages usually end, and where nothing is known 1/255 of the outage
  apart, never less than one report interval nor more than one idle
  interval. That is every report interval for the first five seconds of
  an outage.
- **A path back from standby reports at the fast cadence** until it has
  earned its return (`warmup_rt` clean reports), while the session has
  traffic. It reported at the idle cadence when it carried no data yet,
  and came back in 75 ms or in a second, by the luck of two timers.
- **A silence of every path at once is the peer's**, and teaches nothing
  about the paths. Another path is a witness of the peer if its own
  silence, in its own report intervals, is at most half that of the
  suspect one.

### The download leaves room, interactive payloads are sent again

- **Tagged payloads have their own window**: `tagged_window()`, that of
  striped payloads with a gain of `tagged_gain_pct` = 110 % once start-up
  is over, on the same 32 KiB floor. Being the smaller of the two, it
  leaves a room in flight that only a video can take.
- **Interactive payloads without a copy are stashed**, and sent again on
  the best interactive path when reported lost or when their path fails.
  The receiver's deduplication makes it safe.
- **Nothing is sent again past its age.** The stash keeps the time of the
  first sending; `reinject_max_age` (250 ms) counts from it, for bulk too.
- **The permanent copy stays** (BRIEF 1a, 4a, 5): interactive payloads
  still leave on two paths when two are fit.

## Measurements

`docs/reports/unstable-links.md`: the engine before and after, 288 runs of
60 s, seeds not used for tuning. Two links and more:

| | before | window and resend | and learnt silences |
|---|---|---|---|
| Audio / video / SSH, mean delay above the best empty link, ms | 46 / 796 / 46 | 14 / 119 / 15 | 15 / 119 / 16 |
| More than 150 ms late, per 10 000 | 249 / 3582 / 254 | 12 / 442 / 14 | 12 / 448 / 14 |
| Never came, per 10 000 | 9 / 1274 / 9 | 6 / 149 / 7 | 6 / 148 / 8 |
| Download, % of capacity | 78.1 | 71.8 | 71.8 |
| Download alone, % of capacity | 91.2 | 90.7 | 90.8 |
| Bytes beyond what arrived, kB/s | 341 | 242 | 242 |

The gain comes from the window and the resend. **The learnt silences
bring nothing that this bench measures.** With the probes and the fast
return alone, silences still judged on three reports, the same runs give
14 / 117 / 15 ms: learning costs 1 ms of audio and 2 ms of video here,
within the noise of the bench but never ahead. It loses most on `lossy`
(audio 27 ms against 24) and on `wifi` (video more than 150 ms late 104
per 10 000 against 62), where a path that learnt to wait for late
reports is left later when it does fail. It is adopted for what it
removes, a duration that fitted no path in particular, and for what is
measured on the path itself (`tresse-core/tests/reroute.rs`):

- a path cut seven times is left 22 ms after the cut instead of 61 ms;
- a path that never fails but loses 30 % of its packets and delays them
  by up to 45 ms is left wrongly once in two minutes, instead of 40
  times.

## Rejected, with measurements

Tried in the engine on the same bench, from the rule of
`docs/research/path-decision-rule.md`:

- **Copying what a silent path carries before it is suspect.** Audio and
  SSH already leave on two paths: nothing to gain. For video, the copies
  arrive as a burst on the other path: a protected striped flow on links
  with 5 ms of jitter fell to 86 % delivered, under the 94 % its test
  asks.
- **Choosing the interactive paths by the observed wait for an
  acknowledgement**, losses included, instead of the smoothed RTT: no
  gain, and reports every 20 ms blur the wait enough to rank a 12 ms path
  before a 10 ms one.
- **Learning which paths fail together** to choose the copy: the same
  figures to the unit. Carriers already tell.
- **Judging a silence on one report more** (75 %): a path with irregular
  reports is left on its ordinary silences.

Tried before:

- **No copy when the first path is fit**: saves 12 kB/s, and three to four
  times more audio comes late.
- **The same smaller window for video**: four regressions, in the striping,
  unequal paths, delay and trace tests.
- **A share of the window reserved for video**: no gain over the smaller
  download window.
- **Gain of 100 %**: audio 5 ms better, download 3 points worse. **125 %
  and more**: audio at 29 ms and more for 0.2 point of download at most.
- **Feedback every 14 or 10 ms**: no gain with the window in place, for 37
  to 87 kB/s.
- **A floor of 16 KiB**: slightly better here, but ADR 0021 measured that
  it breaks protected video under loss.

## Consequences

- `suspect_intervals`, `suspect_floor` and `probe_interval` are gone.
  `suspect_pct`, `silence_prior_pct`, `probe_share` and `tagged_gain_pct`
  replace them: ratios, no duration. The report interval (20 ms) remains,
  as the unit silences are counted in, and `reinject_max_age` (250 ms).
- A path takes about 210 bytes more for its law. A threshold is read again only
  when a silence of one interval or more ends: at most once per report.
- A standby path is probed up to 50 times a second, instead of 10,
  while the session has traffic and for the first seconds of its outage:
  about 5 kB/s per such path. The bytes sent beyond what arrived do not
  move on the bench (242 kB/s).
- With one path nothing is learnt: every silence is common to all paths.
  It behaves as before.
- Downloads next to a video are slower, as the video now has its room: from
  73 to 58 % of the capacity with two links. Useful traffic as a whole loses
  3.6 points there, none with eight links.
- **Two links remain weak for video**: 11 % of it more than 150 ms late.
  One link is worse (44 %): there is often not the capacity for it.
- An entry of the stash takes 4 more bytes.
- Measured up to 8 links, the session's limit (`P = 8`), not 10.
