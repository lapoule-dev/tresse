#!/bin/sh
# Hand the chosen TCP connections of this machine to the tresse proxy
# (ADR 0011). The kernel terminates them; tresse carries the bytes in
# streams and the PoP opens the real connections.
#
# Locally originated connections are marked in the output path, routed to
# the loopback by a policy rule, and taken by TPROXY on their way back in.
# Connections forwarded from a LAN (router mode) are taken directly on the
# given interfaces.
#
# Usage: client-tproxy.sh <proxy-port> <tcp-ports|all> [lan-interface...]
#   client-tproxy.sh 7071 443,80
#   client-tproxy.sh 7071 all br-lan
# Remove: client-tproxy.sh off
#
# SYNs with a TTL (hop limit) under 32 are path probes (traceroute -T):
# they are not taken, so routers along the tunnel answer them.
set -eu
MARK=0x7417
TABLE=7417

off() {
  nft delete table inet tresse_tproxy 2>/dev/null || true
  ip rule del fwmark "$MARK" lookup "$TABLE" 2>/dev/null || true
  ip -6 rule del fwmark "$MARK" lookup "$TABLE" 2>/dev/null || true
  ip route flush table "$TABLE" 2>/dev/null || true
  ip -6 route flush table "$TABLE" 2>/dev/null || true
}
if [ "$1" = off ]; then off; exit 0; fi
PORT="$1"; PORTS="$2"; shift 2
case "$PORTS" in
  all) SELECT="" ;;
  *) SELECT="tcp dport { $PORTS }" ;;
esac
LAN=""
for i in "$@"; do
  LAN="$LAN
    iifname \"$i\" ip ttl >= 32 meta l4proto tcp fib daddr type != local $SELECT meta mark set $MARK
    iifname \"$i\" ip6 hoplimit >= 32 meta l4proto tcp fib daddr type != local $SELECT meta mark set $MARK"
done

off
ip rule add fwmark "$MARK" lookup "$TABLE"
ip route add local 0.0.0.0/0 dev lo table "$TABLE"
if [ -e /proc/net/if_inet6 ]; then
  ip -6 rule add fwmark "$MARK" lookup "$TABLE"
  ip -6 route add local ::/0 dev lo table "$TABLE"
fi
nft -f - <<NFT
table inet tresse_tproxy {
  chain prerouting {
    type filter hook prerouting priority mangle; policy accept;$LAN
    meta mark $MARK meta l4proto tcp tproxy ip to :$PORT accept
    meta mark $MARK meta l4proto tcp tproxy ip6 to :$PORT accept
  }
  chain output {
    type route hook output priority mangle; policy accept;
    fib daddr type local return
    ip ttl >= 32 meta l4proto tcp ct state new $SELECT ct mark set $MARK
    ip6 hoplimit >= 32 meta l4proto tcp ct state new $SELECT ct mark set $MARK
    ct direction original ct mark $MARK meta mark set $MARK
  }
}
NFT
