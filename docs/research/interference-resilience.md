# Resilience to interference and radio outages (civil use)

Date: 2026-12-16. Status: **framing**, nothing run. Scope: travellers and fixed sites facing
congested spectrum, radio interference, dead zones, tunnels, crowded events and network outages.
Out of scope: military use, counter-jamming, any form of transmission or interference by tresse.

## Question

Bonding helps against independent failures. Interference, a saturated cell or a regional outage
hit several links at once. What makes tresse degrade gracefully when the failures are correlated?

## Hypotheses

H-RF-1. **Decorrelate by spectrum and technology, not only by carrier.** Two SIMs from two
operators on the same band and the same tower fail together; a cellular link plus a satellite link,
or Wi-Fi in 5 GHz plus cellular in sub-GHz, rarely do. Path selection for RT duplication should rank
pairs by expected independence (technology, band, operator, ASN), not only by delay.

H-RF-2. **Common-failure detection.** When two or more paths degrade within the same second, the
cause is shared (local interference, host, power, a common upstream). The right response differs
from a single-path failure: do not move all traffic onto the remaining degraded paths, hold
redundancy within budget, and lengthen timers instead of shortening them.

H-RF-3. **Radio indicators help where the OS exposes them.** On Android, `CellSignalStrength`
gives RSRP, RSRQ and SINR; on Linux with a modem, ModemManager does. A falling SINR with a stable
RSRP indicates interference rather than distance. iOS exposes only the radio access technology, so
the core must not depend on these indicators; they are hints to the estimator.

H-RF-4. **A poor-link mode.** Below a delivery threshold on every path: smaller packets (less loss
per packet under bursty errors), stronger FEC within the budget, no shadow copies, no probes beyond
one per path per interval, RT kept, bulk deferred.

H-RF-5. **No retransmission storm.** Resends, reinjection and FEC repairs must not grow with loss
without bound; the redundancy budget of `decision-model-safety.md` caps them.

H-RF-6. **A delay-tolerant mode for some flows.** Messages, uploads and synchronisation can wait
for a window of connectivity (store and forward in the client, resume at the PoP), as in delay
tolerant networking, rather than fail.

H-RF-7. **No dependence on GNSS time.** Nothing in tresse may assume a correct GPS clock: GNSS can
be degraded or spoofed in some regions and in some vehicles. Timers are monotonic; clock offset is
estimated between peers (PR 39), not taken from the system clock.

H-RF-8. **Mesh as a fallback.** The trusted-phone pooling and the mesh paths of the roadmap add
links on other spectrum (Wi-Fi Aware, Bluetooth) towards a neighbour who may have coverage.

## Method

1. Simulator scenarios with correlated failures: two paths losing together (shared Gilbert-Elliott
   state), a band-wide degradation, a full outage of 1, 5, 30 s, a slow degradation over a minute.
2. Measure, against today: time to recover full goodput after the event, bytes sent per byte
   delivered during the event, RT p99 delay, number of state changes.
3. Field traces in hard places: train tunnels, stadium or festival, rural edge of coverage, with the
   radio indicators logged next to the tresse metrics (Android and Linux only).
4. Check that the jamming detection literature's consistency test (delivery ratio against signal
   strength) separates interference from congestion on those traces.

## Success criteria

- In correlated-failure scenarios, bytes sent per byte delivered stays under 1.5 and no path goes
  through more than one state change per dwell period.
- After an outage of up to 30 s, goodput is back to 90 % within 2 s of the radio's return.
- The poor-link mode improves RT delivery under bursty loss without lowering bulk goodput when
  conditions are good (it must not trigger then).

## Decision

Pending. First step: add correlated failure scenarios to the simulator and the redundancy budget;
radio indicators come after the estimator exists to consume them.

## Sources

Cited from prior knowledge, not re-read for this sheet.

- W. Xu, W. Trappe, Y. Zhang, T. Wood, *The feasibility of launching and detecting jamming attacks
  in wireless networks*, MobiHoc 2005 (consistency checks between signal strength and delivery).
- 3GPP TS 36.214 and TS 38.215 (definitions of RSRP, RSRQ, SINR for LTE and NR).
- RFC 4838 (delay-tolerant networking architecture); RFC 9171 (Bundle Protocol version 7).
- E. N. Gilbert, 1960; E. O. Elliott, 1963 (burst loss model, used for correlated scenarios).
- Android `android.telephony.CellSignalStrengthLte` and `CellSignalStrengthNr` documentation.
