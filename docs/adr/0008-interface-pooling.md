# 0008 — Pooling of tethered phones

Status: accepted (PR 10).

## Context

A traveller's laptop can borrow the cellular links of the phones plugged
into it (USB tethering). They come and go while the client runs: cables
are pulled, phones are swapped, DHCP takes a few seconds. Each must become
a path without a restart, and a vanished one must not open an outage.

## Decision

- **Detection by sysfs, no new dependency.** The client scans
  `/sys/class/net` every `scan_ms` (1 s). An interface qualifies when its
  operational state is `up` (or `unknown`, as some USB drivers report) and
  its driver is one of `rndis_host`, `cdc_ncm`, `cdc_ether`, `ipheth`, or
  its name starts with a configured prefix. It is pooled once it has an
  IPv4 address (`ip -4 addr show dev`). Netlink notifications would react
  faster; polling is simpler and enough next to DHCP's own delay.
- **A vanished interface is closed at once** (`Session::close_path`,
  `DriverHandle::remove_path`), not left to the silence detector, and its
  socket is released. Interactive traffic is already duplicated on another
  path; bulk moves at its next packet.
- **A returning interface gets a fresh path id.** The PoP keeps a closed
  path's replay window; reusing the id would have the new path's first
  sequence numbers refused as replays. Resetting the window on the PoP
  would let an old capture reopen a path, so ids are not reused within a
  session until the 256 are exhausted.
- **Unknown carrier.** A phone's operator is not visible from the laptop:
  pooled paths carry carrier 0, which the scheduler treats as not
  correlated with anything.
- **The PoP address** of pooled paths is `[usb] pop`, or the first
  configured path's. Each pooled socket is bound to its interface and
  follows that interface's routes. With `[usb]` and no `[[path]]`, the
  client waits for a phone and handshakes through it.
- At most `max_paths` (4) pooled paths; the session holds 8 in all
  (ADR 0003).

## Consequences

- Detection takes up to one scan after DHCP: 0.6 s measured in the
  namespace test with `scan_ms = 200`.
- Several phones of the same operator are not known to be correlated; the
  scheduler may duplicate interactive traffic on two of them. Reading the
  operator from the phone (Android exposes it over ADB, iPhone does not)
  is left for later.
