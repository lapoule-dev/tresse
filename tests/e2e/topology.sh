# Sourced by probes.sh and apps.sh: the namespaces, the PoP and the client.
#
#   tc (client) ==va0/va1 (link A, IPv4)== tp (PoP) --vi1/vr0-- tr (router) --vr1/vi0-- ti (server)
#               ==vb0/vb1 (link B, IPv6)==
#
# Arguments: <bin-dir> [null|wireguard] [tproxy|user]. Leaves two active
# paths, and sets BIN, WORK, REPORT, SERVER, SERVER6, HAVE6, fail and ctl.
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
  # The client's own view: path states, and every counter that moved.
  local ctl="$BIN/tresse-ctl -s $WORK/client.sock"
  echo "== client status"; ip netns exec tc $ctl status 2>&1 || true
  echo "== client metrics (non-zero)"
  ip netns exec tc $ctl metrics 2>&1 | grep -v '^#' | awk '$NF != 0' || true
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
# UNDERLAY_MTU: the MTU of link A, both ends (a mobile link below 1500).
if [ -n "${UNDERLAY_MTU:-}" ]; then
  ip -n tc link set va0 mtu "$UNDERLAY_MTU"; ip -n tp link set va1 mtu "$UNDERLAY_MTU"
fi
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

# The proxy at debug level says why a connection was reset, and at which end.
export RUST_LOG="${RUST_LOG:-info,tresse_proxy=debug}"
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
