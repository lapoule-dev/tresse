# 0019 — Kernel offloads on the TUN and the path sockets

Status: accepted (PR 10f2, which also takes roadmap line 10c3).
Date: 2026-12-15

## Context

The profiling report (`docs/reports/profiling.md`) left the client under
its target of 1 s of CPU per Gbit carried and the PoP above it (1.21 s
without encryption, 1.60 s with WireGuard). The core costs about 3 000
instructions per packet: the rest was system calls, about one per packet
per direction on each socket and on the TUN, plus wake-ups between the
PoP's threads. It deferred four ways out: batched system calls
(`recvmmsg`, `sendmmsg`), UDP segmentation offload (GSO/GRO), TUN
offload, and a PoP sharded per core. XDP was also named.

## Decision

- **TUN offload on Linux.** The TUN is opened with `IFF_VNET_HDR` and TSO
  (and USO where the kernel has it), through `tun-rs`. A read gives up to
  64 KiB: a TCP or UDP super-packet the kernel did not segment, split here
  into packets of the tunnel's MTU (checksums computed). Packets written
  together go through a GRO table that coalesces consecutive segments of
  one TCP or UDP flow back into a super-packet, so the kernel's stack is
  crossed once for them. The wrapper `tresse_io::Tun` hides the virtio
  header: callers still read and write whole IP packets.
- **Batched device writes.** `PacketDevice::send_many` writes a batch;
  the driver writes once per batch of datagrams read (up to 32) instead of
  once per datagram. The PoP's session device drains its queue in batches
  too.
- **UDP segmentation offload on the path sockets.** The driver no longer
  sends after each call into the core: it keeps the datagrams until the
  end of the loop's turn (or until the outbox is nearly full), then sends
  those for one remote through one socket in one call that the kernel
  segments (`UDP_SEGMENT`): same size, the last one may be shorter, at most
  32. Order is kept per remote, which is all a path sees. Where the kernel
  refuses (no GSO, a datagram larger than the path MTU), the datagrams go
  one by one, and offload stops for that socket.
- **Batched reads on the path sockets** with `recvmmsg`, 32 datagrams per
  call, on the client's path sockets and on each shard's socket at the PoP.
- **quinn-udp** does the last two (it is the socket layer of quinn, which
  is agreed for the QUIC bench). Its state is made on a throwaway socket:
  made on a path socket, it would switch that socket to
  `IP_PMTUDISC_PROBE`, and datagrams larger than a link's MTU would be
  dropped on the way instead of fragmented here, a black hole on mobile
  links with a small MTU. The cost: no UDP GRO on receive (it needs a
  socket option set on the path socket); `recvmmsg` already batches.
- **A PoP sharded per core.** `shards` threads (default: one per core),
  each with a current-thread runtime, its own UDP socket and its own queue
  of a multiqueue TUN. A session lives on shard `id % shards`: its driver,
  its egress and its TUN writes run there, and nothing about it crosses
  threads.
  - **Datagrams in.** The shards' sockets share the port with
    `SO_REUSEPORT`; a classic BPF program on the group
    (`SO_ATTACH_REUSEPORT_CBPF`, three instructions: load the session id at
    offset 4, modulo `shards`, return) makes the kernel hand each datagram
    to the socket of its session's shard. Handshakes carry no session id
    and go to any shard; that shard answers, and picks the new session's id
    so that `id % shards` is itself.
  - **Packets from the Internet.** The kernel sends a flow's packets to the
    TUN queue its last packet was written on (the TUN's flow table), the
    session's own queue. A packet read on another queue is passed to the
    right shard's session queue.
  - Both kinds of crossing are counted (`PopHandle::cross_shard`, logged
    every 10 s when they change). In the namespace test: no datagram
    crossed out of about a million; 3 TUN packets did (those before the
    session's first write).
  - Handshakes are serialised on one lock (they are capped at 200 per
    second anyway). The tables of sessions are one per shard, read by that
    shard only.
  - The steering program needs `nix` (a safe `setsockopt` for it) and
    `libc` (the filter types), both already in the dependency tree,
    Linux only.
- **Switches to measure.** `TRESSE_TUN_OFFLOAD=0` and `TRESSE_UDP_GSO=0`
  turn each offload off, `shards = 1` the sharding. `tests/e2e/netns.sh`
  reports system calls per carried packet (from `/proc/PID/io`), and with
  `STRACE=1` a profile by system call (slow: its throughput is not
  comparable).

## Not done here

- **Scaling with many sessions.** The test machine has 4 cores shared by
  the client, the PoP and both ends of iperf, and one session lives on one
  shard: what sharding gives here is fewer thread hops (PoP CPU per Gbit
  0.46 → 0.31 s with WireGuard). Throughput against the number of cores and sessions is
  to measure on the PoP VM with several clients. Threads are not pinned to
  cores.
- **XDP / AF_XDP.** After this PR the PoP makes 0.12 system calls per
  carried packet: what is left is encryption, copies and the kernel's own
  forwarding, which AF_XDP does not remove. It also needs driver support
  on the VM's NIC and a privileged loader. Not worth it before sharding
  is measured.
- **UDP GRO on receive**, for the reason above. A socket option helper
  (`rustix`, or `libc` behind a justified `unsafe`) would allow it; a new
  dependency to agree on.
- **The other platforms.** macOS has no TUN offload in `tun-rs` and no
  UDP GSO; iOS reads `packetFlow`, which batches already. They keep the
  one-packet path; `send_many` defaults to it.

## Consequences

- Without encryption, iperf3 through the tunnel in namespaces goes from
  1.05 to 4.1 Gbit/s; with WireGuard, from 0.81 to 3.2 Gbit/s. CPU per
  Gbit: client 0.74 → 0.17 s, PoP 1.21 → 0.24 s (null); 0.87 → 0.25 s and
  1.60 → 0.31 s (WireGuard). Both ends now meet the target of the
  profiling report (`docs/reports/offloads.md`).
- Datagrams leave at the end of a loop turn, not after each core call: an
  acknowledgement waits for the device write of its batch (microseconds).
- Each TUN write buffer reserves 64 KiB (GRO coalesces only into a buffer
  that can hold the super-packet): up to 8 MiB of address space per TUN
  queue, committed only as written.
- A session's tasks no longer move between threads; a shard whose
  sessions are busy is not helped by idle cores.
- New dependencies: `quinn-udp` (MIT or Apache-2.0); `nix` and `libc` on
  Linux (MIT), already pulled in by other crates.

## References

- Linux `Documentation/networking/segmentation-offloads.rst`; `virtio_net_hdr`.
- wireguard-go's TUN offload, which `tun-rs` ports.
- quinn-udp: <https://github.com/quinn-rs/quinn/tree/main/quinn-udp>.
