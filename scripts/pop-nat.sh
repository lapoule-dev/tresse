#!/bin/sh
# NAT from the PoP's tunnel to the Internet, with nftables.
# Usage: pop-nat.sh <tun-interface> <tunnel-subnet> <egress-interface>
# Example: pop-nat.sh tresse0 10.77.0.0/24 eth0
set -eu
TUN="$1"; SUBNET="$2"; EGRESS="$3"

sysctl -qw net.ipv4.ip_forward=1
nft -f - <<NFT
table ip tresse
delete table ip tresse
table ip tresse {
    chain forward {
        type filter hook forward priority filter; policy accept;
        iifname "$TUN" oifname "$EGRESS" accept
        iifname "$EGRESS" oifname "$TUN" ct state established,related accept
        iifname "$EGRESS" oifname "$TUN" drop
    }
    chain postrouting {
        type nat hook postrouting priority srcnat;
        ip saddr $SUBNET oifname "$EGRESS" masquerade
    }
    chain mss {
        type filter hook forward priority mangle;
        iifname "$TUN" tcp flags syn tcp option maxseg size set rt mtu
        oifname "$TUN" tcp flags syn tcp option maxseg size set rt mtu
    }
}
NFT
