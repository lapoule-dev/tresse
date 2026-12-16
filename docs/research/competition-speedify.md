# Competitive analysis: Speedify

Date: 2026-12-14. Desk research, no hands-on test by the author of this
sheet. Hypothesis to test: tresse can beat Speedify on continuity, on
usability and on openness, not only match its feature list (BRIEF
section 1, "Where tresse must differ from Speedify").

## Method and caveats

- **Vendor material is a claim, not evidence.** Most of what is written about
  Speedify comes from Connectify's own blog, support site and App Store
  listing. Every such statement is marked *(vendor)* below. Speedify also
  publishes curated pages of positive reviews; they are not used here.
- **Independent sources are thin.** Mainstream reviews test Speedify as a
  VPN, rarely the bonding, almost never phone pooling. User reviews
  (Trustpilot, App Store) are few and self-selected.
- **First-hand report.** The project maintainer finds Speedify hard to use
  and poorly designed (2026-12-14). This is the only first-hand report here.
  It must be turned into a measured protocol (last section) before it is
  used as an argument.
- No Reddit thread or controlled benchmark of Pair & Share was found by the
  searches. This is a gap, not an absence of problems.

## The product

| | Fact | Source type |
|---|---|---|
| Vendor | Connectify, Inc., Philadelphia, United States | Privacy policy |
| Code | Proprietary client and protocol; cannot be configured by hand on other platforms | Reviews |
| Platforms | iOS, Android, Windows, macOS, Linux (Ubuntu, Raspberry Pi OS; headless CLI and Python API), routers (OpenWrt on x86_64 and aarch64 only, from version 14.9.1) | Vendor |
| Modes | Speed (bonding), Redundant (each packet on several links, first copy wins), Streaming (priority to real-time flows) | Vendor |
| Pooling | *Pair & Share*: Speedify users on one Wi-Fi network or one personal hotspot share their 4G/5G both ways, iPhone and Android mixed; host-set speed cap; firewall rules for shared traffic | Vendor |
| Scale claims | Up to ten phones pooled on one iPhone; the Miri X510 router takes 7 direct links plus cellular shared from up to 20 phones (USD 1,995 with 3 months of service) | Vendor |
| Servers | Shared network (50+ locations), dedicated servers (run by Speedify), **self-hosted server** (Docker on Linux, a VM or own hardware) | Vendor |
| Recent releases | 16.5 (April 2026, custom dashboard), 16.9 (June 2026, faster Windows adapter, Pair & Share error handling fixes), 17.0 (July 2026, contents not found) | Vendor |

## Price

Figures from third-party aggregators disagree; the official store page was
not read directly. To be checked on speedify.com before quoting.

| Plan | Price found | Source |
|---|---|---|
| Free | 2 GB a month, no card; not advertised on the pricing page in May 2026 | Reviews, aggregator |
| Individual (5 devices) | USD 14.99 a month; 7.49 a month yearly; 4.99 a month over 3 years | Aggregator (May 2026), Security.org (2026) |
| Dedicated server (Teams) | USD 75 a month yearly, 120 a month monthly | TechRepublic (undated) |
| Self-hosted server | Personal (5 devices): USD 40 a month or 300 a year; Enterprise (1,000 devices): 120 a month or 900 a year | Vendor |
| Router | Separate router licence, price not found | Vendor |
| Family, Teams seats | Not found from an official source | |

Reading: self-hosting is not free. A traveller who wants their own server
pays the client subscription **and** USD 300 a year for the server licence,
on top of the VM.

## Stability: claims and evidence

| Claim *(vendor)* | Independent evidence |
|---|---|
| Failover in under a second when a link drops | None found. No independent measurement of rerouting delay. |
| "Unbreakable" connection | App Store reviews (Denmark, UK): the VPN is "quite often gone" and does not reconnect on its own; users find the app disconnected. |
| Bonding adds speed | Mixed. Gizmodo (2026): bonding more than doubled speed, but the VPN alone is weak and loses more with server distance. PCWorld (Speedify 10): about 44 % of base speed on one link; an older PCWorld test: 23 %. vpnoverview (2025): 1/10 on speed, too slow to complete a test. An Italian forum user: failover worked, bonding gave no gain and lost about 200 Mbit/s. |
| Redundant mode cuts latency by up to 40 % | Not reproduced. Speedify itself says it cannot shorten physical distance. One review finds latency above 120 ms and advises against gaming. Redundant mode costs extra data in proportion to the number of copies; no measured ratio found. |
| Minimal battery cost (about 1 %) *(vendor lab test)* | One App Store user reports 10–15 % overnight with Speedify on, against 1–2 % with another VPN. Anecdotal. |
| Pair & Share works across iPhone and Android | No independent test found. Release 16.9 fixes its error handling. iOS documentation (BRIEF section 17a) suggests local links drop when the screen locks; nothing found on how Speedify handles that. |

