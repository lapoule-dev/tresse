#!/usr/bin/env bash
# End-to-end test: ICMP, UDP and TCP, IPv4 and IPv6, through tresse with
# the UDP relay (every port) and the TCP proxy on. Needs root, iproute2,
# nftables, traceroute, python3.
#
#   tc (client) ==va0/va1 (link A, IPv4)== tp (PoP) --vi1/vr0-- tr (router) --vr1/vi0-- ti (server)
#               ==vb0/vb1 (link B, IPv6)==
#
# Link B reaches the PoP over IPv6 only: one session, one path per family.
# Inside the tunnel the client has 10.77.0.2 and fd77::2; the PoP masquerades
# both families towards the router (NAT44 and NAT66).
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
SERVER6=2001:db8:2::2
# A kernel booted without IPv6 runs the IPv4 half only; CI sets
# REQUIRE_IPV6=1 so that cannot pass unnoticed there.
if [ -d /proc/sys/net/ipv6 ]; then HAVE6=1; else HAVE6=0
  [ "${REQUIRE_IPV6:-0}" = 1 ] && { echo "FAIL: IPv6 required, kernel has none"; exit 1; }
  echo "NOTE: no IPv6 in this kernel: IPv4 only, path B over IPv4"
fi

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

for n in $NS; do
  ip netns add "$n"; ip -n "$n" link set lo up
  # No duplicate address detection: addresses are usable at once.
  [ $HAVE6 = 1 ] && ip netns exec "$n" sysctl -qw net.ipv6.conf.all.accept_dad=0 net.ipv6.conf.default.accept_dad=0
done
link() { # ns1 if1 addr1 ns2 if2 addr2 [addr1-6 addr2-6]
  ip link add "$2" netns "$1" type veth peer name "$5" netns "$4"
  [ -n "$3" ] && ip -n "$1" addr add "$3" dev "$2"
  [ -n "$6" ] && ip -n "$4" addr add "$6" dev "$5"
  if [ $HAVE6 = 1 ] && [ -n "${7:-}" ]; then
    ip -n "$1" addr add "$7" dev "$2" nodad; ip -n "$4" addr add "$8" dev "$5" nodad
  fi
  ip -n "$1" link set "$2" up; ip -n "$4" link set "$5" up
}
link tc va0 10.1.0.1/24 tp va1 10.1.0.2/24
if [ $HAVE6 = 1 ]; then link tc vb0 "" tp vb1 "" fd02::1/64 fd02::2/64; POP_B="[fd02::2]:51820"
else link tc vb0 10.2.0.1/24 tp vb1 10.2.0.2/24; POP_B="10.2.0.2:51820"; fi
link tp vi1 192.0.2.1/24 tr vr0 192.0.2.2/24 2001:db8:1::1/64 2001:db8:1::2/64
link tr vr1 198.51.100.1/24 ti vi0 $SERVER/24 2001:db8:2::1/64 $SERVER6/64
ip -n tp route add 198.51.100.0/24 via 192.0.2.2
[ $HAVE6 = 1 ] && ip -n tp -6 route add 2001:db8:2::/64 via 2001:db8:1::2
ip -n ti route add default via 198.51.100.1
ip netns exec tr sysctl -qw net.ipv4.ip_forward=1
if [ $HAVE6 = 1 ]; then
  ip -n ti -6 route add default via 2001:db8:2::1
  ip netns exec tr sysctl -qw net.ipv6.conf.all.forwarding=1
fi
if [ $HAVE6 = 1 ]; then
  LISTEN="[::]:51820"; TUN6='address6 = "fd77::1"'; DEV6='address6 = "fd77::2"'
  ROUTE6=', "2001:db8::/32"'; LISTEN6=', "[::]:7071"'; NAT6=fd77::/64
else LISTEN="0.0.0.0:51820"; TUN6=""; DEV6=""; ROUTE6=""; LISTEN6=""; NAT6=""; fi

