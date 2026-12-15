#!/bin/sh
# Build Tresse.xcframework: the static library for iPhone and for the
# simulators, with its header and module map. macOS with Xcode only.
set -eu
cd "$(dirname "$0")/.."
out=target/xcframework
rm -rf "$out"
mkdir -p "$out/include" "$out/sim"
for target in aarch64-apple-ios aarch64-apple-ios-sim x86_64-apple-ios; do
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
  target/aarch64-apple-ios-sim/release/libtresse_ffi.a \
  target/x86_64-apple-ios/release/libtresse_ffi.a \
  -output "$out/sim/libtresse_ffi.a"
xcodebuild -create-xcframework \
  -library target/aarch64-apple-ios/release/libtresse_ffi.a -headers "$out/include" \
  -library "$out/sim/libtresse_ffi.a" -headers "$out/include" \
  -output "$out/Tresse.xcframework"
echo "$out/Tresse.xcframework"
