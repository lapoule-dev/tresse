#!/usr/bin/env bash
# End-to-end test of the Linux client and PoP in network namespaces
# (roadmap PR 8). Needs root, iproute2, nftables, iperf3.
#
#   tc (client) ==va0/va1 (link A, 10.1.0.0/24)== tp (PoP) --vi1/vi0-- ti (Internet)
#               ==vb0/vb1 (link B, 10.2.0.0/24)==
#
# Usage: tests/e2e/netns.sh <bin-dir> [null|wireguard]
# Knobs: STRACE=1 (system call profile), SHARDS=N (PoP threads, 0: one per
# core), TRESSE_TUN_OFFLOAD=0 and TRESSE_UDP_GSO=0 (offloads off).
set -euo pipefail
BIN="$(cd "$1" && pwd)"; CRYPTO="${2:-wireguard}"
. "$(cd "$(dirname "$0")" && pwd)/wait.sh"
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
  ip netns exec tc "$BIN/tresse-ctl" -s "$WORK/client.sock" status 2>&1 || true
  for f in "$WORK"/*.log; do echo "== $f"; tail -40 "$f"; done; exit 1; }

for n in $NS; do ip netns add "$n"; ip -n "$n" link set lo up; done
link() { # ns1 if1 addr1 ns2 if2 addr2
  ip link add "$2" netns "$1" type veth peer name "$5" netns "$4"
  ip -n "$1" addr add "$3" dev "$2"; ip -n "$1" link set "$2" up
  ip -n "$4" addr add "$6" dev "$5"; ip -n "$4" link set "$5" up
}
link tc va0 10.1.0.1/24 tp va1 10.1.0.2/24
link tc vb0 10.2.0.1/24 tp vb1 10.2.0.2/24
link tp vi1 192.0.2.1/24 ti vi0 192.0.2.2/24
ip -n ti route add default via 192.0.2.1
# Two carriers: different delays, some jitter (if the kernel has netem).
if ip netns exec tc tc qdisc add dev va0 root netem delay 15ms 2ms 2>/dev/null; then
  ip netns exec tp tc qdisc add dev va1 root netem delay 15ms 2ms
  ip netns exec tc tc qdisc add dev vb0 root netem delay 25ms 3ms
  ip netns exec tp tc qdisc add dev vb1 root netem delay 25ms 3ms
  LINKS="Link A: 15 ms ± 2 ms, link B: 25 ms ± 3 ms (netem, each way)."
else
  [ "${REQUIRE_NETEM:-0}" = 1 ] && { echo "netem unavailable"; exit 1; }
  LINKS="No netem in this kernel: links without added delay."
fi
# A cut: drop everything on one interface, both ways (nftables).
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
shards = ${SHARDS:-0}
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
pop = "10.1.0.2:51820"
carrier = 208001
[[path]]
id = 1
interface = "vb0"
pop = "10.2.0.2:51820"
carrier = 208010
TOML

export RUST_LOG="${RUST_LOG:-info,tresse_io=debug}"
ip netns exec tp "$BIN/tresse-pop" run -c "$WORK/pop.toml" > "$WORK/pop.log" 2>&1 &
sleep 0.5
ip netns exec tp "$(dirname "$0")/../../scripts/pop-nat.sh" tresse0 10.77.0.0/24 vi1
ip netns exec ti iperf3 -s -D --forceflush --logfile "$WORK/iperf-server.log"
ip netns exec tc "$BIN/tresse-client" run -c "$WORK/client.toml" > "$WORK/client.log" 2>&1 &
CLIENT_PID=$!
POP_PID=$(pgrep -n -f "tresse-pop run -c $WORK/pop.toml")

ctl() { ip netns exec tc "$BIN/tresse-ctl" -s "$WORK/client.sock" status; }
for _ in $(seq 1 50); do
  [ "$(ctl 2>/dev/null | grep -c ' Active ')" = 2 ] && break
  sleep 0.2
done
ctl || fail "client not up"
[ "$(ctl | grep -c ' Active ')" = 2 ] || fail "two paths not active"

{
  echo "## tresse end-to-end ($CRYPTO)"
  echo
  echo "$LINKS"
  echo
} > "$REPORT"

# 1. Reachability.
ip netns exec tc ping -c 5 -i 0.2 -W 2 192.0.2.2 > "$WORK/ping.log" || fail "ping"
echo "- ping: $(tail -1 "$WORK/ping.log")" >> "$REPORT"

# Longest run of lost pings, from a ping log.
max_gap() {
  awk -F'icmp_seq=' -v n="$2" '/bytes from/{split($2,a," "); s=a[1]+0;
    if (s-p-1>m) m=s-p-1; p=s} END{if (n-p>m) m=n-p; print m+0}' "$1"
}
loss_of() { sed -n 's/.* \([0-9.]*\)% packet loss.*/\1/p' "$1"; }