## Usability: evidence

- **Simple case praised.** Reviews find the single-device case simple to
  try (TechRadar). Business reviews are positive (G2 4.2/5 over 10 reviews,
  Capterra 4.2/5 over 6).
- **Complex cases hard.** The maintainer's first-hand report: hard to use,
  poor ergonomics. The steps of Pair & Share, as described by the vendor,
  require the app and a subscription on every phone, the same local network
  or a hotspot set up by hand, and sharing enabled on each side.
- **Settings in network terms.** Speed, redundant and streaming modes,
  per-link priorities (always, backup, secondary), caps per link: the user
  must reason about links. The vendor's own advice to save battery is to
  switch cellular to "Backup", which gives up part of the bonding.
- **Silent failures.** Users find the tunnel down without having been
  warned (App Store).
- **Router and Linux paths.** OpenWrt support is limited to x86_64 and
  aarch64; on some builds the web UI fails and the CLI must be used
  (GL.iNet forum).

## Trust, billing and support

- **Trustpilot**: about 2/5 over 35 reviews. Recent complaints (January and
  April 2026) concern refused refunds, an annual renewal charged against the
  user's setting, and generic support answers. A small, self-selected
  sample.
- **Privacy**: no-log claims *(vendor)*; reviewers point to clauses that
  collect IP addresses and keep some personal data for six months; **no
  independent audit found**; United States jurisdiction. Cloudwards reports
  that Speedify failed its internal encryption test (method not checked).

## Comparison with tresse

Status: **measured** means a report exists in `docs/reports/`; **simulated**
means a deterministic simulation; **intention** means designed or planned,
not built or not measured.

| Area | Speedify | tresse | tresse status |
|---|---|---|---|
| Code and protocol | Proprietary | Open source; wire format, ADRs and reports public | Built |
| Server | Shared, dedicated, or self-hosted for USD 300–900 a year | Self-hosted PoP on a small VM, no licence | Built on Linux; GCP deployment kit planned (10e) |
| Privacy | No-log claim, no audit, US jurisdiction | Standard WireGuard crypto; keyless relays that cannot read what they carry | Crypto built; relays are intention (PR 14) |
| Continuity when one link is cut | "Under a second" *(vendor)*, not measured independently | 6–15 ms of perceived outage, no interactive loss | Measured under `netem` (gate B) |
| Interactive overhead | Redundant mode copies everything | Interactive duplicated on the two best uncorrelated paths only; bulk not duplicated | Measured under `netem` |
| Single-flow aggregation on unstable links | Bonding speed gains vary widely between reviews | Reliable streams over every path: +20–30 % over the best single link on three unstable mobile links | Simulated (PR 13) |
| TCP through outages | Acceleration proxy | TCP terminated at both ends, streams frozen through outages | Streams simulated; proxy is intention (10c) |
| Phone pooling | Pair & Share on one Wi-Fi network or hotspot, every phone runs Speedify | Mesh of keyless relays, up to five hops, lending tokens, fair share; USB tethering with no app on the phone | USB built (PR 10); mesh, tokens and fair share are intention (phase C) |
| iOS background pooling | Unknown | Unknown: spike S1 not run | Open |
| Usability | Simple single-device case; complex pooling and settings; silent disconnections | Target: no user action during a trip; pairing in under a minute | Intention; no user interface yet |
| Captive portals | Keeps the tunnel up while the user signs in | Accept once, replay automatically, store shared across devices | Intention, outside the MVP |
| Platforms | All major platforms and routers, today | Linux client and PoP; iOS and Android planned | Built on Linux only |
| Price | USD 5–15 a month, plus server licence to self-host | Free software; cost of a small VM | — |

## Reading

1. **Speedify's real strengths** are breadth and maturity: every platform,
   routers, a working cross-platform pooling feature, years of field use.
   tresse has none of this today. Pooling between phones is not a
   differentiator in itself.
2. **Its weaknesses, where evidence exists**, are the ones tresse is designed
   against: no independent measurement of continuity, connections that drop
   silently, settings expressed in network terms, a closed and unaudited
   protocol, and self-hosting sold as a paid add-on.
3. **tresse's advantage is so far on paper or in simulation**, except
   continuity under `netem`. Nothing yet compares the two on the same phone
   and the same trace, which is the MVP's decision gate.
4. **Usability is the cheapest place to win** and the one most often lost by
   technical projects. The current roadmap gives it one pull request (PR 20)
   at the end of phase C.

## Recommendations

- Run the decision gate early on Linux: Speedify's Linux client against the
  tresse client, same machine, same links, same `netem` and trace scenarios,
  with the bench of PR 9. This is possible now and needs no phone.
- Write down the maintainer's friction points with Speedify as a protocol
  (below) and run it on both products once tresse has a user interface.
