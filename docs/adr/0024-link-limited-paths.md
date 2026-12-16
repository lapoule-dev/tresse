# 0024 — Only the paths that held the sender are link-limited

Status: accepted.

## Context

A path's bandwidth estimate is the delivery rate its peer reports. A sample
taken while the sender had little to send measures the sender, not the
link: BBRv3 (draft-ietf-ccwg-bbr, §4.1.2 and §4.5.2.3) calls it
application-limited and lets it raise the estimate, never replace it.

The sender marked *every* path as link-limited each time a striped payload
found no path: on every refused drain of the relay's ingress queue and on
every drop for want of room. With two unequal paths this is wrong for the
slow one most of the time. The scheduler passes it over on purpose, because
the fast path will be free sooner (ECF, ADR 0021); its next sample then
counts as a measure of its link and, once the window expired, becomes its
estimate. The estimate of a 5 Mbit/s path fell to what it had carried, down
to 26 kbit/s, and the path was then paced at that.

Found by the review in `docs/research/network-core-hypotheses.md` (H1).

## Decision

When a striped payload finds no path, a path is marked link-limited only if
it refused the payload itself: no room in its stripe window, its queue
guard closed, or its pace not ready (`Session::note_stripe_held`). A path
that had room and pace and was not chosen keeps its application-limited
samples.

## Measured

`crates/tresse-sim/tests/asym.rs`: 20 Mbit/s at 10 ms and 5 Mbit/s at 60 ms,
one striped flow echoed for 30 s. Per mille delivered up / round trip, and
the 10th centile of the slow path's estimate after 5 s.

| Offered | Before | After | Slow path estimate, before → after |
|---|---|---|---|
| 10 Mbit/s | 1000 / 1000 | 1000 / 1000 | 4309 → 4309 kbit/s |
| 15 Mbit/s | 1000 / 998 | 1000 / 998 | 5000 → 5000 |
| 19 Mbit/s | 988 / 975 | 996 / 996 | 26 → 4852 |
| 22 Mbit/s | 980 / 896 | 981 / 968 | 5000 → 5000 (minimum 780 → 3379) |

With 3 ms of jitter on both links (three seeds, after only): 15 Mbit/s,
1000 / 995 at worst; 22 Mbit/s, 922 / 881 at worst. The test's floors are
these figures less a margin.

The other simulator tests, the workspace tests and the path-judgement grid
(22 wrongful exits, 213 cases without any) are unchanged.

## Not met

At 88 % of the sum with jitter, 8 to 12 % of the round trip is still lost,
and the slow path's estimate still shows isolated falls (minimum 26 to
75 kbit/s, 10th centile 2984 kbit/s at worst).

Two further changes from the same review were tried on this scenario and
not kept, because they measured worse:

- a maximum over two windows in place of the replace-on-expiry filter (H3):
  the slow path's 10th centile at 19 Mbit/s went from 4852 to 2226 kbit/s.
  A sample equal to the estimate already renews the window today, which
  protects it better than the rotation does when low link-limited samples
  arrive in successive windows;
- counting a sample as link-limited only when the path never stood free
  during it (pace ready for half a feedback interval with half the window
  open): 962 / 956 at 22 Mbit/s against 981 / 968.

The occupancy rule of `record_sent` (H4: a path above half its window is
link-limited) is unchanged: removing it gave 938 / 913 against 954 / 914 on
one jitter seed, within noise.

What remains is the scheduler's model of the fast path's rate (H2 of the
review: ECF waits on `stripe_window / sRTT`, 3.5 times the real rate). That
is the next change, on its own branch.
