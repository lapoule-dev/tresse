#!/usr/bin/env bash
# End-to-end test: ping and traceroute through tresse, with the UDP relay
# (every port) and the TCP proxy on. Needs root, iproute2, nftables,
# traceroute, python3.
#
#   tc (client) ==va0/va1 (link A)== tp (PoP) --vi1/vr0-- tr (router) --vr1/vi0-- ti (server)
#               ==vb0/vb1 (link B)==
#
# ICMP goes through the tunnel and the PoP's NAT. Path probes (TTL under
# 32) are never relayed nor proxied: the PoP and the router answer them, so
# traceroute shows the hops from the PoP on. Ordinary UDP is relayed: the
# server sees it with the TTL of a datagram sent by the PoP (63 after the
# router), not of a forwarded one (62).
#
# Usage: tests/e2e/probes.sh <bin-dir> [null|wireguard] [tproxy|user]
set -euo pipefail
BIN="$(cd "$1" && pwd)"; CRYPTO="${2:-wireguard}"; CAPTURE="${3:-tproxy}"
HERE="$(cd "$(dirname "$0")" && pwd)"
WORK="$(mktemp -d)"; NS="tc tp tr ti"
REPORT="$WORK/report.md"
SERVER=198.51.100.2

cleanup() {
  set +e
  for n in $NS; do ip netns pids "$n" 2>/dev/null | xargs -r kill 2>/dev/null; done
  sleep 0.3
  for n in $NS; do ip netns del "$n" 2>/dev/null; done
  if [ "${KEEP:-0}" = 1 ]; then echo "logs in $WORK"; else rm -rf "$WORK"; fi
}
trap cleanup EXIT
fail() {
  echo "FAIL: $*"
  for f in "$WORK"/*.log; do echo "== $f"; tail -40 "$f"; done; exit 1; }

for n in $NS; do ip netns add "$n"; ip -n "$n" link set lo up; done
link() { # ns1 if1 addr1 ns2 if2 addr2
  ip link add "$2" netns "$1" type veth peer name "$5" netns "$4"
  ip -n "$1" addr add "$3" dev "$2"; ip -n "$1" link set "$2" up
  ip -n "$4" addr add "$6" dev "$5"; ip -n "$4" link set "$5" up
}
link tc va0 10.1.0.1/24 tp va1 10.1.0.2/24
link tc vb0 10.2.0.1/24 tp vb1 10.2.0.2/24
link tp vi1 192.0.2.1/24 tr vr0 192.0.2.2/24
link tr vr1 198.51.100.1/24 ti vi0 $SERVER/24
ip -n tp route add 198.51.100.0/24 via 192.0.2.2
ip -n ti route add default via 198.51.100.1
ip netns exec tr sysctl -qw net.ipv4.ip_forward=1

keys() { "$BIN/tresse-pop" keygen; }
POP_KEYS="$(keys)"; CLI_KEYS="$(keys)"
val() { echo "$1" | sed -n "s/^$2 = \"\(.*\)\"/\1/p"; }

cat > "$WORK/pop.toml" <<TOML
listen = "0.0.0.0:51820"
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
routes = ["192.0.2.0/24", "198.51.100.0/24"]
[tun]
name = "tresse0"
address = "10.77.0.2"
prefix = 24
[[path]]
id = 0
interface = "va0"
pop = "10.1.0.2:51820"
carrier = 208001
[[path]]
id = 1
interface = "vb0"
pop = "10.2.0.2:51820"
carrier = 208010
[proxy]
capture = "$CAPTURE"
listen = ["0.0.0.0:7071"]
[udp]
TOML

export RUST_LOG="${RUST_LOG:-info}"
ip netns exec tp "$BIN/tresse-pop" run -c "$WORK/pop.toml" > "$WORK/pop.log" 2>&1 &
sleep 0.5
ip netns exec tp "$HERE/../../scripts/pop-nat.sh" tresse0 10.77.0.0/24 vi1
ip netns exec tc "$BIN/tresse-client" run -c "$WORK/client.toml" > "$WORK/client.log" 2>&1 &
if [ "$CAPTURE" = tproxy ]; then ip netns exec tc "$HERE/../../scripts/client-tproxy.sh" 7071 all; fi

ctl() { ip netns exec tc "$BIN/tresse-ctl" -s "$WORK/client.sock" status; }
for _ in $(seq 1 50); do
  [ "$(ctl 2>/dev/null | grep -c ' Active ')" = 2 ] && break
  sleep 0.2
done
[ "$(ctl | grep -c ' Active ')" = 2 ] || fail "two paths not active"
sleep 0.3

{
  echo "## ping and traceroute through tresse ($CRYPTO, TCP capture $CAPTURE, UDP relay on every port)"
  echo
} > "$REPORT"

# 1. ping, small and near the tunnel's MTU (1380: 1300 + 28 fits).
for size in 56 1300; do
  out="$(ip netns exec tc ping -c 5 -i 0.2 -W 2 -s "$size" $SERVER)" || fail "ping -s $size: $out"
  echo "- ping -s $size: $(echo "$out" | grep -E 'packets transmitted|rtt')" | tr '\n' ' ' >> "$REPORT"
  echo >> "$REPORT"
done

# 2. A TTL of 1 expires at the PoP, which says so.
out="$(ip netns exec tc ping -c 1 -t 1 -W 2 $SERVER 2>&1 || true)"
echo "$out" | grep -q "From 10.77.0.1 .*Time to live exceeded" || fail "ping -t 1: $out"
echo "- ping -t 1: time to live exceeded, from the PoP (10.77.0.1)" >> "$REPORT"

# 3. traceroute, UDP (default), ICMP and TCP: the PoP, the router, the server.
EXPECT="10.77.0.1 192.0.2.2 $SERVER"
for kind in udp icmp tcp; do
  case $kind in udp) opt="" ;; icmp) opt="-I" ;; tcp) opt="-T -p 80" ;; esac
  # shellcheck disable=SC2086
  out="$(ip netns exec tc traceroute -n -q 1 -w 2 -m 6 $opt $SERVER 2>&1)" || fail "traceroute $kind: $out"
  hops="$(echo "$out" | awk 'NR > 1 { print $2 }' | tr '\n' ' ' | sed 's/ $//')"
  [ "$hops" = "$EXPECT" ] || fail "traceroute $kind: hops '$hops', expected '$EXPECT'
$out"
  echo "- traceroute ($kind): $hops" >> "$REPORT"
done

# 4. Ordinary UDP is relayed: it reaches the server with the TTL the PoP's
#    socket sent (64), less the router: 63. Forwarded, it would be 62.
ip netns exec ti python3 - > "$WORK/ttl.log" 2>&1 <<'PY' &
import socket, struct
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
s.setsockopt(socket.IPPROTO_IP, 12, 1)  # IP_RECVTTL (Linux)
s.bind(("0.0.0.0", 9000))
s.settimeout(10)
data, anc, _, src = s.recvmsg(2048, socket.CMSG_SPACE(4))
ttl = [struct.unpack("i", d[:4])[0] for lvl, t, d in anc if t == socket.IP_TTL]  # IP_TTL (2) is defined
s.sendto(b"pong", src)
print(ttl[0] if ttl else -1)
PY
RECV=$!
sleep 0.3
ip netns exec tc python3 - <<PY || fail "UDP reply"
import socket
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
s.settimeout(5)
s.sendto(b"ping", ("$SERVER", 9000))
print(s.recvfrom(100)[0])
PY
wait $RECV || fail "UDP receiver"
ttl="$(tail -1 "$WORK/ttl.log")"
[ "$ttl" = 63 ] || fail "UDP arrived with TTL $ttl: not relayed (62 = forwarded)"
echo "- UDP to port 9000: relayed (TTL 63 at the server), reply received" >> "$REPORT"

cat "$REPORT"
[ -n "${GITHUB_STEP_SUMMARY:-}" ] && cat "$REPORT" >> "$GITHUB_STEP_SUMMARY"
echo "PASS"
