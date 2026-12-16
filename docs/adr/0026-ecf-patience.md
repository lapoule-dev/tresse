# 0026 — ECF waits only while the queue is young

Status: accepted.

## Context

The scheduler takes its path choice from ECF (Lim et al., CoNEXT 2017; ADR
0021): when the fastest path has no room, it compares the time the backlog
would take on that path with the time it would take on the path that is
free, and may wait for the fast one.

The trace (ADR 0025) showed what this costs on two unequal paths, 20 Mbit/s
at 10 ms and 5 Mbit/s at 60 ms, with 22 Mbit/s offered: in 34 % of the
refusals the slow path had room and pace and was left idle. The flow needs
both paths, the payloads that wait grow old, and the ingress queue (CoDel,
ADR 0021) drops them.

The cause is in what ECF models. It weighs a *backlog*, a quantity the
fast path will finish: the paper's workloads are objects of a known size.
A stream that offers more than the fast path carries has no such end. The
backlog ECF sees stays small, because the queue's own control keeps it
small, so the comparison always says "the fast path will be done first".

Replacing the window-per-round-trip model of the fast path's rate by its
pacing rate (hypothesis H2 of the review) was tried first. It did not
help: the slow path was passed over in 40 % of the refusals instead of 34,
and the round trip at 22 Mbit/s fell from 96.8 % to 92.5 %.

## Decision

ECF may wait only while the oldest striped payload of the ingress queue is
younger than `SessionConfig::ecf_patience`, 10 ms by default (half the
ingress queue's CoDel target). The caller gives that age with
`Session::set_stripe_waited`. A payload that has waited longer shows that
the fast path is not keeping up; the path that is free takes it.

This keeps ECF's benefit where it exists: a short burst still goes to the
fast path, and arrives in order.

## Measured

`crates/tresse-sim/tests/asym.rs`, per mille delivered up / round trip, and
the median / 95th centile of the delivery latency at the PoP, before →
after:

| Offered, jitter | Delivered before | After | Latency before | After |
|---|---|---|---|---|
| 15 Mbit/s, none | 1000 / 998 | 1000 / 999 | 10 / 54 ms | 10 / 54 ms |
| 19 Mbit/s, none | 996 / 996 | 999 / 999 | 37 / 104 ms | 35 / 62 ms |
| 22 Mbit/s, none | 981 / 968 | 995 / 994 | 62 / 255 ms | 62 / 272 ms |
| 22 Mbit/s, 3 ms, worst of 3 seeds | 922 / 881 | 987 / 983 | 84 / 406 ms | 66 / 377 ms |

Free and passed over: 0 % of the refusals at every load (34 % before).

Two equal paths with jitter (`tests/stripe.rs`): 999 / 998 at worst,
against 956 / 955. The path-judgement grid is unchanged (22 wrongful exits,
213 cases without any); the other simulator and workspace tests pass.

## Not met

- The estimate of the slow path still follows what the path carried: its
  10th centile is 1220 kbit/s at worst for a 5 Mbit/s link (15 Mbit/s
  offered, with jitter), and isolated samples fall to 35 kbit/s. Delivery
  is not hurt in these runs; a cut of the fast path at that instant would
  start the slow one from that figure.
- At 88 % of the sum, the 95th centile of latency is 270 to 380 ms: the
  flow sits in the ingress queue and in the reorder buffer. The time bound
  on the ingress queue and the fast-loss rule of the reorder buffer (H9 and
  H11 of the review) are the changes for that.
