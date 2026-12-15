#!/usr/bin/env bash
# tresse test bench (roadmap PR 9): scenarios x modes in network namespaces,
# one interactive probe and one background bulk flow per run, one report.
#
#   tc (client) ==va0/va1 link A== tp (PoP) --vi1/vi0-- ti (Internet: probe sink, iperf3)
#               ==vb0/vb1 link B==
#
# Modes:     tresse-null, tresse-wg, wg-only (plain WireGuard over link A),
#            proxy-wg (tresse-wg, the bulk TCP flow through the split proxy,
#            ADR 0011; the probe still crosses the tunnel), user-wg (the
#            same with the user-space capture, ADR 0012), udp-wg (tresse-wg,
#            the bulk flow is UDP, relayed and striped over both links,
#            ADR 0014 and 0015).
#            udp-wg is not in the default list: MODES="udp-wg" to run it.
# Usage:     sudo bench/run.sh <bin-dir> <out-dir> [scenario...]
# Env:       MODES="tresse-null tresse-wg proxy-wg user-wg wg-only"  DURATION=10  EVENT_AT=3
#            BULK_RATE=20M  UDP_CAPPED_RATE=40M  REQUIRE_NETEM=0
set -euo pipefail
BIN="$(cd "$1" && pwd)"; OUT="$(mkdir -p "$2" && cd "$2" && pwd)"; shift 2
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
MODES="${MODES:-tresse-null tresse-wg proxy-wg user-wg wg-only}"
DURATION="${DURATION:-10}"; EVENT_AT="${EVENT_AT:-3}"; BULK_RATE="${BULK_RATE:-20M}"
ALL_SCENARIOS="steady cut-a burst-loss delay-jump shared-cut flap trace-train cap cap-cut-a loss-ramp loss-both"
SCENARIOS="${*:-$ALL_SCENARIOS}"
NS="tc tp ti"
export RUST_LOG="${RUST_LOG:-warn}"

declare -A DESC=(
  [steady]="no event: reference"
  [cut-a]="link A cut (all packets dropped both ways) at ${EVENT_AT} s, for good"
  [burst-loss]="link A: Gilbert-Elliott burst loss (~25 % in bursts) from ${EVENT_AT} s for 3 s"
  [delay-jump]="link A: one-way delay jumps from 15 ms to 300 ms at ${EVENT_AT} s"
  [shared-cut]="both links cut for 1 s at ${EVENT_AT} s (outage of a shared carrier), then restored"
  [flap]="link A down 0.5 s in every second from ${EVENT_AT} s"
  [trace-train]="link A follows bench/traces/train.csv (delay, loss, one 800 ms outage) from ${EVENT_AT} s"
  [cap]="links capped at 30 Mbit/s (A) and 15 Mbit/s (B), ~100 ms of buffer; bulk unbounded: the sum is 45"
  [cap-cut-a]="capped links; link A cut at ${EVENT_AT} s, for good; bulk unbounded: 15 Mbit/s left"
  [loss-ramp]="capped links; link A random loss steps 0, 1, 2, 5, 10, 20, 10, 5, 2, 0 % every 0.7 s from ${EVENT_AT} s; bulk unbounded"
  [loss-both]="capped links with random loss on both for the whole run: 3 % on A, 1 % on B; bulk unbounded"
)
NEEDS_NETEM="burst-loss delay-jump trace-train cap cap-cut-a loss-ramp loss-both"

# Link shapes. Uncapped links have delay only: their capacity is the CPU's.
# Capped links model cellular links: a rate and a FIFO buffer (netem's limit
# counts packets held for the delay as well, hence ~delay + 100 ms).
UNCAPPED_A="delay 15ms 2ms"; UNCAPPED_B="delay 25ms 3ms"
CAPPED_A="delay 15ms 2ms rate 30mbit limit 300"; CAPPED_B="delay 25ms 3ms rate 15mbit limit 160"
base_a() { case "$1" in cap|cap-cut-a|loss-ramp|loss-both) echo "$CAPPED_A" ;; *) echo "$UNCAPPED_A" ;; esac; }
base_b() { case "$1" in cap|cap-cut-a|loss-ramp|loss-both) echo "$CAPPED_B" ;; *) echo "$UNCAPPED_B" ;; esac; }
# Offered bulk: unbounded (iperf3 -b 0) on capped links, BULK_RATE elsewhere.
bulk_rate() { case "$1" in cap|cap-cut-a|loss-ramp|loss-both) echo 0 ;; *) echo "$BULK_RATE" ;; esac; }
# UDP has no congestion control of its own here: on capped links, offer more
# than link A carries alone (30 Mbit/s), less than both (45).
udp_rate() { case "$1" in cap|cap-cut-a|loss-ramp|loss-both) echo "${UDP_CAPPED_RATE:-40M}" ;; *) echo "$BULK_RATE" ;; esac; }

