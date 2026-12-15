# A loaded or paused host

Branch `fix/path-robustness`. Two questions:

1. Does the path state machine misjudge its paths when the process is
   descheduled for a while (loaded machine, phone in the background, GC
   pause of a neighbour)?
2. Does the stack itself load the machine?

## 1. Idle sessions spun a core

`Path::poll_timeout` could return a deadline that had already passed and
that nothing would move:

- the end of the active window (`last_data + active_window`), once the path
  had gone idle;
- the next status (`next_status`), before anything was received on the path;
- the deadline of the next challenge or response, while the amplification
  cap was holding them back.

The driver sleeps until the earliest deadline. A deadline in the past wakes
it at once, so it ran the timers, got the same deadline back, and spun.

Test `tresse-io/tests/loopback.rs::an_idle_session_does_not_spin`: two
paths, one exchange, then 2 s of idle; it counts the timer runs
(`Stats::timer_runs`).

| Core | Client timer runs, 2 s idle | PoP timer runs, 2 s idle |
|---|---|---|
| before | 473 819 | 519 162 |
| after | 72 | 67 |

Before the fix, an idle session held one core per end. This was present
from the start (PR 3), and it was not limited to idle sessions: each idle
path of a busy session added its own spin. The proxy bench runs and the CI
jobs shared their cores with it, which is a likely source of part of their
run-to-run noise.

The core test `tresse-core/tests/timers.rs` checks, after every call, that
the deadline asked for is in the future. It covers the handshake, traffic,
idle, a cut through to `Closed`, and a pause of the peer. It fails on the
old core at the first millisecond of the handshake.

## 2. Host pauses

### Simulator

`World::pause(end, d, timers_first)` holds one end: it neither reads nor
sends nor runs timers for `d`. On resumption, it reads what queued
meanwhile, optionally after running its timers first.

`tresse-core/tests/tagged.rs::a_host_pause_costs_nothing` runs a bulk
transfer from the client over two capped links (30 and 15 Mbit/s), warms
up for 2 s, measures 1 s, pauses one end, runs `d` + 500 ms, then measures
1 s again.

### Before

| Pause | Suspects, client | Suspects, PoP | Payloads given back | Tail drops on the links |
|---|---|---|---|---|
| PoP 200 ms | 2 | 2 | 3 596 | 3 070 |
| client 200 ms | 2 | 2 | 1 085 | 825 |
| PoP 50 ms | 0 | 0 | 1 711 | 1 709 |

The losses were real. On resumption, the paused end read a burst of
packets that had waited in its socket. It took that as a delay shift, an
inflated delivery rate and a loss of feedback. It judged its paths on it,
reset their estimators, restarted them, and overflowed the links.

### Changes

1. **Estimators survive a short exit.** Only `Standby → Active` restarts the
   estimators. A path that goes `Suspect → Active` keeps its bandwidth,
   minimum RTT and loss rate.
2. **The session notices its own pause.** At every entry (`on_datagram`,
   `on_timeout`) the session compares `now` with the deadline it asked for
   at the previous call. If it is late by more than `host_late` (10 ms), it
   tells every path (`Path::on_host_resume`). A deadline already past at the
   previous call counts from that call.

   After a resumption, a path:
   - counts its silence from the resumption;
   - skips delay and delivery-rate samples from packets that waited in its
     own queue (one-way delay above the floor greater than the time since
     resumption);
   - skips RTT and bandwidth samples from the statuses among them.
3. **A suspect path sets its packets aside instead of giving them back.**
   On `Active → Suspect`, what is in flight becomes `Suspended`. It no longer
   counts in flight, so probes still go, but a late acknowledgement still
   resolves it.

   The session gives it back (`Path::give_back`) only when another path can
   carry bulk *and* was heard within half its suspect threshold. Paths that
   go silent together (the peer paused) are not each other's takers.

   After a silence of every path, the first path to come back waits
   `regroup` (10 ms) for the others before they give back. `Standby` and
   `Closed` still give everything back at once.

### After

| Pause | Suspects, client | Suspects, PoP | Payloads given back | Tail drops | Losses declared | Throughput after / before |
|---|---|---|---|---|---|---|
| PoP 200 ms | 2 | 0 | 0 | 0 | 0 | 43.8 / 43.8 Mbit/s |
| client 200 ms | 0 | 2 | 0 | 0 | 0 | 43.8 / 43.8 Mbit/s |
| client 200 ms, timers first | 0 | 2 | 0 | 0 | 0 | 43.8 / 43.8 Mbit/s |
| PoP 50 ms | 0 | 0 | 0 | 0 | 0 | 43.8 / 43.8 Mbit/s |
| client 50 ms | 0 | 0 | 0 | 0 | 0 | 43.8 / 43.8 Mbit/s |

The remaining suspect transitions are at the end that was *not* paused. It
does see 200 ms of silence on every path, and it should react. It keeps what
was in flight, and gets it acknowledged when the peer resumes.

### `regroup`

| `regroup` | PoP 200 ms: payloads given back | Mobile matrix, stalls > 200 ms per run | Total stall time |
|---|---|---|---|
| 0 | 204 | 23.8 | 6 596 ms |
| 10 ms | 0 | 25.1 | 6 876 ms |
| 20 ms | 0 | 26.5 | 7 175 ms |
| 50 ms | 0 | 25.9 | 7 157 ms |

10 ms is the shortest value that keeps the pause free. The mobile matrix is
chaotic, so a single row is not a trend.

## Mobile matrix (3 unstable links, 16 runs)

`cargo test --release -p tresse-stream --test mobile reevaluation_matrix -- --ignored`, "all on" row:

| | Efficiency (mean) | Longest stall | Stalls > 200 ms per run | Total stall time |
|---|---|---|---|---|
| before (PR 10b) | 76 % | 717 ms | 25.1 | 6 913 ms |
| after | 75 % | 936 ms | 25.1 | 6 876 ms |

Not met: the longest stall grew from 717 to 936 ms. It is the same with the
set-aside turned off (888 ms), and with `regroup` at 0, so it comes from the
other changes, most likely the deadlines that now wait instead of spinning.
The mean and the number of stalls are unchanged. This needs a look at that
one run before it is called noise.

## Not covered

- No end-to-end test pauses a real process (SIGSTOP of a driver thread). The
  simulator covers the state machine; the loopback test covers the driver's
  sleep.
- The netem proxy bench was not re-run here; CI runs it on this branch.