keys() { "$BIN/tresse-pop" keygen; }
POP_KEYS="$(keys)"; CLI_KEYS="$(keys)"
val() { echo "$1" | sed -n "s/^$2 = \"\(.*\)\"/\1/p"; }

cat > "$WORK/pop.toml" <<TOML
listen = "$LISTEN"
private_key = "$(val "$POP_KEYS" private_key)"
crypto = "$CRYPTO"
[tun]
name = "tresse0"
address = "10.77.0.1"
prefix = 24
$TUN6
[[device]]
name = "e2e"
public_key = "$(val "$CLI_KEYS" public_key)"
address = "10.77.0.2"
$DEV6
TOML
cat > "$WORK/client.toml" <<TOML
private_key = "$(val "$CLI_KEYS" private_key)"
pop_public_key = "$(val "$POP_KEYS" public_key)"
crypto = "$CRYPTO"
control = "$WORK/client.sock"
routes = ["192.0.2.0/24", "198.51.100.0/24"$ROUTE6]
[tun]
name = "tresse0"
address = "10.77.0.2"
prefix = 24
$DEV6
[[path]]
id = 0
interface = "va0"
pop = "10.1.0.2:51820"
carrier = 208001
[[path]]
id = 1
interface = "vb0"
pop = "$POP_B"
carrier = 208010
[proxy]
capture = "$CAPTURE"
listen = ["0.0.0.0:7071"$LISTEN6]
[udp]
TOML

export RUST_LOG="${RUST_LOG:-info}"
ip netns exec tp "$BIN/tresse-pop" run -c "$WORK/pop.toml" > "$WORK/pop.log" 2>&1 &
sleep 0.5
ip netns exec tp "$HERE/../../scripts/pop-nat.sh" tresse0 10.77.0.0/24 vi1 $NAT6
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
  echo "## ICMP, UDP and TCP, IPv4 and IPv6, through tresse ($CRYPTO, TCP capture $CAPTURE, UDP relay on every port; path B to the PoP over IPv$([ $HAVE6 = 1 ] && echo 6 || echo 4))"
  echo
} > "$REPORT"

# The checks, for one family: $1 = 4 or 6.
check() {
  local fam=$1 dst pop hops ttlopt
  if [ "$fam" = 4 ]; then dst=$SERVER; pop=10.77.0.1; hops="10.77.0.1 192.0.2.2 $SERVER"
  else dst=$SERVER6; pop=fd77::1; hops="fd77::1 2001:db8:1::2 $SERVER6"; fi

  # 1. ping, small and near the tunnel's MTU (1380: 1300 + 48 fits).
  for size in 56 1300; do
    out="$(ip netns exec tc ping -$fam -c 5 -i 0.2 -W 2 -s "$size" "$dst")" || fail "ping -$fam -s $size: $out"
    echo "- IPv$fam ping -s $size: $(echo "$out" | grep -E 'packets transmitted|rtt' | tr '\n' ' ')" >> "$REPORT"
  done

  # 2. A TTL (hop limit) of 1 expires at the PoP, which says so.
  out="$(ip netns exec tc ping -$fam -c 1 -t 1 -W 2 "$dst" 2>&1 || true)"
  echo "$out" | grep -qiE "From $pop.*(Time to live exceeded|Time exceeded)" || fail "ping -$fam -t 1: $out"
  echo "- IPv$fam ping -t 1: time exceeded, from the PoP ($pop)" >> "$REPORT"

  # 3. traceroute, UDP (default), ICMP and TCP: the PoP, the router, the server.
  for kind in udp icmp tcp; do
    case $kind in udp) opt="" ;; icmp) opt="-I" ;; tcp) opt="-T -p 80" ;; esac
    # shellcheck disable=SC2086
    out="$(ip netns exec tc traceroute -$fam -n -q 1 -w 2 -m 6 $opt "$dst" 2>&1)" || fail "traceroute -$fam $kind: $out"
    got="$(echo "$out" | awk 'NR > 1 { print $2 }' | tr '\n' ' ' | sed 's/ $//')"
    [ "$got" = "$hops" ] || fail "traceroute -$fam $kind: hops '$got', expected '$hops'
