#!/bin/sh
# Build the static library for the host and run a C program linked against
# it through include/tresse.h (Linux and macOS).
set -eu
cd "$(dirname "$0")/.."
cargo build --release -p tresse-ffi
out=target/release
case "$(uname -s)" in
  Darwin) libs="-framework Security -framework CoreFoundation -framework SystemConfiguration -liconv -lresolv" ;;
  *) libs="-lpthread -ldl -lm" ;;
esac
# shellcheck disable=SC2086
cc -Wall -Wextra -Werror -Icrates/tresse-ffi/include crates/tresse-ffi/tests/smoke.c \
  "$out/libtresse_ffi.a" $libs -o "$out/ffi-smoke"
"$out/ffi-smoke"
