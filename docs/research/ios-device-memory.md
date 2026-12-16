# iOS on a device: memory budget and behaviour

Date: 2026-12-16. Status: **framing**, nothing run on a device. Spike S1 of the roadmap (on-device
check) is still open. The iOS tunnel is on main and the iOS workflow is green there (0.1.0). One
figure exists, measured on Linux through the FFI (ADR 0031): 2.4 MiB idle and 2.8 MiB under a
flood with the PoP gone, with no TCP connection open, so without the user-space TCP stack's buffers.

## Question

The packet tunnel extension on iOS runs under a memory ceiling that is not published by Apple and
is reported by developers at about 50 MiB on recent iOS versions. Does tresse, at its configured
caps, fit with margin? And do the multipath assumptions hold on a real phone (sockets bound to an
interface, background, sleep, handover)?

## Hypothesis

H-IOS-1. The sum of tresse's bounded structures at their caps exceeds the ceiling with today's
desktop defaults. A mobile profile with smaller caps fits.

H-IOS-2. Binding a UDP socket to the cellular interface while Wi-Fi is up works from the extension
(`NWConnection` with `requiredInterface`, or `IP_BOUND_IF`), and keeps working across Wi-Fi joins
and leaves.

H-IOS-3. Behaviour in background and after device sleep (timers delayed, sockets closed) is
handled by host-pause detection (PR 17) without false path failures.

## Method

1. **Worst-case sum on paper**, then measured, of every bounded structure at its cap:
   - smoltcp sockets of the user-space TCP stack (bounded at 16 MiB in ADR 0012);
   - reinjection stash (`HOST_STASH`, 1 MiB);
   - stream windows (per stream × max streams);
   - FEC state (`MAX_FLOWS` = 32 flows × window);
   - UDP reorder buffers (up to 1024 flows × buffer);
   - fragment reassembly, ingress queue, transmit items (1024);
   - code, Rust allocator overhead, Swift side.
   Output: a table with the formula, the desktop value and the proposed mobile value.
2. **On device** (iPhone, current and previous iOS): run the tunnel under a stress test
   (many flows, loss, reordering) and record the resident memory high-water mark with Instruments
   and `os_proc_available_memory`.
3. **Bound sockets**: one Wi-Fi and one cellular path; join and leave Wi-Fi; switch cellular
   technology; check that both paths stay up and that traffic follows.
4. **Background and sleep**: lock the screen for 1, 5, 30 min; measure reconnection time and any
   false standby or close.

## Success criteria

- Measured high-water mark ≤ 70 % of the observed ceiling under stress, with the mobile profile.
- Both paths usable from the extension with Wi-Fi joined, in at least 9 of 10 trials.
- After sleep, both paths back within 2 s of wake with no session restart.

## Decision

Pending. A `mobile` configuration profile with caps chosen from step 1 is the expected outcome;
it is a prerequisite to calling iOS supported.

## Sources

Cited from prior knowledge, not re-read for this sheet.

- Apple developer forums and Network Extension documentation (packet tunnel provider; memory
  limit reported by developers, not documented as a number by Apple).
- Apple `NWParameters.requiredInterface`, `NWPathMonitor`, `os_proc_available_memory` documentation.
- ADR 0012 (user-space TCP stack and its bound), ADR 0013 (stash), ADR 0018 (FEC).
