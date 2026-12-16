#!/bin/sh
# Build a Debian package with dpkg-deb, for the host's architecture.
# Usage: packaging/build-deb.sh pop|client
# Output: target/deb/tresse-<name>_<version>_<arch>.deb
set -eu
cd "$(dirname "$0")/.."
name="$1"
case "$name" in
  pop) bins="tresse-pop"; depends="nftables, iproute2" ;;
  client) bins="tresse-client tresse-ctl"; depends="iproute2" ;;
  *) echo "usage: $0 pop|client" >&2; exit 2 ;;
esac
pkg="tresse-$name"
version="$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)"
# A release build (RELEASE=1, set by the release workflow) carries the
# plain version; any other build also says which commit it comes from.
if [ "${RELEASE:-0}" != 1 ]; then
  rev="$(git rev-parse --short HEAD 2>/dev/null || echo unknown)"
  version="$version+git$rev"
fi
arch="$(dpkg --print-architecture)"
cargo build --release -p "$pkg"

root="target/deb/$pkg"
rm -rf "$root"
install -d "$root/DEBIAN" "$root/usr/bin" "$root/usr/share/tresse" \
  "$root/usr/share/doc/$pkg" "$root/lib/systemd/system" "$root/etc/tresse"
for b in $bins; do
  install -m 0755 "target/release/$b" "$root/usr/bin/$b"
done
install -m 0644 "packaging/$name/$pkg.service" "$root/lib/systemd/system/"
# Not under /usr/share/doc: minimal images drop that directory.
install -m 0644 "packaging/$name/$name.toml.example" "$root/usr/share/tresse/"
install -m 0644 README.md "$root/usr/share/doc/$pkg/"
case "$name" in
  pop)
    install -m 0755 scripts/pop-nat.sh packaging/pop/pop-rate.sh packaging/pop/pop-post-start.sh "$root/usr/share/tresse/"
    install -d "$root/etc/default"
    install -m 0644 packaging/pop/default "$root/etc/default/tresse-pop"
    echo "/etc/default/tresse-pop" > "$root/DEBIAN/conffiles"
    ;;
  client)
    install -m 0755 scripts/client-tproxy.sh scripts/client-mss.sh "$root/usr/share/tresse/"
    ;;
esac
cat > "$root/DEBIAN/control" <<CONTROL
Package: $pkg
Version: $version
Architecture: $arch
Maintainer: tresse <noreply@github.com>
Depends: libc6, $depends
Section: net
Priority: optional
Homepage: https://github.com/valdo404/tresse
Description: tresse $name: multipath tunnel bonding several links
 tresse keeps one session over every available link at once (Wi-Fi,
 cellular, tethered phones) between a device and a PoP.
CONTROL
cat > "$root/DEBIAN/postinst" <<POSTINST
#!/bin/sh
set -e
chmod 0750 /etc/tresse
if [ -d /run/systemd/system ]; then
    systemctl daemon-reload || true
fi
if [ ! -e /etc/tresse/$name.toml ]; then
    echo "$pkg: copy /usr/share/tresse/$name.toml.example to /etc/tresse/$name.toml, edit it, then: systemctl enable --now $pkg"
fi
POSTINST
cat > "$root/DEBIAN/prerm" <<PRERM
#!/bin/sh
set -e
if [ -d /run/systemd/system ]; then
    systemctl stop $pkg || true
fi
PRERM
chmod 0755 "$root/DEBIAN/postinst" "$root/DEBIAN/prerm"
out="target/deb/${pkg}_${version}_${arch}.deb"
dpkg-deb --build --root-owner-group "$root" "$out" >/dev/null
echo "$out"
