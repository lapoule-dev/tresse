# 0018 — Forward error correction of interactive flows

Status: accepted (PR 10f).
Date: 2026-12-15

## Context

A relayed UDP flow (ADR 0014) is unreliable: a datagram lost between
client and PoP is lost, and the application's own recovery handles it end
to end. For a call, a video call or a game that recovery comes too late
or not at all: a retransmission costs a round trip the jitter buffer does
not have, and most media is not retransmitted. Mobile links lose a few
per cent of packets, often in bursts. Duplication (the `Rt` class) covers
a loss on one path, at twice the bytes, and only for flows the classifier
recognises by their marking or port. Most calls are not marked and use
random ports (WhatsApp, Teams, FaceTime, social apps), and many are
encrypted end to end: whatever protects them cannot depend on their
protocol.

## Decision

- **A sliding-window random linear code over GF(256)**, written in-house
  in `tresse-adapt::fec` (`no_std`, no allocation, no floating point, no
  panicking path; log/exp tables built at compile time). It is
  systematic: frames go out as they are, and now and then a **repair**, a
  random linear combination of the last frames sent. The receiver keeps
  the frames and the repairs it got and solves for the missing frames by
  Gaussian elimination. A repair carries its window (`first`, `count`) and
  an index; its coefficients are derived from them by a hash, never zero,
  so they are not sent.
- **The code works on relay frames as bytes**, after encoding: it knows
  nothing of what the flow carries and serves every interactive flow
  alike. A frame is coded as `[length u16][bytes]`, padded with zeros to
  the longest in the window; a frame too large to code is coded as an
  empty one by both ends and crosses unprotected.
- **Wire**: bit 3 of the relay frame's kind marks a protected frame (the
  address family keeps bits 0 to 2). A kind with both mode bits set, until
  now refused, is an FEC frame of the flow: `[flow u32][kind][body]`, op 1
  a repair `[first u16][count u8][index u8][coded]`, op 2 the receiver's
  report `[loss per thousand u16][longest burst u8]`.
- **Per flow in the driver** (`tresse-io::fec`): an encoder of the last 64
  frames each way the flow is protected, a decoder of 128 frames and 16
  repairs; at most 32 protected flows per session. A new flow takes the
  place of the one unused longest only if that one has been idle for 1 s;
  otherwise it crosses unprotected, so a burst of new flows neither evicts
  the calls in progress nor sets up and forgets a codec per frame. Frames repairs give back are delivered like received ones,
  before the reorder buffer (ADR 0016), and a late copy of a frame already
  given back is dropped.
- **Repairs follow the loss the receiver reports**: about twice the loss
  measured before repair, plus a floor of 1 in 16, at most 1 in 2, and at
  least what the longest burst needs within the window. A worse report is
  followed at once, a better one an eighth of the way: losses come in
  bouts, and a quiet minute must not leave the next bout unprotected.
  Before any report a flow is protected for 5 % loss. A frame counts as
  lost in the report 16 frames after the highest received (past the
  reordering between paths), so the first report comes within about 80
  frames. A flow that sent frames and no repair for 60 ms (250 ms while no
  loss is reported) sends one; a flow that stops with frames not yet
  covered sends as many repairs as they call for, and one more, 30 ms
  after its last frame (at most 4). Repairs go as striped payloads: a
  repair on one path gives back a frame lost on another.
- **Repairs take only spare room.** A repair is sent only when no path in
  service builds a queue (one-way delay, smoothed over 8 packets, within 10 ms of its minimum) and
  the paths together stay under half their windows
  (`Session::has_spare`); otherwise no repair goes for 250 ms. A flow
  whose own frames the paths refused sends no repair for a second. Losses
  on a full link are congestion, and repairs sent in answer would only add
  to it: without these rules, a flow at three quarters of the links'
  capacity collapsed under its own repairs (see the report).
- **Which flows**: every relayed flow is protected from its first
  datagram, so a call is protected from its first packet. Once 32
  datagrams were seen, a flow stays protected if the classifier calls it
  interactive (marking, known ports) or if it is two-way with balanced
  bytes (at most 8 to 1 either way): calls, video calls, games. A
  download or an upload is one-sided (acknowledgements against full
  packets), recovers its own losses, and loses its protection. The client
  decides (`[udp] fec = true`, the default); the PoP protects the replies
  of a flow whose datagrams arrive protected. Marked flows stay duplicated
  (`Rt`) and are protected on top; unmarked interactive flows are striped
  (ADR 0016) and protected.

## Consequences

- Over two loopback paths losing about 8 % each (5 % at random and bursts
  of 3 on average), an unmarked 2.4 Mbit/s two-way flow loses 7 to 10 %
  of its datagrams each way without protection, and none to 0.7 % with
  it, at 25 to 40 % of repair overhead; a marked call loses 3 to 5 %
  despite its duplication, and none with protection.
- A link cut costs a striped flow nothing, protected or not: what was
  sent on the cut path is reinjected on the other (ADR 0013).
- What stays lost is a burst longer than the repairs a window holds, or
  one in the first frames, before the first report.
- The coding costs about 14 µs of CPU per 1000-byte frame (encode, repair
  and decode together, release build), and memory: about 90 kB to send
  and 200 kB to receive per protected flow, 32 flows per session at most.
  Vectorising the field arithmetic is left to the offload work.
- A protected flow that fills the links gets almost no repairs: the
  protection gives way to the flows' own bytes.
