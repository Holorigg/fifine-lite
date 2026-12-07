#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."
version=$(awk -F '"' '/^version = / { print $2; exit }' Cargo.toml)
binary=target/release/fifine-lite
basename="FIFINE-Lite-${version}-linux-x64"
dist=dist/linux
stage=$(mktemp -d)
trap 'rm -rf -- "$stage"' EXIT

mkdir -p "$dist" "$stage/$basename"
install -m 755 "$binary" "$stage/$basename/fifine-lite"
install -m 644 LICENSE README.linux.md packaging/linux/70-fifine-lite.rules "$stage/$basename/"
tar -czf "$dist/$basename.tar.gz" -C "$stage" "$basename"

deb="$stage/deb"
desktop=io.github.holorigg.FifineLite
install -Dm755 "$binary" "$deb/usr/bin/fifine-lite"
install -Dm644 "packaging/linux/$desktop.desktop" "$deb/usr/share/applications/$desktop.desktop"
install -Dm644 ui/images/app-icon.png "$deb/usr/share/icons/hicolor/512x512/apps/$desktop.png"
install -Dm644 packaging/linux/70-fifine-lite.rules "$deb/usr/lib/udev/rules.d/70-fifine-lite.rules"
install -Dm644 LICENSE "$deb/usr/share/doc/fifine-lite/copyright"
install -Dm644 README.linux.md "$deb/usr/share/doc/fifine-lite/README.md"
mkdir -p "$deb/DEBIAN"
cat > "$deb/DEBIAN/control" <<EOF
Package: fifine-lite
Version: $version
Architecture: amd64
Maintainer: Holorigg <94655252+Holorigg@users.noreply.github.com>
Section: sound
Priority: optional
Depends: libc6 (>= 2.39), libgcc-s1, libasound2t64, libpulse0, libudev1, libfontconfig1, libx11-6, libx11-xcb1, libxcb1, libxcursor1, libxkbcommon0, libxkbcommon-x11-0, libwayland-client0
Homepage: https://github.com/Holorigg/fifine-lite
Description: Control FIFINE microphones and BM88 Pro lighting
 A desktop app for supported FIFINE USB microphones and accessories.
EOF
dpkg-deb --root-owner-group --build "$deb" "$dist/${basename}.deb"

(
    cd "$dist"
    sha256sum "${basename}.deb" "${basename}.tar.gz" > SHA256SUMS-LINUX.txt
)
