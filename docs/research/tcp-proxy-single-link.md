# Value of the TCP proxy on a single link

Date: 2026-12-16. Status: **framing**, nothing run.

## Question

`docs/reports/tcp-proxy.md` shows a large gain under loss (34.1 against 1.8 Mbit/s) with
bonding. Does terminating TCP at the client and at the PoP bring value when there is only one link,
and in particular after short outages, where end-to-end TCP backs off exponentially?

## Hypothesis

H-PROXY-1. After an outage of a few seconds, end-to-end TCP waits for its next backed-off
retransmission timer (RTO doubled at each expiry, RFC 6298) before resuming, often seconds after
the link is back. With the proxy, the tunnel's own probing detects the return within one probe
interval and the local TCP legs, which saw no loss, resume at once.

H-PROXY-2. Under steady random loss on one link, the split connection keeps each leg's loss
reaction local, which raises goodput, as performance-enhancing proxies do on satellite links.

H-PROXY-3. The gain does not hold for traffic already on QUIC or other UDP protocols, which the
proxy does not terminate; the report should say what share of a typical user's traffic that is.

## Method

1. Single emulated link, three set-ups on the same path: TCP over plain WireGuard; TCP over tresse
   without the proxy; TCP over tresse with the proxy.
2. Outages of 1, 5, 10 and 30 s during a bulk transfer and during a request/response loop. Measure
   time from link return to first byte delivered and to 90 % goodput.
3. Steady random loss 0.1 %, 1 %, 3 % and bursty loss (Gilbert-Elliott); measure goodput.
4. Repeat with N runs as in `bench-statistics-baselines.md`; Linux and macOS client TCP stacks.

## Success criteria

- With the proxy, resume after a 5 s or 10 s outage at least 2× faster than TCP over plain
  WireGuard, median of N runs.
- No regression without outage or loss (CPU and delay overhead stated).

## Decision

Pending. If confirmed, the single-link mode becomes a stated product feature ("stays usable through
short outages") and the report says plainly where it does not apply (QUIC, end-to-end encryption
of transport headers).

## Sources

Cited from prior knowledge, not re-read for this sheet.

- RFC 6298 (computing TCP's retransmission timer, exponential backoff).
- RFC 3135 (performance-enhancing proxies intended to mitigate link-related degradations).
- S. Schuetz et al., *TCP response to lower-layer connectivity-change indications*, IETF draft
  draft-schuetz-tcpm-tcp-rlci (expired), which states the backoff problem after reconnection.
- `docs/reports/tcp-proxy.md`, ADR 0011, ADR 0012.
