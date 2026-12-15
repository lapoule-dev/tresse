# Applications through the tunnel

`tests/e2e/apps.sh` runs what applications do, in network namespaces, through
a client and a PoP with two paths, the UDP relay and the TCP proxy on.
`tests/e2e/probes.sh` covers the packet level (ICMP, traceroute, TTL,
fragments); this one covers the uses.

## What is checked

| Use | How | Passes when |
|---|---|---|
| Name resolution | the system resolver (`getent`), its only server on the far side | a name resolves over UDP; a truncated answer is fetched again over TCP |
| HTTP, HTTPS (TLS 1.3) | `curl` by name, 20 MB down and 10 MB up | the content is unchanged (SHA-256) |
| A call | H.264 at 2.5 Mbit/s and Opus, RTP from `ffmpeg`, reflected by the far end, 12 s, link A cut from second 4 to 8 | at most 1 % of the packets lost each way |
| QUIC | one stream, 4 MB up and 8 MB down (`aioquic`) | the content is unchanged |
| Sizes | DF above the tunnel's MTU; UDP of 1 to 65 000 bytes, every size from 1300 to 1500 | refused at the client with the MTU; every datagram returns unchanged |

Each use runs over IPv4 and IPv6 where the kernel has IPv6.

## Measured, 15 December 2026

Development container, embedded WireGuard, links without impairment (this
kernel has no netem and no IPv6: IPv4 only; the IPv6 half runs in CI).

| Use | TPROXY capture | User-space capture |
|---|---|---|
| HTTP, 20 MB down | 1583 Mbit/s | 1539 Mbit/s |
| HTTPS, 20 MB down | 1538 Mbit/s | 1306 Mbit/s |
| Video, packets arrived / sent, across the cut | 3835 / 3835 | 3831 / 3831 |
| Video, out of order at the far end | 7 | 5 |
| Video, round trip p50 / p99 / max | 0.52 / 1.74 / 52 ms | 0.54 / 1.20 / 35 ms |
| Audio, packets arrived / sent, across the cut | 601 / 601 | 601 / 601 |
| Audio, round trip p50 / p99 / max | 0.40 / 1.05 / 52 ms | 0.40 / 1.00 / 2 ms |
| QUIC, up / down | 174 / 198 Mbit/s | 179 / 202 Mbit/s |

The QUIC rate is that of the Python implementation, not of the tunnel.
The jitter the far end sees on audio (15.8 ms) is the encoder's own: the
near end measures the same on what `ffmpeg` hands it.

No packet of the call was lost when link A went down under it; the worst
round trip was 52 ms.

## A link with a smaller MTU

With `UNDERLAY_MTU=1280` on link A (the tunnel's MTU stays 1380), every
check still passes, but through IP fragmentation of the outer datagrams:
16 164 fragments sent by the client, 7 936 datagrams put back together at
the PoP in one run.

This is a weakness, not a result. Outer fragments are dropped by many
mobile networks and address translators, and here the small MTU is on the
client's own interface, where the kernel knows it; a smaller MTU further
along the path is not tested. tresse has no per-path MTU discovery: the
method to take is datagram packetization-layer path MTU discovery
(RFC 8899), with a probe per path and the tunnel's MTU set from the
smallest path in use. Not done yet.

## Not covered here

- Impairment (loss, delay, rate): the simulator and the netem bench do it.
- HTTP/3 by a browser, WebRTC with its own congestion control: on a device.
