#!/usr/bin/env bash
# End-to-end test of interface pooling (roadmap PR 10) in network
# namespaces. Needs root, iproute2, nftables.
#
# The client starts with one configured path (link A). Link B stands for a
# phone tethered over USB: it appears while the client runs, is pooled,
# disappears (cable pulled), and comes back. veth has no USB driver, so the
# test pools it by name prefix (`[usb] names = ["vb"]`); the driver match
# itself is covered by tests/usb.rs on a fake sysfs.
#
# The PoP has one public address, 198.51.100.1, routed over both links, as
# a real PoP is reached over each interface's own default route.
#
# Usage: tests/e2e/hotplug.sh <bin-dir> [null|wireguard]
set -euo pipefail
BIN="$(cd "$1" && pwd)"; CRYPTO="${2:-wireguard}"
WORK="$(mktemp -d)"; NS="tc tp ti"
REPORT="$WORK/report.md"

cleanup() {
  set +e
  for n in $NS; do ip netns pids "$n" 2>/dev/null | xargs -r kill 2>/dev/null; done
  sleep 0.3
  for n in $NS; do ip netns del "$n" 2>/dev/null; done
  if [ "${KEEP:-0}" = 1 ]; then echo "logs in $WORK"; else rm -rf "$WORK"; fi
}
trap cleanup EXIT
ctl() { ip netns exec tc "$BIN/tresse-ctl" -s "$WORK/client.sock" status; }
fail() {
  echo "FAIL: $*"
  ctl 2>&1 || true
  for f in "$WORK"/*.log; do echo "== $f"; tail -40 "$f"; done; exit 1; }

for n in $NS; do ip netns del "$n" 2>/dev/null || true; ip netns add "$n"; ip -n "$n" link set lo up; done
link() { # ns1 if1 addr1 ns2 if2 addr2
  ip link add "$2" netns "$1" type veth peer name "$5" netns "$4"
  ip -n "$1" addr add "$3" dev "$2"; ip -n "$1" link set "$2" up
  ip -n "$4" addr add "$6" dev "$5"; ip -n "$4" link set "$5" up
}
plug_b() { # the phone is plugged in and gets its address (DHCP)
  link tc vb0 10.2.0.1/24 tp vb1 10.2.0.2/24
  ip -n tc route add 198.51.100.1/32 via 10.2.0.2 dev vb0 metric 200
}
link tc va0 10.1.0.1/24 tp va1 10.1.0.2/24
link tp vi1 192.0.2.1/24 ti vi0 192.0.2.2/24
ip -n ti route add default via 192.0.2.1
ip -n tp addr add 198.51.100.1/32 dev lo
ip -n tc route add 198.51.100.1/32 via 10.1.0.2 dev va0 metric 100

keys() { "$BIN/tresse-pop" keygen; }
POP_KEYS="$(keys)"; CLI_KEYS="$(keys)"
val() { echo "$1" | sed -n "s/^$2 = \"\(.*\)\"/\1/p"; }

cat > "$WORK/pop.toml" <<TOML
listen = "198.51.100.1:51820"
private_key = "$(val "$POP_KEYS" private_key)"
crypto = "$CRYPTO"
[tun]
name = "tresse0"
address = "10.77.0.1"
prefix = 24
[[device]]
name = "e2e"
public_key = "$(val "$CLI_KEYS" public_key)"
address = "10.77.0.2"
TOML
cat > "$WORK/client.toml" <<TOML
private_key = "$(val "$CLI_KEYS" private_key)"
pop_public_key = "$(val "$POP_KEYS" public_key)"
crypto = "$CRYPTO"
control = "$WORK/client.sock"
routes = ["192.0.2.0/24"]
[tun]
name = "tresse0"
address = "10.77.0.2"
prefix = 24
[[path]]
id = 0
interface = "va0"
pop = "198.51.100.1:51820"
[usb]
names = ["vb"]
scan_ms = 200
TOML

export RUST_LOG="${RUST_LOG:-info}"
ip netns exec tp "$BIN/tresse-pop" run -c "$WORK/pop.toml" > "$WORK/pop.log" 2>&1 &
sleep 0.5
ip netns exec tp "$(dirname "$0")/../../scripts/pop-nat.sh" tresse0 10.77.0.0/24 vi1
ip netns exec tc "$BIN/tresse-client" run -c "$WORK/client.toml" > "$WORK/client.log" 2>&1 &

active() { ctl 2>/dev/null | grep -c ' Active ' || true; }
wait_active() { # n seconds
  for _ in $(seq 1 $(($2 * 5))); do [ "$(active)" = "$1" ] && return 0; sleep 0.2; done
  return 1
}
wait_active 1 10 || fail "client not up on link A"
{ echo "## tresse interface pooling ($CRYPTO)"; echo; } > "$REPORT"

# 1. The phone is plugged in: pooled within a few scans.
T0=$(date +%s%N)
plug_b
wait_active 2 5 || fail "link B not pooled"
echo "- link B plugged in: pooled and active after $(( ($(date +%s%N) - T0) / 1000000 )) ms" >> "$REPORT"
ctl | grep -q '^usb vb0 path ' || fail "vb0 not listed as pooled"
B1=$(ctl | sed -n 's/^usb vb0 path //p')

# 2. Both links carry traffic: ping, then cut link A; B alone keeps it.
ip netns exec tc ping -c 5 -i 0.2 -W 2 192.0.2.2 > /dev/null || fail "ping with two links"

# 3. The cable is pulled during a 50 Hz ping: the path closes at once.
ip netns exec tc ping -i 0.02 -c 150 -W 1 192.0.2.2 > "$WORK/ping-unplug.log" &
PING=$!
sleep 1
ip -n tc link del vb0
wait $PING || true
GAP=$(awk -F'icmp_seq=' '/bytes from/{split($2,a," "); s=a[1]+0; if (s-p-1>m) m=s-p-1; p=s} END{if (150-p>m) m=150-p; print m+0}' "$WORK/ping-unplug.log")
echo "- link B unplugged during a 50 Hz ping: longest gap $GAP packet(s) of 20 ms" >> "$REPORT"
sleep 0.5
ctl | grep -q '^usb vb0' && fail "vb0 still pooled after unplug"
# Closed, or already retired and no longer listed (ADR 0015).
ctl | grep -qE "^$B1 +(Probing|Active|Suspect|Standby) " && fail "path $B1 not closed"
[ "$GAP" -le 2 ] || fail "outage on unplug: $GAP pings lost in a row"

# 4. Plugged in again: a fresh path id.
plug_b
wait_active 2 5 || fail "link B not pooled again"
B2=$(ctl | sed -n 's/^usb vb0 path //p')
[ "$B2" != "$B1" ] || fail "path id $B1 reused"
echo "- plugged in again: pooled as path $B2 (was $B1)" >> "$REPORT"

# 5. Link A cut: the pooled link carries the session alone.
ip -n tc link set va0 down
ip netns exec tc ping -c 10 -i 0.2 -W 2 192.0.2.2 > "$WORK/ping-b.log" || fail "ping over link B alone"
echo "- link A down: ping over the pooled link alone, $(sed -n 's/.* \([0-9.]*\)% packet loss.*/\1/p' "$WORK/ping-b.log") % loss" >> "$REPORT"

echo >> "$REPORT"; echo '```' >> "$REPORT"; ctl >> "$REPORT"; echo '```' >> "$REPORT"
cat "$REPORT"
[ -n "${GITHUB_STEP_SUMMARY:-}" ] && cat "$REPORT" >> "$GITHUB_STEP_SUMMARY"
echo "PASS"
