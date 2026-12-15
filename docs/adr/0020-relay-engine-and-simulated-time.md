# 0020 — An I/O-free relay engine, tested in simulated time

Status: accepted (PR 10f3).
Date: 2026-12-15

## Context

The behaviour that matters most to a user of tresse is about quality:
what fraction of a call's packets arrives, how long a stall lasts, how
much a flow gets through a loaded link. Until now these properties were
checked by end-to-end tests that run the real drivers, on loopback
sockets, in real time, with links emulated by tokio tasks. Those tests
are flaky: on a shared or single CPU, a starved task delays an ack, the
sender declares a loss that never happened, and the measured quality
moves by a few percent from run to run. The FEC test of PR 10f2 failed
about one run in eight with a 5 % dip, and nothing in the code explained
the dip: the runs could not be replayed.

The sans-io core (ADR 0003, 0005) is deterministic, but everything that
decides quality above it was in the driver, mixed with sockets and the
clock: the classifier, the crypto module, the stream AEAD shared by
streams and relayed datagrams, forward error correction and its repair
budget (ADR 0018). It could only be tested in real time.

Other protocol implementations meet the same problem the same way
(`docs/research/test-practices.md`): quinn, s2n-quic, QUICHE and libwebrtc
all test their congestion control, loss recovery and FEC in simulated
time with seeds, and keep real time for smoke tests and measurements.

## Decision

- **A new crate, `tresse-relay`: the engine.** One `Engine` per session
  owns the session, its crypto module and classifier, the stream cipher
  and the FEC state of relayed flows. It is fed datagrams, inner packets,
  relayed datagrams and the time; it leaves datagrams for the paths,
  inner packets for the device, relayed datagrams and stream payloads in
  bounded queues. It has no socket, no thread, no clock and no async.
  Unlike `tresse-core` it allocates (flow tables, queues) and is not
  `no_std`: it runs on hosts, not inside a kernel.
- **The driver becomes an adapter.** `tresse-io` keeps the sockets, the
  path bindings and the remote addresses learnt, the segmentation offload,
  the tokio channels and the stream host. It calls the engine and carries
  out what it leaves, flushing when the transmit queue nears full and at
  the end of each loop turn, as before.
- **One stream cipher, in the engine.** Stream payloads and relayed
  datagrams are sealed by one `StreamCipher` with one nonce counter; two
  copies would reuse nonces. The engine owns it; the stream host borrows
  it to open payloads and the driver to seal them.
- **Determinism.** Nothing in the engine depends on anything but its
  inputs: FEC flows are kept in an ordered map, so that work done for
  several flows at once (tail repairs) comes out in the same order on
  every run.
- **Quality is judged in simulated time.** Engines wired by in-memory
  links (delay, seeded loss, later shaping and the mobile model) run in a
  discrete-event loop: the same seed gives the same packets, so thresholds
  are exact and a failure replays. The first such test (`tresse-relay`,
  `tests/engines.rs`) relays a protected call over two lossy paths. The
  simulator proper, with the proxy's flow logic and the tests now run in
  real time, is the next pull request (10f4).
- **Real time keeps smoke tests and measurements.** End-to-end tests over
  sockets check that the pieces fit (a flow crosses, a cut is survived),
  with loose thresholds; quality numbers come from the simulator, and
  from the bench and real devices for what a simulator cannot model.

## Consequences

- The engine adds one copy of each relayed datagram and inner packet
  delivered (into its output queue). Not measured yet; expected small
  against the AEAD, to check in the next profiling run.
- A transmit queue of 1 024 datagrams, sent in batches: a crypto module
  releasing its handshake queue (up to 256 packets) no longer needs
  flushes in the middle of a call.
- What the driver does on its own (batching, flush timing, GSO) is not
  covered by the simulator; it gets tests on paused tokio time with an
  in-memory transport (planned after 10f4).
