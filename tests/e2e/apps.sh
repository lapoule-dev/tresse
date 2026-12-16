#!/usr/bin/env bash
# End-to-end test: what applications do, through tresse. Name resolution,
# HTTP and HTTPS, a video and an audio stream (RTP) across a link cut, a
# QUIC transfer, and packet sizes around the tunnel's MTU. Same namespaces
# as probes.sh. Needs root, iproute2, nftables, python3, curl, openssl,
# ffmpeg; the QUIC part needs the aioquic Python package.
#
# Usage: tests/e2e/apps.sh <bin-dir> [null|wireguard] [tproxy|user]
#   PYTHON_QUIC   a python3 that has aioquic (default: python3)
#   REQUIRE_QUIC  1: fail instead of skipping when aioquic is missing
set -euo pipefail
. "$(dirname "$0")/topology.sh"
. "$(dirname "$0")/wait.sh"
APPS="$HERE/apps"; NAME=www.tresse.test
PYQ="${PYTHON_QUIC:-python3}"
trap 'rm -rf /etc/netns/tc; cleanup' EXIT

field() { python3 -c 'import json,sys; print(json.loads(open(sys.argv[1]).read().strip().splitlines()[-1])[sys.argv[2]])' "$1" "$2"; }
note() { echo "- $*" >> "$REPORT"; }
families="4"; [ $HAVE6 = 1 ] && families="4 6"
addr() { if [ "$1" = 4 ]; then echo $SERVER; else echo $SERVER6; fi; }

{
  echo "## Applications through tresse ($CRYPTO, TCP capture $CAPTURE, UDP relay)"
  echo
} > "$REPORT"

# Servers, all in the server's namespace.
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -days 2 \
  -keyout "$WORK/key.pem" -out "$WORK/cert.pem" -subj "/CN=$NAME" \
  -addext "subjectAltName=DNS:$NAME,DNS:big.tresse.test" 2> /dev/null
ip netns exec ti python3 "$APPS/dns.py" $SERVER $SERVER6 > "$WORK/dns.log" 2>&1 &
ip netns exec ti python3 "$APPS/web.py" 80 > "$WORK/http.log" 2>&1 &
ip netns exec ti python3 "$APPS/web.py" 443 "$WORK/cert.pem" "$WORK/key.pem" > "$WORK/https.log" 2>&1 &
HAVE_QUIC=0
if "$PYQ" -c 'import aioquic' 2> /dev/null; then
  HAVE_QUIC=1
  ip netns exec ti "$PYQ" "$APPS/quic.py" serve 4433 "$WORK/cert.pem" "$WORK/key.pem" > "$WORK/quic-server.log" 2>&1 &
elif [ "${REQUIRE_QUIC:-0}" = 1 ]; then fail "aioquic required, not installed"; fi
listening ti udp 53 && listening ti tcp 53 && listening ti tcp 80 && listening ti tcp 443 \
  || fail "servers not up"
if [ $HAVE_QUIC = 1 ]; then listening ti udp 4433 || fail "QUIC server not up"; fi

# 1. Name resolution by the system's resolver, which only knows the
#    server on the far side of the tunnel. Over UDP; then a truncated
#    answer, which the resolver fetches again over TCP (through the proxy).
mkdir -p /etc/netns/tc
echo "nameserver $SERVER" > /etc/netns/tc/resolv.conf
tcx() { ip netns exec tc "$@"; }
out="$(tcx getent ahostsv4 $NAME)" || fail "DNS (UDP): no answer"
echo "$out" | grep -q "^$SERVER " || fail "DNS (UDP): $out"
n="$(tcx getent ahostsv4 big.tresse.test | awk '{ print $1 }' | sort -u | wc -l)"
[ "$n" = 60 ] || fail "DNS (TCP after truncation): $n addresses, expected 60"
note "DNS: a name resolved over UDP; a truncated answer fetched again over TCP (60 addresses)"
if [ $HAVE6 = 1 ]; then
  tcx getent ahostsv6 $NAME | grep -q "^$SERVER6 " || fail "DNS: no AAAA"
  note "DNS: AAAA record resolved"
fi

