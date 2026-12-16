#!/bin/sh
# Build Tresse.xcframework for macOS: the static library (arm64 and x86_64
# in one slice) with its header and module map. macOS with Xcode only.
set -eu
cd "$(dirname "$0")/.."
out=target/xcframework-macos
rm -rf "$out"
mkdir -p "$out/include" "$out/lib"
for target in aarch64-apple-darwin x86_64-apple-darwin; do
  cargo build --release --target "$target" -p tresse-ffi
done
cp crates/tresse-ffi/include/tresse.h "$out/include/"
cat > "$out/include/module.modulemap" <<MAP
module TresseFFI {
    header "tresse.h"
    export *
}
MAP
lipo -create \
  target/aarch64-apple-darwin/release/libtresse_ffi.a \
  target/x86_64-apple-darwin/release/libtresse_ffi.a \
  -output "$out/lib/libtresse_ffi.a"
xcodebuild -create-xcframework \
  -library "$out/lib/libtresse_ffi.a" -headers "$out/include" \
  -output "$out/Tresse.xcframework"
echo "$out/Tresse.xcframework"
