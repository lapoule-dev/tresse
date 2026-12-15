# How other protocol implementations test quality

Date: 2026-12-15. Question: our real-time end-to-end tests of quality
(FEC recovery, striping, many flows) fail now and then on a loaded CPU,
and the failures cannot be replayed. How do other implementations test
congestion control, loss recovery and FEC?

## What they do

| Project | Quality tests | Time | Reproducible |
|---|---|---|---|
| quinn (`quinn-proto`) | A `Pair` of endpoints exchanging datagrams in memory; loss, reordering and delay injected by the test | Simulated, advanced by the test | Yes, seeded |
| s2n-quic | Simulations on the Bach discrete-event runtime: network models, Monte-Carlo sweeps over seeds, pcap output | Simulated | Yes, seeded |
| QUICHE (Chromium) | `test_tools/simulator`: discrete-event links, switches and queues; congestion-control tests run there | Simulated | Yes, seed logged on failure |
| libwebrtc | `GlobalSimulatedTimeController` and simulated networks for bandwidth estimation and FEC; their FlexFEC real-time tests had the same flakiness and moved to simulated time | Simulated | Yes |
| turmoil (tokio) | Several hosts in one thread, simulated network and time, for distributed systems on tokio | Simulated | Yes, seeded |
| TigerBeetle, FoundationDB | Deterministic simulation of the whole system with injected faults, millions of seeds | Simulated | Yes, by seed |
| WireGuard, MPTCP (kernel) | Network namespaces and netem; functional assertions only (it connects, it fails over) | Real | No |
| Tailscale natlab | Virtual NAT topologies; functional assertions | Real | No |
| QUIC interop runner, Mahimahi, Pantheon | Real stacks over emulated links; measurements and comparisons, not pass/fail gates | Real | No |

## Lesson

Everyone who gates on a quality number does it in simulated time with
seeds. Real time is kept for two things: checking that the real pieces
fit (functional, loose), and measuring (benches, real devices), where a
number is reported, not asserted to the percent.

## Decision for tresse

- Extract everything above the core that decides quality into an I/O-free
  engine (`tresse-relay`, ADR 0020) and test it in a discrete-event loop
  with seeded links: exact thresholds, replayable failures.
- Then a simulator crate with the proxy's flow logic, link models (delay,
  jitter, shaping, Gilbert-Elliott, the mobile model of
  `tresse-core/tests/sim/mobile.rs`) and applications (call, video, bulk,
  bursts of flows), where the FEC, striping and load tests move.
- The real-time end-to-end tests stay, as smoke tests with loose
  thresholds.
- The driver's own logic (batching, flushes, GSO) is tested on paused
  tokio time with an in-memory transport.
- Quality is then measured on real devices and links.

## Sources

- quinn: <https://github.com/quinn-rs/quinn>, `quinn-proto/src/tests/`.
- s2n-quic: <https://github.com/aws/s2n-quic>, `quic/s2n-quic-sim`;
  Bach: <https://github.com/camshaft/bach>.
- QUICHE: <https://github.com/google/quiche>, `quiche/quic/test_tools/simulator/`.
- libwebrtc: <https://webrtc.googlesource.com/src/>,
  `test/time_controller/`, `test/network/`.
- turmoil: <https://github.com/tokio-rs/turmoil>.
- TigerBeetle VOPR: <https://github.com/tigerbeetle/tigerbeetle>,
  `docs/internals/vopr.md`.
- QUIC interop runner: <https://github.com/quic-interop/quic-interop-runner>.
- Mahimahi: <http://mahimahi.mit.edu/>; Pantheon: <https://pantheon.stanford.edu/>.
