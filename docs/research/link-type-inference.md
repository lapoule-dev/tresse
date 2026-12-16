# Inferring the type of a link from its behaviour

Date: 2026-12-16. Status: **framing**, nothing run.

## Question

Can tresse tell a satellite link from a cellular, Wi-Fi, tethered or wired one, with a stated
confidence, from what it can observe? And what would it do with the answer?

## Use

- Choose starting parameters (initial RTT, window, FEC, warm-up) instead of one default for all.
- Rank pairs for RT duplication by independence (`interference-resilience.md`, H-RF-1).
- Treat known periodic events as expected (Starlink reconfiguration every 15 s) rather than as
  failures.
- Treat metered links as backup by default (ADR 0015 point 2; today a manual `metered = true`).

## Hypotheses

H-LT-1. **Declared sources first.** The OS often knows: interface type on Linux (`wwan`, `wlan`,
`eth`, USB tethering), `NWPath.usesInterfaceType` and `isExpensive` on iOS, `NetworkCapabilities`
transport and `NET_CAPABILITY_NOT_METERED` on Android. These are cheap and usually right.

H-LT-2. **Address and network clues, seen from the PoP.** The source ASN of the path's public
address (Starlink AS14593, mobile operators), carrier-grade NAT space 100.64.0.0/10 on the client
side, phone hotspot subnets (172.20.10.0/28 on iPhone, 192.168.43.0/24 on older Android).

H-LT-3. **Behavioural signatures**, in order of reliability:
- geostationary satellite: minimum RTT ≥ 550 ms;
- Starlink: RTT and rate jumps aligned on a 15 s period;
- cellular: delay that rises after idle (radio resource state promotion), rate that varies by tens
  of percent within seconds, deep buffers;
- Wi-Fi: delay spikes without loss (retries, aggregation), bursts of arrivals;
- wired: low and stable minimum RTT, little jitter.

H-LT-4. **Rules, then a small classifier.** A rule table covers the declared and address cases;
a small model (decision tree on features such as min RTT, RTT variance, periodicity, idle penalty,
loss burstiness) covers the rest. Output: class and confidence; below a threshold, "unknown" and
default parameters.

## Method

1. Collect labelled traces: each link type, several operators and places, with the OS's declared
   type as label when trusted. Store features only, not addresses or locations.
2. Measure the rule table alone, then rules plus classifier: accuracy per class, confusion matrix,
   time to a confident answer.
3. Measure the use: start-up time to full goodput and early loss with typed starting parameters
   against the defaults.

## Privacy

Classification runs locally on the client, or on the PoP for its own sessions; nothing leaves the
pair. ASN lookups use a local table, not an online service. Traces keep features, not addresses.

## Success criteria

- ≥ 95 % accuracy on declared and address cases, ≥ 80 % on behaviour alone after 10 s of traffic,
  with "unknown" preferred to a wrong answer.
- Typed starting parameters shorten the time to full goodput by at least 20 % on satellite and
  cellular without harming the other types.

## Decision

Pending. Rules first (no dependency, no model); the classifier only if behaviour alone is needed
and the traces show it reaches the bar.

## Sources

Cited from prior knowledge, not re-read for this sheet.

- RFC 6598 (shared address space 100.64.0.0/10).
- N. Mohan et al., *A multifaceted look at Starlink performance*, The Web Conference 2024
  (15 s reconfiguration period).
- J. Huang et al., *A close examination of performance and power characteristics of 4G LTE
  networks*, MobiSys 2012 (radio resource state promotion delay).
- K. Winstein et al., Sprout, NSDI 2013 (variability of cellular rate).
- Apple `NWPath` and Android `NetworkCapabilities` documentation.