$out"
    echo "- IPv$fam traceroute ($kind): $got" >> "$REPORT"
  done

  # 4. Ordinary UDP is relayed, and the relay counts as one hop: the server
  #    sees TTL 62 (64, less the PoP, less the router), as when forwarded.
  ip netns exec ti python3 - "$fam" > "$WORK/ttl$fam.log" 2>&1 <<'PY' &
import socket, struct, sys
v6 = sys.argv[1] == "6"
s = socket.socket(socket.AF_INET6 if v6 else socket.AF_INET, socket.SOCK_DGRAM)
if v6:
    s.setsockopt(socket.IPPROTO_IPV6, socket.IPV6_RECVHOPLIMIT, 1)
else:
    s.setsockopt(socket.IPPROTO_IP, 12, 1)  # IP_RECVTTL (Linux)
s.bind(("::" if v6 else "0.0.0.0", 9000))
s.settimeout(10)
data, anc, _, src = s.recvmsg(2048, socket.CMSG_SPACE(4))
want = socket.IPV6_HOPLIMIT if v6 else socket.IP_TTL
ttl = [struct.unpack("i", d[:4])[0] for lvl, t, d in anc if t == want]
s.sendto(b"pong", src)
print(ttl[0] if ttl else -1)
PY
  local recv=$!
  sleep 0.3
  ip netns exec tc python3 - "$fam" "$dst" <<'PY' || fail "IPv$fam UDP reply"
import socket, sys
s = socket.socket(socket.AF_INET6 if sys.argv[1] == "6" else socket.AF_INET, socket.SOCK_DGRAM)
s.settimeout(5)
s.sendto(b"ping", (sys.argv[2], 9000))
print(s.recvfrom(100)[0])
PY
  wait $recv || fail "IPv$fam UDP receiver"
  ttl="$(tail -1 "$WORK/ttl$fam.log")"
  [ "$ttl" = 62 ] || fail "IPv$fam UDP arrived with TTL $ttl, expected 62"
  grep -q "UDP relay" "$WORK/client.log" || fail "UDP relay not on"
  echo "- IPv$fam UDP to port 9000: relayed, TTL 62 at the server (one hop for the PoP), reply received" >> "$REPORT"

  # 5. Large packets. ICMP: at the MTU with DF set (1352 + 28 = 1380 on
  #    IPv4, 1332 + 48 on IPv6); above it, fragmented by the sender and
  #    put back together by the server. UDP: 4000 and 30000 bytes, relayed
  #    whole (fragments joined at the client, cut again on the way down).
  local df=1352; [ "$fam" = 6 ] && df=1332
  out="$(ip netns exec tc ping -$fam -c 3 -i 0.2 -W 2 -M do -s $df "$dst")" || fail "ping -$fam -M do -s $df: $out"
  out="$(ip netns exec tc ping -$fam -c 3 -i 0.2 -W 2 -s 4000 "$dst")" || fail "ping -$fam -s 4000: $out"
  echo "- IPv$fam ping, $df bytes with DF and 4000 bytes fragmented: no loss" >> "$REPORT"
  ip netns exec ti python3 - "$fam" > /dev/null 2>&1 <<'PY' &
import socket, sys
v6 = sys.argv[1] == "6"
s = socket.socket(socket.AF_INET6 if v6 else socket.AF_INET, socket.SOCK_DGRAM)
s.bind(("::" if v6 else "0.0.0.0", 9001)); s.settimeout(10)
for _ in range(2):
    d, a = s.recvfrom(65536); s.sendto(d, a)
PY
  recv=$!
  sleep 0.3
  ip netns exec tc python3 - "$fam" "$dst" <<'PY' || fail "IPv$fam large UDP"
import socket, sys
s = socket.socket(socket.AF_INET6 if sys.argv[1] == "6" else socket.AF_INET, socket.SOCK_DGRAM)
s.settimeout(5)
for n in (4000, 30000):
    data = bytes(i % 251 for i in range(n))
    s.sendto(data, (sys.argv[2], 9001))
    back = s.recvfrom(65536)[0]
    assert back == data, f"{n} bytes: got {len(back)}"
