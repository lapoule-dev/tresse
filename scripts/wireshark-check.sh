#!/usr/bin/env bash
# The Wireshark dissector (tools/wireshark/tresse.lua) against a capture
# of a simulated run: every datagram is read as tresse, its sequence
# numbers come out, nothing is malformed, and trace records are decoded.
# Needs tshark. Wireshark does not load Lua scripts for root: run as a
# user.
set -euo pipefail
cd "$(dirname "$0")/.."
work="$(mktemp -d /var/tmp/tresse-ws.XXXXXX)"; trap 'rm -rf "$work"' EXIT
cap="$work/run.pcapng"

sent="$(TRESSE_CAPTURE="$cap" cargo test --release -p tresse-sim --test capture \
  the_capture_is_written_where_asked -- --nocapture 2> /dev/null \
  | sed -n 's/.*: \([0-9]*\) datagrams$/\1/p')"
[ -n "$sent" ] || { echo "FAIL: no capture written"; exit 1; }

cp tools/wireshark/tresse.lua "$work/"
as_user=()
if [ "$(id -u)" = 0 ]; then
  chmod -R a+rX "$work"; touch "$work/err"; chmod a+w "$work/err"
  as_user=(runuser -u nobody -- env "HOME=$work")
fi
ts() { "${as_user[@]}" tshark -X "lua_script:$work/tresse.lua" -r "$cap" "$@" 2> "$work/err"; }
read_as_tresse="$(ts -Y tresse -T fields -e tresse.path_id -e tresse.path_seq | grep -c '^[0-9]')"
[ "$read_as_tresse" = "$sent" ] || { echo "FAIL: $read_as_tresse of $sent datagrams read as tresse"; cat "$work/err"; exit 1; }
bad="$(ts -Y '_ws.malformed || _ws.lua.error' | wc -l)"
[ "$bad" = 0 ] || { echo "FAIL: $bad malformed packets"; exit 1; }
status="$(ts -Y 'tresse.frame == 0x03' | wc -l)"
[ "$status" -gt 10 ] || { echo "FAIL: $status PATH_STATUS frames"; exit 1; }
samples="$(ts -Y 'tresse_trace.kind == 2' -T fields -e tresse_trace.bandwidth_kbps | grep -c '^[0-9]')"
[ "$samples" -gt 20 ] || { echo "FAIL: $samples path samples decoded"; exit 1; }
echo "PASS: $sent datagrams read as tresse, $status PATH_STATUS, $samples path samples, nothing malformed"
