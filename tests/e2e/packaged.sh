#!/usr/bin/env bash
# The installed packages work as their documentation says: the example
# configurations with keys set, the PoP's NAT script as its unit runs it,
# and a client reaching a host that has no route back to the tunnel (so
# only NAT explains an answer). Needs root, the tresse-pop and
# tresse-client packages installed, iproute2, nftables.
#
#   tc (client) ==va0/va1 (10.1.0.0/24)== tp (PoP) --vi1/vi0-- ti (Internet)
set -euo pipefail
WORK="$(mktemp -d)"; NS="tc tp ti"
DOC=/usr/share/tresse
cleanup() {
  set +e
  for n in $NS; do ip netns pids "$n" 2>/dev/null | xargs -r kill 2>/dev/null; done
  sleep 0.3
  for n in $NS; do ip netns del "$n" 2>/dev/null; done
  rm -rf "$WORK"
}
trap cleanup EXIT
fail() { echo "FAIL: $*"; for f in "$WORK"/*.log; do echo "== $f"; tail -30 "$f"; done; exit 1; }

for n in $NS; do ip netns add "$n"; ip -n "$n" link set lo up; done
link() { # ns1 if1 addr1 ns2 if2 addr2
  ip link add "$2" netns "$1" type veth peer name "$5" netns "$4"
  ip -n "$1" addr add "$3" dev "$2"; ip -n "$1" link set "$2" up
  ip -n "$4" addr add "$6" dev "$5"; ip -n "$4" link set "$5" up
}
link tc va0 10.1.0.1/24 tp va1 10.1.0.2/24
link tp vi1 192.0.2.1/24 ti vi0 192.0.2.2/24
# The PoP's default route is what the NAT script finds its egress by.
ip -n tp route add default via 192.0.2.2

value() { sed -n "s/^$1 = \"\(.*\)\"/\1/p"; }
POP_KEYS="$(tresse-pop keygen)"; CLI_KEYS="$(tresse-client keygen)"
# In each example the first placeholder is the private key, the second the
# peer's public key.
fill() { # example private peer-public
  awk -v a="$2" -v b="$3" '/<64 hex digits>/ { sub(/<64 hex digits>/, n++ ? b : a) } { print }' "$1"
}
fill "$DOC/pop.toml.example" \
  "$(echo "$POP_KEYS" | value private_key)" "$(echo "$CLI_KEYS" | value public_key)" \
  > "$WORK/pop.toml"
fill "$DOC/client.toml.example" \
  "$(echo "$CLI_KEYS" | value private_key)" "$(echo "$POP_KEYS" | value public_key)" \
  | sed -e 's/interface = "wlan0"/interface = "va0"/' \
        -e 's/203.0.113.10:51820/10.1.0.2:51820/' \
        -e "1i control = \"$WORK/client.sock\"" > "$WORK/client.toml"

ip netns exec tp tresse-pop run --config "$WORK/pop.toml" > "$WORK/pop.log" 2>&1 &
ip netns exec tp /usr/share/tresse/pop-post-start.sh > "$WORK/nat.log" 2>&1 || fail "NAT script"
ip netns exec tc tresse-client run --config "$WORK/client.toml" > "$WORK/client.log" 2>&1 &
for _ in $(seq 50); do
  ip netns exec tc tresse-ctl -s "$WORK/client.sock" status 2>/dev/null | grep -q Active && break
  sleep 0.2
done
ip netns exec tc tresse-ctl -s "$WORK/client.sock" status | grep -q Active || fail "no active path"
ip netns exec tc ping -c 5 -i 0.2 -W 2 192.0.2.2 > "$WORK/ping.log" 2>&1 || fail "no answer through the tunnel and NAT"
grep -E "packets transmitted|rtt" "$WORK/ping.log"
ip netns exec tc tresse-ctl -s "$WORK/client.sock" status
echo PASS
