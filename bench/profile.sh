#!/usr/bin/env bash
# Instruction-count profile of the per-packet work (roadmap PR 10a).
#
#   bench/profile.sh [--check BASELINE] [CASE_FILTER]
#
# Runs each `tresse-bench micro` case under callgrind and reports the
# instructions per packet (deterministic, unlike wall time on a shared
# machine) and the functions that cost most. With --check, fails when a case
# costs more than 15 % above BASELINE (bench/profile-baseline.json): the CI
# uses it to catch regressions. Needs valgrind and a release build.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BIN="$ROOT/target/release/tresse-bench"
OUT="${PROFILE_OUT:-$ROOT/target/profile}"
BASELINE=""
if [ "${1:-}" = "--check" ]; then BASELINE="$2"; shift 2; fi
FILTER="${1:-}"
CASES="core/bulk-1400-1path core/bulk-1400-2paths core/rt-160-dup adapt/classify-1400 crypto/wireguard-1400"

[ -x "$BIN" ] || cargo build --release -p tresse-bench --manifest-path "$ROOT/Cargo.toml"
mkdir -p "$OUT"

echo "| Case | Instructions / packet |"
echo "|---|---|"
: > "$OUT/results.tsv"
for c in $CASES; do
  case "$c" in *"$FILTER"*) ;; *) continue ;; esac
  f="$OUT/$(echo "$c" | tr / _)"
  valgrind --tool=callgrind --callgrind-out-file="$f.cg" \
    "$BIN" micro --budget-ms 1500 --only "$c" --json "$f.json" > /dev/null 2> "$f.log"
  ir=$(sed -n 's/^summary: \([0-9]*\)/\1/p' "$f.cg")
  packets=$(python3 -c "import json,sys;print(json.load(open(sys.argv[1]))[0]['packets'])" "$f.json")
  per=$((ir / packets))
  printf '%s\t%s\n' "$c" "$per" >> "$OUT/results.tsv"
  echo "| $c | $per |"
  callgrind_annotate --inclusive=no "$f.cg" 2> /dev/null \
    | sed -n '/^Ir *file:function/,$p' | sed -n '3,10p' > "$f.top"
done

echo
echo "Most expensive functions (self cost), per case: $OUT/*.top"

if [ -n "$BASELINE" ]; then
  python3 - "$OUT/results.tsv" "$BASELINE" <<'PY'
import json, sys
base = json.load(open(sys.argv[2]))
bad = []
for line in open(sys.argv[1]):
    case, per = line.split("\t")
    per = int(per)
    ref = base.get(case)
    if ref is None:
        continue
    ratio = per / ref
    status = "ok" if ratio <= 1.15 else "REGRESSION"
    print(f"{case}: {per} instructions / packet, baseline {ref} ({ratio:.2f}x) {status}")
    if ratio > 1.15:
        bad.append(case)
if bad:
    sys.exit(f"regression above 15 %: {', '.join(bad)}")
PY
fi
