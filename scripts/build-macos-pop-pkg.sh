#!/bin/sh
# Build the macOS PoP installer: tresse-pop (universal) in /usr/local/bin, its
# launcher and pf NAT script in /usr/local/libexec/tresse, the launchd job in
# /Library/LaunchDaemons. For a Mac that stays home and serves the others.
# Usage: scripts/build-macos-pop-pkg.sh   -> target/macos-pop/Tresse-PoP-<version>.pkg
# Signed ad hoc unless SIGN_ID names a "Developer ID" identity (then the
# package is signed with INSTALLER_ID if set).
set -eu
cd "$(dirname "$0")/.."
version="$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)"
out=target/macos-pop
root="$out/root"
src=packaging/macos/pop
rm -rf "$out"
mkdir -p "$root/usr/local/bin" "$root/usr/local/libexec/tresse" \
  "$root/usr/local/share/tresse" "$root/Library/LaunchDaemons"

for target in aarch64-apple-darwin x86_64-apple-darwin; do
  cargo build --release --target "$target" -p tresse-pop
done
lipo -create \
  target/aarch64-apple-darwin/release/tresse-pop \
  target/x86_64-apple-darwin/release/tresse-pop \
  -output "$root/usr/local/bin/tresse-pop"
codesign --force --sign "${SIGN_ID:--}" "$root/usr/local/bin/tresse-pop"
install -m 755 "$src/tresse-pop-run" "$src/pop-nat-macos.sh" "$root/usr/local/libexec/tresse/"
install -m 644 "$src/pop.toml.example" "$root/usr/local/share/tresse/"
install -m 644 "$src/dev.tresse.pop.plist" "$root/Library/LaunchDaemons/"

/usr/bin/xattr -cr "$root"
COPYFILE_DISABLE=1 pkgbuild --root "$root" --scripts "$src/scripts" \
  --identifier dev.tresse.pop.pkg --version "$version" \
  ${INSTALLER_ID:+--sign "$INSTALLER_ID"} \
  "$out/Tresse-PoP-$version.pkg"
echo "$out/Tresse-PoP-$version.pkg"
