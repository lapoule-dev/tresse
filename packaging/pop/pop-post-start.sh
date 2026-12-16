#!/bin/sh
# Wait for the PoP's tunnel interface, cap its rate (pop-rate.sh), then set up forwarding and NAT
# (pop-nat.sh). Settings come from /etc/default/tresse-pop; the egress
# interface defaults to the one of the default route.
set -eu
TUN="${TRESSE_TUN:-tresse0}"
SUBNET="${TRESSE_SUBNET:-10.77.0.0/24}"
SUBNET6="${TRESSE_SUBNET6:-}"
EGRESS="${TRESSE_EGRESS:-$(ip -o route show default | awk '{for (i = 1; i < NF; i++) if ($i == "dev") {print $(i + 1); exit}}')}"
RATE="${TRESSE_RATE-100mbit}"
i=0
until ip link show "$TUN" >/dev/null 2>&1; do
    i=$((i + 1))
    if [ "$i" -gt 50 ]; then
        echo "tresse-pop: $TUN did not appear" >&2
        exit 1
    fi
    sleep 0.2
done
# The cap first: no packet should cross the tunnel uncapped.
"$(dirname "$0")/pop-rate.sh" "$TUN" "$RATE" \
    || echo "tresse-pop: WARNING: the rate cap could not be applied (is tc installed?)" >&2
if [ "${TRESSE_NAT:-yes}" != "yes" ]; then
    exit 0
fi
if [ -z "$EGRESS" ]; then
    echo "tresse-pop: no default route: set TRESSE_EGRESS" >&2
    exit 1
fi
exec "$(dirname "$0")/pop-nat.sh" "$TUN" "$SUBNET" "$EGRESS" "$SUBNET6"
