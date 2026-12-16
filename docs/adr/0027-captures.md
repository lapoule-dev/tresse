# 0027 — Captures for Wireshark

Status: accepted. Point 6 of the plan of
`docs/research/network-core-hypotheses.md`; uses the trace of ADR 0025.

## Context

The paths' behaviour has to be readable with the tools network people
already use, in the simulator and in the field, without a format of our
own to learn and without the users' data leaving their device.

## Decision

- **One dissector**, `tools/wireshark/tresse.lua`, for the tresse header
  on UDP port 51820 (full and compact forms, the first control frame's
  type) and for the trace records of ADR 0025 on UDP port 51821, each
  decoded per kind. The header is in clear on the wire (BRIEF section 5),
  so a capture taken on any interface with `tcpdump` reads the same way.
- **One writer**, `tresse_relay::pcap`: pcapng, one section, raw IPv4.
  Each datagram is written as the UDP datagram it is, between made-up
  addresses that name the path and the direction (`10.<path>.0.1` the
  client, `10.<path>.0.2` the PoP). Trace records go from
  `10.255.0.<end>` to port 51821.
- **No user data.** A data packet is cut after its header; the record
  keeps its length on the wire. Control packets carry only tresse's own
  frames and are written whole.
- The simulator writes such a capture of any run (`World::capture`): what
  both ends sent, before the links drop or delay anything, and what both
  sessions recorded.

No new dependency: the writer is a hundred lines over `std::io::Write`.

## Verified

`scripts/wireshark-check.sh`, in CI: a simulated run of 2 s on two paths;
tshark with the dissector reads each of the 6577 datagrams as tresse with
its path and sequence number, 552 `PATH_STATUS` frames, 100 path samples,
and reports nothing malformed. `crates/tresse-sim/tests/capture.rs` checks
that the capture holds as many datagrams as the links were given and none
of the flow's payload.

## Not done

- Capture from the running client and PoP (`tresse-io`), and from the
  phone through the C interface: the writer is ready, the hooks are not.
- Control frames beyond the first one's type, and the hop envelope, are
  not decoded.
- The capture shows what was sent, not what arrived: losses on the links
  are seen through the sequence numbers the peer acknowledges, not as
  missing packets. A capture at both ends of a real link shows both.
- Seen while reading the first capture: the simulated client records a
  host pause of 140 ms at the start of a run, which is the time the world
  takes to open its paths. It is an artefact of the simulator to remove,
  not a behaviour of the protocol.
