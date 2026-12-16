#!/bin/sh
# Cap the rate through the PoP's tunnel interface, both ways.
# Usage: pop-rate.sh <tun-interface> <rate>      e.g. pop-rate.sh tresse0 100mbit
# Towards the devices (what the PoP sends them over UDP) a token bucket on the
# interface's egress; from the devices (what the PoP sends on to the Internet
# for them) a policer on its ingress. One cap for the whole PoP, not per
# device. "0" or "none" removes it. The cloud may take a sustained high rate
# of UDP packets to one address for an attack (a Google Cloud policy
# violation notice, 2026-12): a PoP should not be able to do that by default.
set -eu
TUN="$1"; RATE="${2:-}"
tc qdisc del dev "$TUN" root 2>/dev/null || true
tc qdisc del dev "$TUN" ingress 2>/dev/null || true
case "$RATE" in
    ""|0|none) exit 0 ;;
esac
tc qdisc add dev "$TUN" root tbf rate "$RATE" burst 256kb latency 100ms
tc qdisc add dev "$TUN" handle ffff: ingress
tc filter add dev "$TUN" parent ffff: protocol all prio 1 u32 match u32 0 0 \
    police rate "$RATE" burst 256k drop flowid :1
echo "tresse-pop: $TUN capped at $RATE each way"
