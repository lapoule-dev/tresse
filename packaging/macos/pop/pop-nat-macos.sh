#!/bin/sh
# Forwarding and NAT from the PoP's tunnel to the Internet on macOS, with pf
# (the counterpart of scripts/pop-nat.sh, which uses nftables).
# Usage: pop-nat-macos.sh up   <tun-address> <tunnel-subnet> [<tunnel-subnet6>]
#        pop-nat-macos.sh down
# Example: pop-nat-macos.sh up 10.77.0.1 10.77.0.0/24 fd77::/64
# The tunnel interface is the utunN that holds <tun-address>; the egress is
# the interface of the default route (TRESSE_EGRESS overrides it). The rules
# go in the anchor com.apple/tresse, which the stock /etc/pf.conf evaluates
# (nat-anchor "com.apple/*"), so the system's own ruleset is left alone.
set -eu
ANCHOR="com.apple/tresse"
STATE=/var/run/tresse-pop-nat

case "${1:-}" in
up)
    ADDR="$2"; SUBNET="$3"; SUBNET6="${4:-}"
    EGRESS="${TRESSE_EGRESS:-$(route -n get default 2>/dev/null | awk '/interface:/ {print $2; exit}')}"
    [ -n "$EGRESS" ] || { echo "tresse-pop: no default route: set TRESSE_EGRESS" >&2; exit 1; }
    mkdir -p "$STATE"
    # Remember what forwarding was, to put it back on "down".
    [ -f "$STATE/ip.forwarding" ] || sysctl -n net.inet.ip.forwarding > "$STATE/ip.forwarding"
    sysctl -w net.inet.ip.forwarding=1 >/dev/null
    RULES="nat on $EGRESS inet from $SUBNET to any -> ($EGRESS)"
    if [ -n "$SUBNET6" ]; then
        [ -f "$STATE/ip6.forwarding" ] || sysctl -n net.inet6.ip6.forwarding > "$STATE/ip6.forwarding"
        sysctl -w net.inet6.ip6.forwarding=1 >/dev/null
        RULES="$RULES
nat on $EGRESS inet6 from $SUBNET6 to any -> ($EGRESS)"
    fi
    # `pfctl -E` takes a reference on pf; the token is released on "down".
    if [ ! -f "$STATE/pf.token" ]; then
        pfctl -E 2>&1 | sed -n 's/^Token : //p' > "$STATE/pf.token" || true
    fi
    printf '%s\n' "$RULES" | pfctl -a "$ANCHOR" -f - 2>&1 | grep -v "^No ALTQ\|pf already enabled" || true
    echo "tresse-pop: NAT $SUBNET${SUBNET6:+ $SUBNET6} -> $EGRESS (tunnel address $ADDR)"
    ;;
down)
    pfctl -a "$ANCHOR" -F all >/dev/null 2>&1 || true
    if [ -s "$STATE/pf.token" ]; then pfctl -X "$(cat "$STATE/pf.token")" >/dev/null 2>&1 || true; fi
    [ -f "$STATE/ip.forwarding" ] && sysctl -w net.inet.ip.forwarding="$(cat "$STATE/ip.forwarding")" >/dev/null || true
    [ -f "$STATE/ip6.forwarding" ] && sysctl -w net.inet6.ip6.forwarding="$(cat "$STATE/ip6.forwarding")" >/dev/null || true
    rm -rf "$STATE"
    ;;
*)
    echo "usage: $0 up <tun-address> <tunnel-subnet> [<tunnel-subnet6>] | down" >&2
    exit 2
    ;;
esac
