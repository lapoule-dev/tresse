# 0031 — The tunnel library under an extension's memory limit

Status: accepted. Amends ADR 0022 (the write callback).

## Context

On iOS the tunnel runs in a network extension, which the system ends
when its memory passes a limit (50 MiB on recent systems, 15 MiB on
older ones; the figure is not published and is read as an order of
magnitude). Nothing measured what the library holds, and the write
callback crossed the boundary once per packet: one `Data` and one
`writePackets` call each.

## Measurements before

A counting allocator around the library (`crates/tresse-ffi/tests/
memory.rs`), the PoP in another process so that only the client side is
counted:

- idle, session up: 2.4 MiB;
- **PoP gone while the shell keeps handing packets: 33.6 MiB.** The
  queue towards the tunnel held 1024 packets, and nothing bounded a
  packet below 64 KiB;
- one packet larger than the tunnel's MTU ended the session (the device
  buffer of 2048 bytes refused it as an invalid argument).

## Decision

- **Packets above the tunnel's MTU are refused at `tresse_packet_in`**
  (they return false, as a full queue does). A shell never has one to
  give: the system cuts to the MTU it was told.
- **The queue towards the tunnel holds 256 packets** (was 1024): with
  the MTU bound, at most 350 kB wait there. At 1380 bytes that is 30 ms
  of a 100 Mbit/s flow; beyond it the inner transport is told by loss,
  as at any full router.
- **Packets go to the shell in batches**: `tresse_write_fn(ctx, packets,
  lens, count)`, up to 64 at once, whatever the tunnel had ready. The
  Swift shell builds the `[Data]` and calls `packetFlow.writePackets`
  once per batch (the API takes an array for that purpose).
- **Two blocking threads at most** in the runtime (512 by default, each
  with its stack).
- **A budget, tested**: 3 MiB idle, 4 MiB at any time, in
  `tests/memory.rs` (release build, own process).

## Measurements after

| | Before | After |
|---|---|---|
| idle, session up | 2.4 MiB | 2.4 MiB |
| 10 000 packets/s each way, 1200 bytes | — | peak 2.4 MiB |
| PoP gone, shell floods | 33.6 MiB | 2.6 to 2.8 MiB |
| packet above the MTU | session ended | refused, session up |
| write calls for 29 993 packets | 29 993 | 6 382 (4.7 packets a call) |

## Limits

- The counter sees the Rust heap: not the stacks (two workers), not what
  Swift and the system hold for the extension. The whole is to be read
  on a device (Xcode's memory gauge, or `os_proc_available_memory`).
- The Swift side of the batch is compiled by the macOS CI job and not
  run there: no packet flow exists without a device.
- Inbound (shell to Rust) is still one call and one copy per packet:
  small next to the cipher.
