# 0022 — The C interface carries packets; Rust keeps the sockets

Status: accepted (feat/ffi).
Date: 2026-12-15

## Context

The iOS and Android shells must run the same client as Linux. The plan
foresaw an I/O-free C interface (datagrams and timers crossing the
boundary), with sockets and the event loop written again per platform.
Since then the client grew a driver, a user-space TCP proxy, a UDP relay
with repair and an ingress queue: all of it Tokio code above the I/O-free
core, none of it specific to Linux except the TUN, the routes and the USB
scan.

## Decision

- **The boundary is the IP packet, not the datagram.** `tresse-ffi`
  exposes seven C functions (`include/tresse.h`): start from a TOML
  configuration, hand a packet in, receive packets through a callback,
  bring a path up or down, read the state as JSON, stop.
- **Rust owns everything below.** The library runs its own Tokio runtime
  (two threads) with the portable client, `tresse-client::tunnel`, which
  the Linux daemon now uses too. UDP sockets are opened and bound per
  interface in Rust: by name on Linux and Android, by index on Apple
  systems (`IP_BOUND_IF`), the shell resolving the index.
- **Paths are the shell's to announce.** Only the platform knows when
  Wi-Fi or cellular comes and goes (`NWPathMonitor`,
  `ConnectivityManager`): it calls `tresse_path_up` / `tresse_path_down`.
- **The tunnel reconnects by itself**: the handshake is retried every
  second until `tresse_stop`.
- **The header is written by hand**, seven functions; a C program compiled
  against it runs in CI on Linux and macOS. No `cbindgen` dependency.
- **`unsafe` is confined to this crate** and to the dereferencing of the
  caller's pointers; each block states its contract.

## Consequences

- One client code path on every platform: what the simulator and the
  Linux tests prove is what a phone runs.
- The interface is not I/O-free, unlike the plan: an embedder that wants
  its own sockets uses `tresse-core` directly.
- Memory in an iOS extension (50 MiB ceiling) is to be measured on device
  with PR 12: Tokio with two threads, 1024-packet queues each way.
- The Apple fallback of the plan (`NWConnection` if `IP_BOUND_IF` is
  refused in the extension) is still open until gate S1 or PR 12 tests it
  on device.
