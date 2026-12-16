#!/usr/bin/env bash
# End-to-end test of the split TCP proxy (ADR 0011) in network namespaces.
# Needs root, iproute2, nftables, iperf3, python3.
#
#   tc (client) ==va0/va1 (link A)== tp (PoP) --vi1/vi0-- ti (Internet)
#               ==vb0/vb1 (link B)==
#
# The PoP neither forwards nor NATs: a TCP connection from tc to ti works
# only if the client proxy terminates it and the PoP opens it again.
#
# Capture: tproxy (kernel TCP, ADR 0011) or user (smoltcp on the TUN,
# ADR 0012: the code path of iOS).
#
# Usage: tests/e2e/proxy.sh <bin-dir> [null|wireguard] [tproxy|user]
set -euo pipefail
BIN="$(cd "$1" && pwd)"; CRYPTO="${2:-wireguard}"; CAPTURE="${3:-tproxy}"
HERE="$(cd "$(dirname "$0")" && pwd)"
. "$HERE/wait.sh"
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
fail() {
  echo "FAIL: $*"
  for f in "$WORK"/*.log; do echo "== $f"; tail -40 "$f"; done
  for f in "$WORK"/*.json; do [ -e "$f" ] && { echo "== $f"; grep -m3 -i "error" "$f"; }; done; exit 1; }

for n in $NS; do ip netns add "$n"; ip -n "$n" link set lo up; done
link() { # ns1 if1 addr1 ns2 if2 addr2
  ip link add "$2" netns "$1" type veth peer name "$5" netns "$4"
  ip -n "$1" addr add "$3" dev "$2"; ip -n "$1" link set "$2" up
  ip -n "$4" addr add "$6" dev "$5"; ip -n "$4" link set "$5" up
}
link tc va0 10.1.0.1/24 tp va1 10.1.0.2/24
link tc vb0 10.2.0.1/24 tp vb1 10.2.0.2/24
link tp vi1 192.0.2.1/24 ti vi0 192.0.2.2/24
ip netns exec tp sysctl -qw net.ipv4.ip_forward=0
if ip netns exec tc tc qdisc add dev va0 root netem delay 15ms 2ms 2>/dev/null; then
  ip netns exec tp tc qdisc add dev va1 root netem delay 15ms 2ms
  ip netns exec tc tc qdisc add dev vb0 root netem delay 25ms 3ms
  ip netns exec tp tc qdisc add dev vb1 root netem delay 25ms 3ms
  LINKS="Link A: 15 ms ± 2 ms, link B: 25 ms ± 3 ms (netem, each way)."
else
  [ "${REQUIRE_NETEM:-0}" = 1 ] && { echo "netem unavailable"; exit 1; }
  LINKS="No netem in this kernel: links without added delay."
fi
cut() { # ns iface
  ip netns exec "$1" nft -f - <<NFT
table inet cut {
  chain in { type filter hook input priority -10; iifname "$2" drop; }
  chain out { type filter hook output priority -10; oifname "$2" drop; }
}
NFT
}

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
# Routes give the kernel a way out; the proxy takes TCP before it is used.
routes = ["192.0.2.0/24", "172.16.0.0/12"]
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
TOML

# The proxy at debug level says why a connection was reset, and at which end.
export RUST_LOG="${RUST_LOG:-info,tresse_proxy=debug}"
ip netns exec tp "$BIN/tresse-pop" run -c "$WORK/pop.toml" > "$WORK/pop.log" 2>&1 &
sleep 0.5
ip netns exec ti iperf3 -s -D --forceflush --logfile "$WORK/iperf-server.log"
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
  echo "## tresse split TCP proxy ($CRYPTO, capture $CAPTURE)"
  echo
  echo "$LINKS The PoP does not forward IP: TCP works only through the proxy."
  echo
} > "$REPORT"

mbps() { python3 -c "import json,sys;d=json.load(open(sys.argv[1]));print(round(d['end']['sum_received']['bits_per_second']/1e6,1))" "$1"; }

# 1. Upload and download through the proxy. Each client waits until the
#    iperf3 server has finished with the previous one (see wait.sh).
iperf_ready "$WORK/iperf-server.log" 1 || fail "iperf3 server not up"
ip netns exec tc iperf3 -c 192.0.2.2 -t 3 -J > "$WORK/up.json" || fail "iperf3 upload"
iperf_ready "$WORK/iperf-server.log" 2 || fail "iperf3 server not back"
ip netns exec tc iperf3 -c 192.0.2.2 -t 3 -R -J > "$WORK/down.json" || fail "iperf3 download"
echo "- upload: $(mbps "$WORK/up.json") Mbit/s, download: $(mbps "$WORK/down.json") Mbit/s" >> "$REPORT"

# 2. The PoP refuses its own networks: the application sees a reset, fast.
ip netns exec tc python3 - >> "$WORK/policy.log" 2>&1 <<'PY' || fail "policy refusal"
import socket, time
t = time.monotonic()
s = socket.create_connection(("172.16.0.1", 80), timeout=5)
s.settimeout(5)
try:
    s.sendall(b"GET / HTTP/1.0\r\n\r\n")
    data = s.recv(100)
    raise SystemExit(f"expected a reset, got {data!r}")
except ConnectionResetError:
    print(f"reset after {1000 * (time.monotonic() - t):.0f} ms")
PY
echo "- connection to 172.16.0.1:80 (denied at the PoP): $(cat "$WORK/policy.log")" >> "$REPORT"

# 3. A download across the cut of link A: the connection survives.
iperf_ready "$WORK/iperf-server.log" 3 || fail "iperf3 server not back"
ip netns exec tc iperf3 -c 192.0.2.2 -t 6 -i 1 -R -J > "$WORK/cut.json" &
IPERF=$!
sleep 2
cut tc va0
cut tp va1
wait $IPERF || fail "iperf3 across the cut"
python3 - "$WORK/cut.json" >> "$REPORT" <<'PY'
import json, sys
d = json.load(open(sys.argv[1]))
iv = [round(i["sum"]["bits_per_second"] / 1e6, 1) for i in d["intervals"]]
print(f"- download across the cut of link A at 2 s (1 s intervals): {iv} Mbit/s")
if min(iv) == 0:
    raise SystemExit("an interval carried nothing")
PY

cat "$REPORT"
[ -n "${GITHUB_STEP_SUMMARY:-}" ] && cat "$REPORT" >> "$GITHUB_STEP_SUMMARY"
echo "PASS"
