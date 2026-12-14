# Split TCP proxy (PR 10c)

Measurements of the split TCP proxy (ADR 0011): TPROXY capture on the
client, a tresse stream per connection, kernel TCP from the PoP.

## How to reproduce

```
cargo test -p tresse-proxy                                  # loopback, two drivers
sudo tests/e2e/proxy.sh target/release wireguard           # namespaces
sudo MODES="tresse-wg proxy-wg wg-only" bench/run.sh target/release out   # bench
```

## Loopback tests (`crates/tresse-proxy/tests/proxy.rs`)

| Case | Result |
|---|---|
| 2 MiB up then 2 MiB back, half-close in between | every byte, in order |
| Destination in the PoP's own networks (loopback) | the application reads a reset; nothing connected |
| Destination port closed | the application reads a reset |
| Server resets after sending | the application reads the bytes, then a reset |

## Namespaces, without netem (development container)

The PoP does not forward IP: a TCP connection from the client to the
"Internet" namespace works only through the proxy. Without the TPROXY rules
the same test hangs (checked). Links without added delay or rate.

| Measure | null module | embedded WireGuard |
|---|---|---|
| Upload, one connection | 963 Mbit/s | 960 Mbit/s |
| Download, one connection | 855 Mbit/s | 913 Mbit/s |
| Denied destination (172.16.0.1:80): reset seen by the application after | 6 ms | 5 ms |
| Download across the cut of link A at 2 s (1 s intervals) | 512, 462, 824, 767, 693, 668 Mbit/s | 893, 919, 830, 725, 664, 655 Mbit/s |

No interval is empty across the cut: the connection is not interrupted.

## Bench under netem (CI)

Mode `proxy-wg`: tresse with WireGuard, the bulk TCP flow through the proxy,
the interactive probe through the tunnel as before. Compared with
`tresse-wg` (the same TCP flow through the tunnel, pinned to one path) and
`wg-only`.

Pending: the first CI run of this branch.
