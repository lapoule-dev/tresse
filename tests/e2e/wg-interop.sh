#!/usr/bin/env bash
# Interoperability of the embedded WireGuard (boringtun, ADR 0004) with stock
# WireGuard: kernel module if present, wireguard-go otherwise.
# Usage: tests/e2e/wg-interop.sh <path-to-wg_peer-example>
set -euo pipefail
PEER_BIN="$(realpath "$1")"; WORK="$(mktemp -d)"
cleanup() {
  set +e
  for n in wa wb; do ip netns pids "$n" 2>/dev/null | xargs -r kill 2>/dev/null; done
  sleep 0.2; ip netns del wa 2>/dev/null; ip netns del wb 2>/dev/null; rm -rf "$WORK"
}
trap cleanup EXIT

ip netns add wa; ip netns add wb
ip link add ua netns wa type veth peer name ub netns wb
ip -n wa addr add 10.3.0.1/24 dev ua; ip -n wa link set ua up; ip -n wa link set lo up
ip -n wb addr add 10.3.0.2/24 dev ub; ip -n wb link set ub up; ip -n wb link set lo up

A_PRIV=$(wg genkey); A_PUB=$(echo "$A_PRIV" | wg pubkey)
B_PRIV=$(wg genkey); B_PUB=$(echo "$B_PRIV" | wg pubkey)
hex() { echo "$1" | base64 -d | od -An -tx1 | tr -d ' \n'; }

if ip -n wa link add wg0 type wireguard 2>/dev/null; then
  IMPL="kernel WireGuard"
else
  IMPL="wireguard-go"
  ip netns exec wa env WG_PROCESS_FOREGROUND=1 wireguard-go wg0 > "$WORK/wg-go.log" 2>&1 &
  for _ in $(seq 1 50); do ip -n wa link show wg0 >/dev/null 2>&1 && break; sleep 0.1; done
fi
echo "$A_PRIV" > "$WORK/a.key"
ip netns exec wa wg set wg0 private-key "$WORK/a.key" \
  peer "$B_PUB" endpoint 10.3.0.2:51821 allowed-ips 10.99.0.2/32
ip -n wa addr add 10.99.0.1/24 dev wg0; ip -n wa link set wg0 up

ip netns exec wb "$PEER_BIN" 10.3.0.2:51821 "$(hex "$B_PRIV")" "$(hex "$A_PUB")" 2> "$WORK/peer.log" &
sleep 0.3
if ip netns exec wa ping -c 5 -i 0.2 -W 2 10.99.0.2; then
  echo "PASS: $IMPL <-> embedded WireGuard (boringtun)"
  [ -n "${GITHUB_STEP_SUMMARY:-}" ] && echo "- WireGuard interop: $IMPL ↔ embedded module, ping OK" >> "$GITHUB_STEP_SUMMARY"
else
  echo "FAIL: $IMPL <-> embedded WireGuard"; cat "$WORK/peer.log"; exit 1
fi