teardown() {
  set +e
  for n in $NS; do ip netns pids "$n" 2>/dev/null | xargs -r kill 2>/dev/null; done
  sleep 0.3
  for n in $NS; do ip netns del "$n" 2>/dev/null; done
  set -e
}
trap teardown EXIT

HAVE_NETEM=0
probe_netem() {
  ip netns del nt 2>/dev/null || true
  ip netns add nt; ip -n nt link add d0 type veth peer name d1
  if ip netns exec nt tc qdisc add dev d0 root netem delay 1ms 2>/dev/null; then HAVE_NETEM=1; fi
  ip netns del nt
}

topology() { # scenario
  local a b; a="$(base_a "$1")"; b="$(base_b "$1")"
  [ "$1" = loss-both ] && { a="$a loss 3%"; b="$b loss 1%"; }
  for n in $NS; do ip netns add "$n"; ip -n "$n" link set lo up; done
  mk() { ip link add "$2" netns "$1" type veth peer name "$5" netns "$4"
         ip -n "$1" addr add "$3" dev "$2"; ip -n "$1" link set "$2" up
         ip -n "$4" addr add "$6" dev "$5"; ip -n "$4" link set "$5" up; }
  mk tc va0 10.1.0.1/24 tp va1 10.1.0.2/24
  mk tc vb0 10.2.0.1/24 tp vb1 10.2.0.2/24
  mk tp vi1 192.0.2.1/24 ti vi0 192.0.2.2/24
  ip -n ti route add default via 192.0.2.1
  if [ "$HAVE_NETEM" = 1 ]; then
    netem tc va0 "$a"; netem tp va1 "$a"
    netem tc vb0 "$b"; netem tp vb1 "$b"
  fi
}
netem() { # ns dev "params": add or change the root netem qdisc
  ip netns exec "$1" tc qdisc replace dev "$2" root netem $3
}
cut() { # ns iface
  ip netns exec "$1" nft -f - <<NFT
table inet cut_$2 {
  chain in { type filter hook input priority -10; iifname "$2" drop; }
  chain out { type filter hook output priority -10; oifname "$2" drop; }
}
NFT
}
uncut() { ip netns exec "$1" nft delete table inet "cut_$2" 2>/dev/null || true; }
link_a() { "$@" tc va0; "$@" tp va1; }   # apply to both ends of link A
link_b() { "$@" tc vb0; "$@" tp vb1; }

val() { echo "$1" | sed -n "s/^$2 = \"\(.*\)\"/\1/p"; }

start_tresse() { # work crypto [tproxy|user|udp]
  local work="$1" crypto="$2" proxy="${3:-}" pk ck
  pk="$("$BIN/tresse-pop" keygen)"; ck="$("$BIN/tresse-pop" keygen)"
  cat > "$work/pop.toml" <<TOML
listen = "0.0.0.0:51820"
private_key = "$(val "$pk" private_key)"
crypto = "$crypto"
[tun]
name = "tresse0"
address = "10.77.0.1"
prefix = 24
[[device]]
name = "bench"
public_key = "$(val "$ck" public_key)"
address = "10.77.0.2"
TOML
  cat > "$work/client.toml" <<TOML
private_key = "$(val "$ck" private_key)"
pop_public_key = "$(val "$pk" public_key)"
crypto = "$crypto"
control = "$work/client.sock"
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
  if [ "$proxy" = udp ]; then printf '[udp]\nports = [5201]\n' >> "$work/client.toml"
  elif [ -n "$proxy" ]; then printf '[proxy]\ncapture = "%s"\nlisten = ["0.0.0.0:7071"]\nports = [5201]\n' "$proxy" >> "$work/client.toml"; fi
  ip netns exec tp "$BIN/tresse-pop" run -c "$work/pop.toml" > "$work/pop.log" 2>&1 &
  sleep 0.3
  ip netns exec tp "$ROOT/scripts/pop-nat.sh" tresse0 10.77.0.0/24 vi1
  ip netns exec tc "$BIN/tresse-client" run -c "$work/client.toml" > "$work/client.log" 2>&1 &
  if [ "$proxy" = tproxy ]; then ip netns exec tc "$ROOT/scripts/client-tproxy.sh" 7071 5201; fi
  for _ in $(seq 1 50); do
    [ "$(ip netns exec tc "$BIN/tresse-ctl" -s "$work/client.sock" status 2>/dev/null | grep -c ' Active ')" = 2 ] && return 0
    sleep 0.2
  done
  echo "tresse did not come up"; tail -20 "$work/client.log"; return 1
}