# 2. HTTP and HTTPS by name: 20 MB down, 10 MB up, checked by hash.
head -c 10000000 /dev/urandom > "$WORK/up.bin"
up_sum="$(sha256sum < "$WORK/up.bin" | cut -d' ' -f1)"
down_sum="$(python3 -c 'import hashlib,sys; p=bytes(i%251 for i in range(251*64)); n=20000000; print(hashlib.sha256((p*(n//len(p)+1))[:n]).hexdigest())')"
for fam in $families; do
  for scheme in http https; do
    stats="$(tcx curl -$fam -sS --fail --noproxy '*' --cacert "$WORK/cert.pem" -o "$WORK/down.bin" \
      -w '%{speed_download} %{time_connect} %{time_appconnect}' "$scheme://$NAME/blob/20000000")" \
      || fail "$scheme IPv$fam download"
    [ "$(sha256sum < "$WORK/down.bin" | cut -d' ' -f1)" = "$down_sum" ] || fail "$scheme IPv$fam download: wrong content"
    got="$(tcx curl -$fam -sS --fail --noproxy '*' --cacert "$WORK/cert.pem" -H 'Expect:' --data-binary "@$WORK/up.bin" "$scheme://$NAME/")" \
      || fail "$scheme IPv$fam upload"
    [ "$got" = "10000000 $up_sum" ] || fail "$scheme IPv$fam upload: server got '$got'"
    note "$scheme, IPv$fam: 20 MB down at $(echo "$stats" | awk '{ printf "%.0f Mbit/s", $1 * 8 / 1e6 }'), 10 MB up, content unchanged"
  done
done

# 3. A call: H.264 video at 2.5 Mbit/s and Opus audio, sent as RTP and
#    reflected by the far end, for 12 s; link A is cut from second 4 to
#    second 8. Counted per sequence number, each way.
media() { # family
  local fam=$1 dst; dst="$(addr "$fam")"
  ip netns exec ti python3 "$APPS/rtp.py" reflect 5004 90000 2 > "$WORK/video-far$fam.json" &
  local p1=$!
  ip netns exec ti python3 "$APPS/rtp.py" reflect 5006 48000 2 > "$WORK/audio-far$fam.json" &
  local p2=$!
  tcx python3 "$APPS/rtp.py" forward 6004 "$dst" 5004 90000 2 > "$WORK/video-near$fam.json" &
  local p3=$!
  tcx python3 "$APPS/rtp.py" forward 6006 "$dst" 5006 48000 2 > "$WORK/audio-near$fam.json" &
  local p4=$!
  sleep 0.3
  tcx ffmpeg -hide_banner -loglevel error -re \
    -f lavfi -t 12 -i "testsrc2=size=1280x720:rate=30" -f lavfi -t 12 -i "sine=frequency=440:sample_rate=48000" \
    -map 0:v -c:v libx264 -preset veryfast -tune zerolatency -b:v 2500k -maxrate 2500k -bufsize 1250k -g 60 \
    -f rtp "rtp://127.0.0.1:6004?pkt_size=1200" \
    -map 1:a -c:a libopus -b:a 32k -f rtp "rtp://127.0.0.1:6006" > "$WORK/ffmpeg$fam.log" 2>&1 &
  local enc=$!
  sleep 4; ip -n tc link set va0 down
  sleep 4; ip -n tc link set va0 up
  wait $enc || fail "ffmpeg: $(tail -5 "$WORK/ffmpeg$fam.log")"
  wait $p1 $p2 $p3 $p4 || fail "RTP measurement"
  for kind in video audio; do
    local far="$WORK/$kind-far$fam.json" near="$WORK/$kind-near$fam.json"
    local sent; sent="$(field "$near" sent)"
    local up; up="$(field "$far" received)"
    local back; back="$(field "$near" returned)"
    [ "$sent" -gt 100 ] || fail "$kind IPv$fam: only $sent packets sent"
    # At most 1 % lost each way, the cut included.
    [ $((up * 100)) -ge $((sent * 99)) ] || fail "$kind IPv$fam: $up of $sent arrived"
    [ $((back * 100)) -ge $((sent * 99)) ] || fail "$kind IPv$fam: $back of $sent came back"
    note "$kind, IPv$fam, link A cut for 4 s of 12: $up of $sent packets arrived, $back came back;" \
      "late $(field "$far" late), jitter $(field "$far" jitter_ms) ms (encoder: $(field "$near" source_jitter_ms) ms), longest silence $(field "$far" max_gap_ms) ms," \
      "round trip p50 $(field "$near" rtt_p50_ms) ms, p99 $(field "$near" rtt_p99_ms) ms, max $(field "$near" rtt_max_ms) ms"
  done
  for _ in $(seq 1 50); do
    [ "$(ctl 2> /dev/null | grep -c ' Active ')" = 2 ] && break
    sleep 0.2
  done
}
for fam in $families; do media "$fam"; done