# 2. Throughput, both links up, with a 50 Hz ping alongside (baseline).
ip netns exec tc ping -i 0.02 -c 150 -W 1 192.0.2.2 > "$WORK/ping-load.log" &
PING=$!
# CPU time (user + system) of a process, in clock ticks.
ticks() { awk '{print $14 + $15}' "/proc/$1/stat"; }
# Read- and write-like system calls of a process (cheap, unlike strace).
sysc() { awk '/^sysc/{printf "%s ", $2}' "/proc/$1/io"; }
C0=$(ticks "$CLIENT_PID"); P0=$(ticks "$POP_PID")
CS0=$(sysc "$CLIENT_PID"); PS0=$(sysc "$POP_PID")
# With STRACE=1, count the system calls of both ends during the transfer
# (it slows them down: the CPU figures of such a run are not comparable).
if [ -n "${STRACE:-}" ]; then
  strace -c -f -p "$CLIENT_PID" -o "$WORK/strace-client.txt" & ST1=$!
  strace -c -f -p "$POP_PID" -o "$WORK/strace-pop.txt" & ST2=$!
  sleep 0.5
fi
iperf_ready "$WORK/iperf-server.log" 1 || fail "iperf3 server not up"
ip netns exec tc iperf3 -c 192.0.2.2 -t 3 -J > "$WORK/iperf1.json" || fail "iperf3"
C1=$(ticks "$CLIENT_PID"); P1=$(ticks "$POP_PID")
CS1=$(sysc "$CLIENT_PID"); PS1=$(sysc "$POP_PID")
if [ -n "${STRACE:-}" ]; then
  kill -INT "$ST1" "$ST2"; wait "$ST1" "$ST2" 2>/dev/null || true
  for e in client pop; do
    echo "- system calls, $e (strace -c, top 8):"
    sed -n '3,10p' "$WORK/strace-$e.txt" | sed 's/^/    /'
  done >> "$REPORT"
fi
wait $PING || true
mbps() { python3 -c "import json,sys;d=json.load(open(sys.argv[1]));print(round(d['end']['sum_received']['bits_per_second']/1e6,1))" "$1"; }
echo "- iperf3, both links: $(mbps "$WORK/iperf1.json") Mbit/s" >> "$REPORT"
python3 - "$WORK/iperf1.json" $((C1 - C0)) $((P1 - P0)) "$(getconf CLK_TCK)" \
  "$CS0" "$CS1" "$PS0" "$PS1" >> "$REPORT" <<'PY'
import json, sys
d = json.load(open(sys.argv[1]))
gbit = d["end"]["sum_received"]["bytes"] * 8 / 1e9
hz = int(sys.argv[4])
c, p = int(sys.argv[2]) / hz, int(sys.argv[3]) / hz
print(f"- CPU per Gbit carried: client {c / gbit:.2f} s, PoP {p / gbit:.2f} s ({gbit:.2f} Gbit in the run)")
# Inner packets of a full-size TCP segment: about 1 per 1448 bytes.
pkts = d["end"]["sum_received"]["bytes"] / 1448
def per(a, b):
    r = [int(y) - int(x) for x, y in zip(a.split(), b.split())]
    return f"{r[0] / pkts:.2f} reads, {r[1] / pkts:.2f} writes"
print(f"- system calls per carried packet: client {per(sys.argv[5], sys.argv[6])}; PoP {per(sys.argv[7], sys.argv[8])}")
PY
echo "- 50 Hz ping under that load, no cut: $(loss_of "$WORK/ping-load.log") % loss, longest gap $(max_gap "$WORK/ping-load.log" 150) packet(s)" >> "$REPORT"

# 3. Cut link A (everything dropped both ways) during a ping stream and a transfer.
ip netns exec tc ping -i 0.02 -c 300 -W 1 192.0.2.2 > "$WORK/ping-cut.log" &
PING=$!
iperf_ready "$WORK/iperf-server.log" 2 || fail "iperf3 server not back"
ip netns exec tc iperf3 -c 192.0.2.2 -t 6 -i 1 -b 200M -J > "$WORK/iperf-cut.json" &
IPERF=$!
sleep 2
cut tc va0
cut tp va1
wait $PING || true
wait $IPERF || fail "iperf3 across the cut"
LOSS=$(loss_of "$WORK/ping-cut.log"); GAP=$(max_gap "$WORK/ping-cut.log" 300)
echo "- 50 Hz ping with a 200 Mbit/s transfer, link A cut at 2 s: $LOSS % loss, longest gap $GAP packet(s) of 20 ms" >> "$REPORT"
python3 - "$WORK/iperf-cut.json" >> "$REPORT" <<'PY'
import json,sys
d=json.load(open(sys.argv[1]))
iv=[round(i['sum']['bits_per_second']/1e6,1) for i in d['intervals']]
print(f"- iperf3 at 200 Mbit/s across the cut (1 s intervals, cut at 2 s): {iv} Mbit/s")
PY
ctl >> "$WORK/ctl-after.txt"
echo >> "$REPORT"; echo '```' >> "$REPORT"; cat "$WORK/ctl-after.txt" >> "$REPORT"; echo '```' >> "$REPORT"

# The session survived: same session, traffic flows, link A not active.
ip netns exec tc ping -c 3 -i 0.2 -W 2 192.0.2.2 > /dev/null || fail "ping after the cut"
grep -q '^0 .* Active ' "$WORK/ctl-after.txt" && fail "link A still active after the cut"
# The cut must not open an outage: interactive traffic is duplicated on both
# links. Isolated losses under saturation are reported, not gated (no
# per-path rate control yet; see the report).
[ "$GAP" -le 2 ] || fail "interactive outage across the cut: $GAP consecutive pings lost"

cat "$REPORT"
[ -n "${GITHUB_STEP_SUMMARY:-}" ] && cat "$REPORT" >> "$GITHUB_STEP_SUMMARY"
echo "PASS"
