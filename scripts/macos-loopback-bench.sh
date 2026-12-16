#!/bin/sh
# The engine and the system's UDP calls on this machine, without a network:
# two drivers over loopback with in-memory devices (crates/tresse-io/examples/
# loopback_bench.rs). Prints a Markdown table: what the packet path costs here,
# which a faster link or a bigger PoP does not change.
# Usage: scripts/macos-loopback-bench.sh [seconds]
set -eu
cd "$(dirname "$0")/.."
secs="${1:-4}"
cargo build --release -q -p tresse-io --example loopback_bench
bin=target/release/examples/loopback_bench
echo "| Packet bytes | Delivered | Rate | CPU per MB |"
echo "|---|---|---|---|"
for size in 1340 600 200; do
  out="$("$bin" "$secs" "$size")"
  rate="$(echo "$out" | sed -n 's/.*delivered in [0-9.]* s: \(.*\)$/\1/p')"
  got="$(echo "$out" | sed -n 's/^\([0-9]*\) of \([0-9]*\) packets.*/\1 of \2/p')"
  cpu="$(echo "$out" | sed -n 's/.*: \([0-9.]*\) ms per MB;.*/\1 ms/p')"
  echo "| $size | $got | $rate | $cpu |"
done