# 4. QUIC: 4 MB up and 8 MB down on one stream, checked by hash.
if [ $HAVE_QUIC = 1 ]; then
  for fam in $families; do
    tcx "$PYQ" "$APPS/quic.py" get "$(addr "$fam")" 4433 "$WORK/cert.pem" $NAME 4000000 8000000 > "$WORK/quic$fam.json" 2> "$WORK/quic$fam.log" \
      || fail "QUIC IPv$fam: $(cat "$WORK/quic$fam.json" "$WORK/quic$fam.log")"
    note "QUIC, IPv$fam: handshake $(field "$WORK/quic$fam.json" handshake_ms) ms," \
      "4 MB up at $(field "$WORK/quic$fam.json" up_mbit) Mbit/s, 8 MB down at $(field "$WORK/quic$fam.json" down_mbit) Mbit/s, content unchanged"
  done
else
  note "QUIC: not run (no aioquic in $PYQ)"
fi

# Until here no inner packet was larger than the tunnel's MTU: whatever
# the kernel fragmented so far is outer packets (read in step 6).
outer_frag() {
  echo "$(ip netns exec tc nstat -az IpFragCreates | awk '/IpFragCreates/ { print $2 }')" \
    "$(ip netns exec tp nstat -az IpReasmOKs | awk '/IpReasmOKs/ { print $2 }')"
}
[ -n "${UNDERLAY_MTU:-}" ] && read -r frag reasm <<EOF2
$(outer_frag)
EOF2

# 5. Sizes around the MTU. The tunnel carries 1380 bytes. Above it, a
#    packet that may not be fragmented is refused at the client, with the
#    MTU to use; UDP of every size from 1300 to 1500 bytes, and a few
#    larger ones, come back unchanged.
for fam in $families; do
  over=1353; [ "$fam" = 6 ] && over=1333
  out="$(tcx ping -$fam -c 1 -W 1 -M do -s $over "$(addr "$fam")" 2>&1 || true)"
  echo "$out" | grep -qiE "mtu[ =]1380|message too long" || fail "ping -$fam -M do -s $over: $out"
  ip netns exec ti python3 - > /dev/null 2>&1 <<'PY' &
import socket
try:
    s = socket.socket(socket.AF_INET6, socket.SOCK_DGRAM)
    s.setsockopt(socket.IPPROTO_IPV6, socket.IPV6_V6ONLY, 0); s.bind(("::", 9003))
except OSError:
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM); s.bind(("0.0.0.0", 9003))
s.settimeout(5)
try:
    while True:
        d, a = s.recvfrom(65536); s.sendto(d, a)
except socket.timeout:
    pass
PY
  echo=$!
  sleep 0.3
  tcx python3 - "$(addr "$fam")" <<'PY' || fail "IPv$fam UDP sizes"
import socket, sys
host = sys.argv[1]
s = socket.socket(socket.AF_INET6 if ":" in host else socket.AF_INET, socket.SOCK_DGRAM)
s.settimeout(3)
for n in [1, 2, 64] + list(range(1300, 1501)) + [2000, 2760, 2761, 8000, 65000]:
    data = bytes((i * 7 + n) % 251 for i in range(n))
    s.sendto(data, (host, 9003))
    back = s.recvfrom(65536)[0]
    assert back == data, f"{n} bytes: got {len(back)}"
PY
  wait $echo || true
  note "IPv$fam sizes: above the MTU with DF, refused at the client with MTU 1380; UDP of 1 to 65000 bytes (every size from 1300 to 1500) returned unchanged"
done

# 6. With UNDERLAY_MTU: how the outer packets crossed the smaller link.
#    (Step 5 sends inner packets the kernel itself fragments: its counters
#    are read before it.)
if [ -n "${UNDERLAY_MTU:-}" ]; then
  ctl > "$WORK/paths.txt"
  ip netns exec tc "$BIN/tresse-ctl" -s "$WORK/client.sock" metrics > "$WORK/metrics.txt"
  mtus="$(awk '/^tresse_path_mtu_bytes/ { printf "%s ", $2 }' "$WORK/metrics.txt")"
  cut="$(awk '/^tresse_fragmented_payloads_total/ { print $2 }' "$WORK/metrics.txt")"
  note "link A with an MTU of $UNDERLAY_MTU: $frag outer fragments sent by the client and $reasm datagrams put back together at the PoP before the oversized inner packets of step 5; datagram size per path: $mtus; payloads cut in two by the session: $cut; paths at the end: $(grep -c ' Active ' "$WORK/paths.txt") active"
  # The session finds each path's size and keeps to it (ADR 0032): the
  # kernel has nothing left to fragment.
  [ "$frag" = 0 ] && [ "$reasm" = 0 ] || fail "outer packets were fragmented: $frag sent, $reasm put back together"
fi

cat "$REPORT"
[ -n "${GITHUB_STEP_SUMMARY:-}" ] && cat "$REPORT" >> "$GITHUB_STEP_SUMMARY"
echo "PASS"
