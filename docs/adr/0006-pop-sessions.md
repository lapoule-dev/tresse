# 0006 — PoP: dispatch, admission and identity of sessions

Status: accepted (PR 7).

## Context

The PoP terminates one session per device, reachable over several paths
whose addresses change (NAT, roaming, relays later). It must stay silent
towards strangers, refuse replays, and keep a device's identity across
reconnections (BRIEF section 4d, ADR 0002).

## Decision

- **One socket, one dispatcher.** The dispatcher reads the session id from
  the header without authenticating it, only to pick the session; the
  session's driver verifies the MAC before any state changes (ADR 0005).
  A datagram of no known session is tried as a handshake; anything else is
  dropped without an answer.
- **Admission.** Handshake packets must carry a MAC under the key derived
  from the PoP's public key. Only devices whose static key is listed in the
  configuration are answered. The device's first Noise message carries a
  timestamp (microseconds of its wall clock); the PoP answers only if it is
  greater than the last one accepted from that device, so a replayed first
  message gets no answer and creates no state. At most 200 handshakes a
  second are answered (each costs Diffie-Hellman); WireGuard's cookie reply
  can replace this cap if it proves too blunt.
- **Identity.** A device keeps its session id and inner address across
  handshakes. A new handshake replaces the running session (new keys, new
  driver); the old one is shut down.
- **One key per node.** The same X25519 static key serves the tresse
  handshake (Noise IK) and the embedded WireGuard. Both are Noise protocols
  with distinct protocol names, so their hashes and keys are domain
  separated; one key means one line of configuration per device.
- **Inner addresses.** Each device has one IPv4 address. The TUN router
  sends packets to the session that owns the destination; a session's
  packets reach the TUN only with its own source address (as WireGuard's
  allowed IPs). IPv6 inside the tunnel is not routed in the MVP.
- **NAT is the host's**: `scripts/pop-nat.sh` installs an nftables
  masquerade and MSS clamping. The daemon does not touch the firewall.

## Consequences

- The replay protection relies on the device's clock moving forward; a
  device whose clock jumps back cannot reconnect until it passes its last
  accepted timestamp. The PoP keeps timestamps in memory only: after a PoP
  restart, a first message captured before it can be replayed once, which
  creates a session nobody can use (the keys need the device's private key)
  and is replaced at the device's next handshake.
- Paths are learnt from authenticated datagrams; the address-change gap
  noted in ADR 0005 applies, and closes with the relay (PR 14).