wg_dev() { # ns name: create a WireGuard interface, kernel module or wireguard-go
  # (wireguard-go's control sockets live in /var/run/wireguard, shared by all
  # namespaces: names must differ between them).
  if ! ip -n "$1" link add "$2" type wireguard 2>/dev/null; then
    ip netns exec "$1" env WG_PROCESS_FOREGROUND=1 wireguard-go "$2" > /dev/null 2>&1 &
    for _ in $(seq 1 50); do ip -n "$1" link show "$2" >/dev/null 2>&1 && return 0; sleep 0.1; done
    return 1
  fi
}

start_wg_only() { # plain WireGuard over link A: the single-path baseline
  local work="$1"
  (umask 077; wg genkey > "$work/c.key"; wg genkey > "$work/p.key")
  wg_dev tc wgc; wg_dev tp wgp
  ip netns exec tp wg set wgp listen-port 51830 private-key "$work/p.key" \
    peer "$(wg pubkey < "$work/c.key")" allowed-ips 10.88.0.2/32
  ip netns exec tc wg set wgc private-key "$work/c.key" \
    peer "$(wg pubkey < "$work/p.key")" endpoint 10.1.0.2:51830 allowed-ips 192.0.2.0/24 \
    persistent-keepalive 25
  ip -n tp addr add 10.88.0.1/24 dev wgp; ip -n tp link set wgp up mtu 1380
  ip -n tc addr add 10.88.0.2/24 dev wgc; ip -n tc link set wgc up mtu 1380
  ip -n tc route add 192.0.2.0/24 dev wgc
  ip netns exec tp "$ROOT/scripts/pop-nat.sh" wgp 10.88.0.0/24 vi1
  # Up once a ping crosses: a lost handshake is retried only after 5 s,
  # and loss-both loses 3 % on link A.
  local tries=0
  until ip netns exec tc ping -c 1 -W 1 192.0.2.2 > /dev/null; do
    tries=$((tries + 1))
    [ "$tries" -lt 20 ] || { echo "wg-only: no ping across the tunnel"; return 1; }
  done
}

event() { # scenario: runs in the background, from EVENT_AT
  sleep "$EVENT_AT"
  case "$1" in
    steady) ;;
    cut-a) link_a cut ;;
    burst-loss) link_a netem_burst; sleep 3; link_a netem_base_a ;;
    delay-jump) link_a netem_jump ;;
    shared-cut) link_a cut; link_b cut; sleep 1; link_a uncut; link_b uncut ;;
    flap) for _ in $(seq 1 $((DURATION - EVENT_AT))); do
            link_a cut; sleep 0.5; link_a uncut; sleep 0.5; done ;;
    trace-train) replay "$ROOT/bench/traces/train.csv" ;;
    cap|loss-both) ;;
    cap-cut-a) link_a cut ;;
    loss-ramp) for l in 0 1 2 5 10 20 10 5 2 0; do
                 link_a netem_set "$CAPPED_A loss ${l}%"; sleep 0.7; done ;;
  esac
}
netem_burst() { netem "$1" "$2" "delay 15ms 2ms loss gemodel 5% 20% 100% 0%"; }
netem_base_a() { netem "$1" "$2" "$UNCAPPED_A"; }
netem_jump() { netem "$1" "$2" "delay 300ms 5ms"; }
replay() { # trace file
  local prev=0
  grep -v '^#' "$1" | while IFS=, read -r t d l; do
    sleep "$(awk -v a="$t" -v b="$prev" 'BEGIN{print (a-b)/1000}')"; prev=$t
    if [ "$l" = 100 ]; then link_a cut; else link_a uncut; link_a netem_set "delay ${d}ms loss ${l}%"; fi
  done
  link_a uncut
}
netem_set() { netem "$2" "$3" "$1"; }

