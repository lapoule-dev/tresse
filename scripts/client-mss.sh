#!/bin/sh
# MSS clamping on the client when it routes for other machines (router mode).
# Traffic the client originates already uses the tunnel MTU (1380 by default).
# Usage: client-mss.sh <tun-interface>
set -eu
TUN="$1"
nft -f - <<NFT
table inet tresse_mss
delete table inet tresse_mss
table inet tresse_mss {
    chain forward {
        type filter hook forward priority mangle;
        oifname "$TUN" tcp flags syn tcp option maxseg size set rt mtu
        iifname "$TUN" tcp flags syn tcp option maxseg size set rt mtu
    }
}
NFT
