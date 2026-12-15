# 0003 — Embeddable core: no_std, no allocation, no floating point

Status: accepted
Date: 2026-12-13

## Context

The core must run in a phone's tunnel extension under a tight memory ceiling, in a Linux daemon, and must stay usable inside a kernel or on embedded hardware later. Kernels have their own allocation rules (fallible, context-dependent) and forbid the FPU in most contexts.

## Decision

`tresse-proto` and `tresse-core` (and later the I/O-free part of `tresse-node`):

- are `#![no_std]` and do **not** depend on `alloc`;
- never allocate: every table has a fixed capacity, set by const generics with sensible defaults (for example sent-packet history, number of paths, deduplication window). A whole session is a plain value the caller places wherever its environment wants: stack, heap, `kmalloc`, a static, a memory pool;
- use no floating point: rates, ratios and smoothing are fixed-point integers;
- have no panicking path in production code (`unwrap`, `expect`, indexing that can fail, unchecked arithmetic that can overflow): errors are values, out-of-range input is clamped or rejected;
- take time and randomness from the caller.

CI builds both crates for `x86_64-unknown-none` (no operating system) to keep this true.

## Consequences

- Capacities are compile-time choices; a platform that needs other sizes instantiates other parameters. Over-capacity is handled explicitly (oldest entry evicted, or the operation refused), never by growing.
- Crates around the core (`tresse-io`, `tresse-pop`, `tresse-client`, `tresse-crypto`, the FFI) may use `std`.
- iOS has no third-party kernel code; there the constraint that matters is the extension's memory ceiling, which fixed capacities make predictable.