run_one() { # scenario mode
  local s="$1" m="$2" dir="$OUT/$1__$2" work
  mkdir -p "$dir"; work="$(mktemp -d)"
  topology "$s"
  case "$m" in
    tresse-null) start_tresse "$work" null ;;
    tresse-wg) start_tresse "$work" wireguard ;;
    proxy-wg) start_tresse "$work" wireguard tproxy ;;
    user-wg) start_tresse "$work" wireguard user ;;
    udp-wg) start_tresse "$work" wireguard udp ;;
    wg-only) start_wg_only "$work" ;;
  esac
  local count=$((DURATION * 50))
  # -J: with --get-server-output, the receiver's report comes back as JSON.
  ip netns exec ti iperf3 -s -D -J --logfile "$work/iperf-s.log"
  ip netns exec ti "$BIN/tresse-bench" probe recv --listen 192.0.2.2:5004 --expect "$count" \
    --out "$dir/probe.json" &
  local recv=$!
  sleep 0.3
  # Bounded: over a dead path (the baseline after a cut) TCP never ends.
  local flow=(-b "$(bulk_rate "$s")")
  # UDP: datagrams under the tunnel's MTU (fragments are not relayed), and
  # the receiver's report, which counts what arrived.
  [ "$m" = udp-wg ] && flow=(-u -l 1200 -b "$(udp_rate "$s")" --get-server-output)
  timeout $((DURATION + 5)) ip netns exec tc iperf3 -c 192.0.2.2 -t "$DURATION" "${flow[@]}" -J \
    > "$dir/iperf.json" 2>/dev/null &
  local bulk=$!
  event "$s" &
  local ev=$!
  ip netns exec tc "$BIN/tresse-bench" probe send --to 192.0.2.2:5004 --duration "$DURATION"
  wait "$recv" || true
  wait "$bulk" || true
  [ -s "$dir/iperf.json" ] || echo '{}' > "$dir/iperf.json"
  kill "$ev" 2>/dev/null || true; wait "$ev" 2>/dev/null || true
  printf '{"scenario":"%s","mode":"%s","description":"%s"}\n' "$s" "$m" "${DESC[$s]}" > "$dir/meta.json"
  [ -f "$dir/probe.json" ] || echo '{"expected":'"$count"',"received":0,"duplicates":0,"loss_pct":100,"max_burst":'"$count"',"outage_ms":'"$((DURATION*1000))"',"outage_at_s":0,"delay_p50_ms":0,"delay_p99_ms":0,"delay_max_ms":0,"jitter_ms":0}' > "$dir/probe.json"
  cp "$work"/*.log "$dir/" 2>/dev/null || true
  rm -f /var/run/wireguard/wgc.sock /var/run/wireguard/wgp.sock
  teardown; rm -rf "$work"
}

probe_netem
if [ "$HAVE_NETEM" = 0 ] && [ "${REQUIRE_NETEM:-0}" = 1 ]; then echo "netem unavailable"; exit 1; fi
SKIPPED=""
for s in $SCENARIOS; do
  if [ "$HAVE_NETEM" = 0 ] && [[ " $NEEDS_NETEM " == *" $s "* ]]; then SKIPPED="$SKIPPED $s"; continue; fi
  for m in $MODES; do
    echo "== $s / $m"
    run_one "$s" "$m"
  done
done

{
  echo "# tresse bench"
  echo
  if [ "$HAVE_NETEM" = 1 ]; then
    echo "Links: A 15 ± 2 ms, B 25 ± 3 ms one way (netem); uncapped, except in cap, cap-cut-a, loss-ramp and loss-both (A 30 Mbit/s, B 15 Mbit/s). Background bulk: one TCP flow at $BULK_RATE, unbounded on capped links. Probe: 160 B at 50 Hz, DSCP EF. ${DURATION} s per run."
  else
    echo "No netem in this kernel: links add no delay; scenarios skipped:${SKIPPED:- none}. Background bulk: one TCP flow at $BULK_RATE. Probe: 160 B at 50 Hz, DSCP EF."
  fi
  echo
  "$BIN/tresse-bench" report "$OUT"
} > "$OUT/report.md"
cat "$OUT/report.md"