PY
  wait $recv || true
  echo "- IPv$fam UDP of 4000 and 30000 bytes: relayed both ways, unchanged" >> "$REPORT"

  # 6. TCP through the proxy.
  ip netns exec ti python3 - "$fam" > "$WORK/tcp$fam.log" 2>&1 <<'PY' &
import socket, sys
v6 = sys.argv[1] == "6"
s = socket.socket(socket.AF_INET6 if v6 else socket.AF_INET, socket.SOCK_STREAM)
s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
s.bind(("::" if v6 else "0.0.0.0", 8080)); s.listen(1); s.settimeout(10)
c, _ = s.accept()
n = 0
while True:
    b = c.recv(65536)
    if not b: break
    n += len(b)
c.sendall(str(n).encode()); c.close()
PY
  recv=$!
  sleep 0.3
  out="$(ip netns exec tc python3 - "$fam" "$dst" <<'PY'
import socket, sys
c = socket.create_connection((sys.argv[2], 8080), timeout=10)
c.sendall(b"x" * 1000000); c.shutdown(socket.SHUT_WR)
print(c.recv(100).decode())
PY
)" || fail "IPv$fam TCP: $out"
  wait $recv || true
  [ "$out" = 1000000 ] || fail "IPv$fam TCP: server counted '$out' bytes"
  echo "- IPv$fam TCP: 1 MB through the proxy" >> "$REPORT"
}

check 4

# Sustained traffic, and a cut of link A in the middle of it.
loss() { echo "$1" | sed -n 's/.* \([0-9.]*\)% packet loss.*/\1/p'; }
out="$(ip netns exec tc ping -4 -f -c 2000 -s 1000 $SERVER)" || fail "ping flood: $out"
l="$(loss "$out")"
awk "BEGIN { exit !($l < 1) }" || fail "ping flood lost $l %"
echo "- ping flood, 2000 x 1000 bytes: $l % lost" >> "$REPORT"

ip netns exec ti python3 - > "$WORK/udprate.log" 2>&1 <<'PY' &
import socket
s = socket.socket(); s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
s.bind(("0.0.0.0", 9002)); s.settimeout(3)
n = 0
try:
    while True:
        s.recvfrom(2048); n += 1
except socket.timeout:
    pass
print(n)
PY
recv=$!
sleep 0.3
ip netns exec tc python3 - $SERVER <<'PY'
import socket, sys, time
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
t0 = time.monotonic()
for i in range(5000):  # 1200 bytes every 0.5 ms: 19 Mbit/s for 2.5 s
    s.sendto(b"x" * 1200, (sys.argv[1], 9002))
    while time.monotonic() < t0 + (i + 1) * 0.0005:
        pass
PY
wait $recv || true
got="$(tail -1 "$WORK/udprate.log")"
[ "$got" -ge 4950 ] || fail "UDP at 19 Mbit/s: $got of 5000 arrived"
echo "- UDP relayed at 19 Mbit/s: $got of 5000 datagrams arrived" >> "$REPORT"

ip netns exec tc ping -4 -i 0.01 -c 400 -W 1 $SERVER > "$WORK/cut.log" 2>&1 &
pinger=$!
sleep 1
ip -n tc link set va0 down
wait $pinger || true
ip -n tc link set va0 up
l="$(loss "$(cat "$WORK/cut.log")")"
awk "BEGIN { exit !($l < 5) }" || fail "ping during a cut of link A lost $l %"
echo "- ping every 10 ms, link A cut after 1 s: $l % lost" >> "$REPORT"
if [ $HAVE6 = 1 ]; then check 6; else echo "- IPv6: not run (kernel without IPv6)" >> "$REPORT"; fi

cat "$REPORT"
[ -n "${GITHUB_STEP_SUMMARY:-}" ] && cat "$REPORT" >> "$GITHUB_STEP_SUMMARY"
echo "PASS"
