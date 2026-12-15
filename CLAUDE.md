# tresse — working rules

Read `BRIEF.md` (the specification) and `ROADMAP.md` (the pull-request sequence) before any change.

## Conventions

- English for code, documentation and commit messages.
- One pull request per roadmap line. Pull requests are stacked: one branch per pull request, based on the previous one.
- Branches: `feat/<name>` for features, `fix/<name>` for fixes.
- No AI attribution anywhere: no `Co-Authored-By` trailer, no session link, no "generated with" footer, in commits or pull requests.
- Rust for everything. Swift (iOS) or Kotlin (Android) only where the platform makes it unavoidable: the tunnel or VPN entry point, APIs that exist only in those languages (Wi-Fi Aware on iOS), and thin UI. Every such file states in its header why it cannot be Rust.

## Architecture rules

- `tresse-proto`, `tresse-core` and `tresse-node` are I/O-free: no socket, no clock, no async runtime. They are driven by events (`on_datagram`, `on_timer`) and return actions (send on a path, deliver, set a timer). Time is passed in.
- `tresse-proto` and `tresse-core` are `no_std` without `alloc`, use no floating point and have no panicking path: fixed capacities through const generics, the caller owns the memory (ADR 0003).
- `unsafe` is forbidden outside platform adapters and FFI; where it appears it is justified in a comment.
- Verify the header MAC before any state update. Stay silent towards invalid packets.
- Never send more than 3× the bytes received to an unvalidated address.
- Bounded memory: every queue and table has a configured cap.
- No new dependency without agreement; the agreed list is in the implementation plan of each pull request.

## Before every commit

```
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo deny check
```

## Records

- One architecture decision = one short record in `docs/adr/NNNN-title.md`.
- One measurement = one report in `docs/reports/`.
- One experiment = one sheet in `docs/research/`.
- Say plainly when a target is not met, with the measurements. Never weaken a principle of BRIEF section 4 to pass a criterion.
