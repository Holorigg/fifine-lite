#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
stage=$(mktemp -d)
trap 'rm -rf -- "$stage"' EXIT
version=$(awk -F '"' '/^version = / { print $2; exit }' Cargo.toml)
dpkg-deb -x "dist/linux/FIFINE-Lite-$version-linux-x64.deb" "$stage"
sed "s/^pkgver=.*/pkgver=$version/" packaging/linux/PKGBUILD > "$stage/PKGBUILD"
docker run --rm -e OWNER="$(id -u):$(id -g)" -v "$stage:/build" -w /build archlinux:base-devel bash -euc '
    trap "chown -R $OWNER /build" EXIT
    chown -R nobody: /build
    runuser -u nobody -- makepkg --nodeps --noconfirm
    pacman -Syu --noconfirm
    pacman -U --noconfirm ./*.pkg.tar.zst
    pacman -Qk fifine-lite
    test -x /usr/bin/fifine-lite
    test -f /usr/lib/udev/rules.d/70-fifine-lite.rules
    deps=$(ldd /usr/bin/fifine-lite)
    echo "$deps"
    [[ $deps != *"not found"* ]]
'
cp "$stage"/*.pkg.tar.zst dist/linux/
(cd dist/linux && sha256sum ./*.pkg.tar.zst >> SHA256SUMS-LINUX.txt)