- Do not claim "unbreakable", "no-log" or a latency gain without the
  measurement that supports it; Speedify's credibility gap is an
  opportunity only if tresse does not repeat it.
- Treat the self-hosted PoP as a product feature: one command or one click
  to deploy, or a hosted default with self-hosting as an option.

## Usability protocol (proposed)

For each product, two phones (two operators) and one laptop, a person who
has not used either:

| Measure | How |
|---|---|
| Actions to first protected call | Count taps and screens from install to a video call protected on two links |
| Time to pool a second phone | From "I want to use your 4G" to bytes flowing through it |
| Settings the user had to understand | List every setting touched or read |
| Silent failures per hour | Tunnel or pooled link down without notice, during a one-hour train trip |
| Manual reconnections per hour | Same trip |
| State readability | Can the user say, from the main screen, which links are in use and whether the call is protected? |
| Battery per hour | Both phones, screen off, pooling on |

## Sources

- Product and releases (vendor): [Speedify 16.9](https://speedify.com/blog/release-notes/introducing-speedify-16-9/), [Speedify 16.5](https://speedify.com/blog/release-notes/introducing-speedify-16-5/), [Pair & Share](https://speedify.com/enterprise/pair-and-share-cellular-connection-pooling/), [ten phones on one iPhone](https://speedify.com/blog/how-to/combine-10-cellular-internet-connections-over-the-air/), [MWC 2026](https://speedify.com/mwc26/), [App Store listing](https://apps.apple.com/us/app/speedify-fast-bonding-vpn/id999025824), [Wikipedia](https://en.wikipedia.org/wiki/Speedify)
- Servers and price: [self-hosted server explained](https://speedify.com/blog/enterprise-internet-bonding-software/what-is-speedify-self-hosted-server/), [self-hosted server overview](https://support.speedify.com/article/1011-self-hosted-server-overview), [Docker set-up](https://speedify.com/blog/enterprise-internet-bonding-software/speedify-self-hosted-server-docker-setup/), [self-hosted plans and pricing](https://speedify.com/blog/news/self-host-speedify-bonding-server-promo-save-30-percent/), [dedicated servers](https://speedify.com/for-teams/dedicated-vpn-servers), [pricing page](https://speedify.com/fr/pricing/), [xpay aggregator](https://www.xpay.sh/saas-pricing/speedify/), [TrustRadius](https://www.trustradius.com/products/speedify-vpn/pricing)
- Routers and Linux: [OpenWrt set-up](https://support.speedify.com/article/918-openwrt), [supported routers](https://support.speedify.com/article/926-what-routers-does-speedify-support), [headless Linux CLI](https://speedify.com/?p=60636), [GL.iNet forum](https://forum.gl-inet.com/t/unofficial-speedify-installer-for-openwrt-experimental/36911)
- Reviews: [Security.org 2026](https://www.security.org/vpn/speedify-vpn/), [TechRadar](https://www.techradar.com/reviews/speedify), [Tom's Guide](https://www.tomsguide.com/reviews/speedify-review), [TechRepublic](https://www.techrepublic.com/article/speedify-vpn-review/), [Gizmodo 2026](https://gizmodo.com/best-vpn/speedify), [PCWorld, Speedify 10](https://www.pcworld.com/article/3565169/speedify-10-vpn-review.html), [PCWorld, older review](https://www.pcworld.com/article/3256210/security/speedify-vpn-review.html), [vpnoverview 2025](https://vpnoverview.com/vpn-reviews/speedify-vpn/), [Cloudwards](https://www.cloudwards.net/speedify-review), [PrivacySavvy 2026](https://privacysavvy.com/reviews/vpn/speedify)
- Users: [Trustpilot](https://ca.trustpilot.com/review/www.speedify.com), [Trustpilot (Dutch)](https://nl-be.trustpilot.com/review/www.speedify.com), [App Store UK](https://apps.apple.com/gb/app/speedify/id999025824), [App Store Denmark](https://apps.apple.com/dk/app/id999025824), [G2](https://www.g2.com/products/speedify-teams), [Capterra](https://www.capterra.com/p/163341/Speedify-for-Teams/), [Italian forum](https://forum.fibra.click/d/28879-bonding-con-2-sim-4g5g)
- Battery and modes (vendor): [battery tests](https://speedify.com/blog/speedify-and-your-battery/), [battery usage](https://support.speedify.com/article/957-battery-use), [redundant mode](https://speedify.com/features/fix-packet-loss-redundant-internet-mode/), [latency handling](https://support.speedify.com/article/881-latency)
- Privacy: [privacy policy](https://speedify.com/privacy-policy/), [privacy settings](https://support.speedify.com/article/312-privacy), [TechNadu review](https://www.technadu.com/speedify-review/67835/)
