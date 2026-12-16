#!/bin/sh
# Build the macOS installer: tresse-client and tresse-ctl in /usr/local/bin,
# the launchd job, and the menu bar app in /Applications.
# Usage: scripts/build-macos-pkg.sh   -> target/macos/Tresse-<version>.pkg
# The app is signed ad hoc unless SIGN_ID names a "Developer ID" identity
# (then the package is signed with INSTALLER_ID if set).
set -eu
cd "$(dirname "$0")/.."
version="$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)"
out=target/macos
root="$out/root"
rm -rf "$out"
mkdir -p "$root/usr/local/bin" "$root/Library/LaunchDaemons" "$root/Applications"

for target in aarch64-apple-darwin x86_64-apple-darwin; do
  cargo build --release --target "$target" -p tresse-client
done
for b in tresse-client tresse-ctl; do
  lipo -create \
    "target/aarch64-apple-darwin/release/$b" \
    "target/x86_64-apple-darwin/release/$b" \
    -output "$root/usr/local/bin/$b"
  codesign --force --sign "${SIGN_ID:--}" "$root/usr/local/bin/$b"
done
install -m 644 packaging/macos/dev.tresse.client.plist "$root/Library/LaunchDaemons/"

(cd apps/macos && xcodegen generate >/dev/null)
xcodebuild -project apps/macos/TresseMac.xcodeproj -scheme TresseMenu \
  -configuration Release -derivedDataPath "$out/derived" \
  CODE_SIGN_IDENTITY="${SIGN_ID:--}" CODE_SIGNING_REQUIRED=NO build >/dev/null
cp -R "$out/derived/Build/Products/Release/Tresse.app" "$root/Applications/"

COPYFILE_DISABLE=1 pkgbuild --root "$root" --scripts packaging/macos/scripts \
  --identifier dev.tresse.pkg --version "$version" \
  ${INSTALLER_ID:+--sign "$INSTALLER_ID"} \
  "$out/Tresse-$version.pkg"
echo "$out/Tresse-$version.pkg"
