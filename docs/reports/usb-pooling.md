# Interface pooling (PR 10)

## In CI (network namespaces)

`tests/e2e/hotplug.sh`: the client starts with link A configured; link B
stands for a tethered phone (veth pooled by name prefix, as veth has no
USB driver; driver matching is covered by `crates/tresse-client/tests/usb.rs`
on a fake sysfs). Local run, no netem, both crypto modules:

| Step | null | WireGuard |
|---|---|---|
| Link B plugged in → pooled and active | 629 ms | 632 ms |
| Link B unplugged during a 50 Hz ping: longest gap | 0 packets | 0 packets |
| Plugged in again | new path id (2, was 1) | same |
| Link A down: ping over the pooled link alone | 0 % loss | 0 % loss |

## On a real machine (to be run by the maintainer)

Not met yet: the roadmap criterion is "several tethered phones used at
once, count per host recorded", which needs real phones.

1. `tresse-client` config with the usual `[[path]]` (Wi-Fi) and a `[usb]`
   section (`pop` can be omitted).
2. Plug in one phone, enable USB tethering; within 2 s `tresse-ctl status`
   lists `usb <interface> path <n>` and the path becomes `Active`.
3. Plug in a second phone (another operator if possible); check both are
   `Active` and that `iperf3` through the tunnel uses both (the `acked`
   column grows on each).
4. Pull one cable during a call or a `ping -i 0.02`: no gap expected.
5. Record per host: OS and kernel, phone models, driver
   (`readlink /sys/class/net/<if>/device/driver`), number of phones used
   at once, throughput with each count.
