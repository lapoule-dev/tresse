# Split TCP proxy (PR 10c)

Measurements of the split TCP proxy (ADR 0011): TPROXY capture on the
client, a tresse stream per connection, kernel TCP from the PoP.

## How to reproduce

```
cargo test -p tresse-proxy                                  # loopback, two drivers
sudo tests/e2e/proxy.sh target/release wireguard [tproxy|user]   # namespaces
sudo MODES="tresse-wg proxy-wg wg-only" bench/run.sh target/release out   # bench
```

## Loopback tests (`crates/tresse-proxy/tests/proxy.rs`)

| Case | Result |
|---|---|
| 2 MiB up then 2 MiB back, half-close in between | every byte, in order |
| Destination in the PoP's own networks (loopback) | the application reads a reset; nothing connected |
| Destination port closed | the application reads a reset |
| Server resets after sending | the application reads the bytes, then a reset |

## Namespaces, without netem (development container)

The PoP does not forward IP: a TCP connection from the client to the
"Internet" namespace works only through the proxy. Without the TPROXY rules
the same test hangs (checked). Links without added delay or rate.

| Measure | null module | embedded WireGuard |
|---|---|---|
| Upload, one connection | 963 Mbit/s | 960 Mbit/s |
| Download, one connection | 855 Mbit/s | 913 Mbit/s |
| Denied destination (172.16.0.1:80): reset seen by the application after | 6 ms | 5 ms |
| Download across the cut of link A at 2 s (1 s intervals) | 512, 462, 824, 767, 693, 668 Mbit/s | 893, 919, 830, 725, 664, 655 Mbit/s |

No interval is empty across the cut: the connection is not interrupted.

With the user-space capture (smoltcp on the TUN, ADR 0012):

| Measure | null module | embedded WireGuard |
|---|---|---|
| Upload, one connection | 803 Mbit/s | 776 Mbit/s |
| Download, one connection | 915 Mbit/s | 948 Mbit/s |
| Denied destination: reset after | 3 ms | 4 ms |
| Download across the cut (1 s intervals) | 480, 298, 901, 701, 636, 653 Mbit/s | 880, 548, 897, 811, 693, 680 Mbit/s |

The user-space stack costs about a fifth of the upload here; the download
is unchanged.

## Bench under netem (CI)

Mode `proxy-wg`: tresse with WireGuard, the bulk TCP flow (an upload)
through the proxy, the interactive probe through the tunnel as before.
Compared with `tresse-wg` (the same TCP flow through the tunnel, pinned to
one path) and `wg-only` (plain WireGuard over link A). Capped links: A
30 Mbit/s, B 15 Mbit/s, netem queues of 300 and 160 packets. Throughput
measured at the receiver over the 10 s run: the sender's per-second
figures count bytes the proxy buffers locally.

Run of commit dc7689a (stream window 512 KiB):

| Scenario | proxy-wg | tresse-wg | wg-only |
|---|---|---|---|
| `cap`: both links, no event | 28.8 Mbit/s | 26.3 | 27.0 |
| `cap-cut-a`: link A cut at 3 s | 16.5 | 12.1 | 0 |
| `loss-both`: 3 % loss on A, 1 % on B | **34.1** | 1.8 | 1.8 |
| `loss-ramp`: loss on A rising to 20 % and back | **31.5** | 13.2 | 13.0 |

- **Under loss: met.** The proxied flow carries 19 times plain TCP's
  throughput with 3 % and 1 % loss, and 2.4 times on the ramp: losses on
  the radio no longer reach the application's TCP.
- **Aggregation: not met.** 28.8 Mbit/s is under the best single link
  (30). The likely cause is the stream window: 512 KiB against a
  bandwidth-delay product of about 45 Mbit/s × 150 ms (delay plus netem
  queues) ≈ 840 KB. The window is raised to 2 MiB.
- **First run with 2 MiB: worse.** `cap` 25.9 Mbit/s and `loss-both`
  26.0; `loss-ramp` 19.1, ending at 0. CI also failed: a stream test
  timed out on arm and the end-to-end download failed. The cause was
  not the window itself. The deeper queue held a path's delay at the
  shift threshold, and the path then flapped in and out of service until
  the stream stalled (`docs/reports/streams.md`, "Flapping at the delay
  threshold"). That is fixed.
- **Second run with 2 MiB, flapping fixed (commit a9d4fa7): still lower.**
  `cap` 26.6, `cap-cut-a` 18.9, `loss-both` 32.5, `loss-ramp` 29.8 Mbit/s,
  against 28.8, 16.5, 34.1 and 31.5 with 512 KiB. Only the cut gains. The
  end-to-end proxy test also kept failing on CI runners (never in 30 local
  runs, one CPU included). Both paths went suspect on a silence of about
  50 ms and came back within a millisecond, again and again, and the
  transfer stopped. The window goes back to 512 KiB.
- **Aggregation stays not met** (28.8 against 30 Mbit/s). The window is not
  the lever; next to examine is the split between paths under a capped
  queue, and the silence threshold (60 ms) on slow, loaded hosts.

Run of commit 03170ac (512 KiB; flapping at the delay threshold fixed;
paths evaluated after reading; a stream's end kept for a late reader):

| Scenario | proxy-wg | tresse-wg | wg-only |
|---|---|---|---|
| `cap` | **34.0** Mbit/s | 13.1 | 27.0 |
| `cap-cut-a` | 19.1 | 11.0 | 0 |
| `loss-both` | **29.4** | 3.2 | 1.6 |
| `loss-ramp` | **31.7** | 13.5 | 12.2 |

- **Aggregation: met on this run.** 34.0 Mbit/s is above the best single
  link (30).
- **Not yet established.** It is one run, and runs vary widely:
  - `tresse-wg` on `cap` gave 26.3 before and 13.1 here, with nothing
    changed on its path;
  - `loss-both` gave 34.1 before and 29.4 here.

  The claim needs several runs per commit, which the bench does not do
  yet.
- **Under loss: still met.** The proxied flow carries 9 times plain TCP's
  throughput with 3 % and 1 % loss, and 2.3 times on the ramp.
- **Cut under load:** 16.5 against 12.1 Mbit/s, with one empty second
  after the cut (the in-flight data of the dead path is repaired on B).
  The interactive probe crossed the cut with a 43 ms perceived outage.
