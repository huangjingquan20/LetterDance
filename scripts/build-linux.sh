#!/usr/bin/env bash
# 在 Linux 上构建 LetterDance 的 .deb 与便携 tar.gz（输出到 dist/）。
set -euo pipefail
cd "$(dirname "$0")/.."

VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n1)
ARCH=$(dpkg --print-architecture 2>/dev/null || echo amd64)
cargo build --release --locked

STAGE=$(mktemp -d)
trap 'rm -rf "$STAGE"' EXIT
chmod 755 "$STAGE"
install -Dm755 target/release/letter_dance "$STAGE/usr/bin/letter_dance"
install -Dm644 LICENSE "$STAGE/usr/share/doc/letterdance/copyright"
install -Dm644 packaging/linux/letterdance.desktop "$STAGE/usr/share/applications/letterdance.desktop"

mkdir -p dist
tar -C "$STAGE/usr/bin" -czf "dist/LetterDance-v$VERSION-linux-$ARCH.tar.gz" letter_dance

if command -v dpkg-deb >/dev/null; then
    GLIBC=$(objdump -T target/release/letter_dance 2>/dev/null | grep -o 'GLIBC_[0-9.]*' | sed 's/GLIBC_//' | sort -V | tail -n1 || true)
    mkdir -p "$STAGE/DEBIAN"
    cat >"$STAGE/DEBIAN/control" <<EOF
Package: letterdance
Version: $VERSION
Architecture: $ARCH
Maintainer: huangjingquan20 <266102174+huangjingquan20@users.noreply.github.com>
Depends: libc6 (>= ${GLIBC:-2.34}), libgcc-s1, at-spi2-core
Recommends: picom | compton | xcompmgr, xdg-utils, libgtk-3-0t64 | libgtk-3-0
Section: utils
Priority: optional
Description: Typing animation overlay for X11 desktops
 Newly typed characters rise into place, including Chinese IME commits.
EOF
    dpkg-deb --root-owner-group --build "$STAGE" "dist/letterdance_${VERSION}_$ARCH.deb"
fi
(cd dist && shopt -s nullglob && sha256sum -- *"$VERSION"*.deb *"$VERSION"*.tar.gz >SHA256SUMS-linux.txt)
ls -l dist
