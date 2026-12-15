#!/bin/sh
# NAT from the PoP's tunnel to the Internet, with nftables, IPv4 and IPv6.
# Usage: pop-nat.sh <tun-interface> <tunnel-subnet> <egress-interface> [<tunnel-subnet6>]
# Example: pop-nat.sh tresse0 10.77.0.0/24 eth0 fd77::/64
# With a tunnel IPv6 subnet, the devices' IPv6 leaves masqueraded behind the
# PoP's IPv6 address (NAT66), as their IPv4 does.
set -eu
TUN="$1"; SUBNET="$2"; EGRESS="$3"; SUBNET6="${4:-}"

sysctl -qw net.ipv4.ip_forward=1
NAT6=""
if [ -n "$SUBNET6" ]; then
    sysctl -qw net.ipv6.conf.all.forwarding=1
    NAT6="ip6 saddr $SUBNET6 oifname \"$EGRESS\" masquerade"
fi
nft -f - <<NFT
table ip tresse
delete table ip tresse
table inet tresse
delete table inet tresse
table inet tresse {
    chain forward {
        type filter hook forward priority filter; policy accept;
        iifname "$TUN" oifname "$EGRESS" accept
        iifname "$EGRESS" oifname "$TUN" ct state established,related accept
        iifname "$EGRESS" oifname "$TUN" drop
    }
    chain postrouting {
        type nat hook postrouting priority srcnat;
        ip saddr $SUBNET oifname "$EGRESS" masquerade
        $NAT6
    }
    chain mss {
        type filter hook forward priority mangle;
        iifname "$TUN" tcp flags syn tcp option maxseg size set rt mtu
        oifname "$TUN" tcp flags syn tcp option maxseg size set rt mtu
    }
}
NFT
