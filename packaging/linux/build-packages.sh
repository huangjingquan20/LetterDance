#!/usr/bin/env bash
# 从当前源码构建 .deb / .rpm / .tar.gz 到 dist/，并更新 dist/SHA256SUMS.txt。
# 需要 cargo、dpkg-deb、rpmbuild、binutils、desktop-file-utils。可用 cargo-zigbuild 和 zig 链接到 glibc 2.34。
set -euo pipefail
export LC_ALL=C.UTF-8
cd "$(dirname "$0")/../.."
umask 022

MAX_GLIBC=2.34
TARGET=x86_64-unknown-linux-gnu
VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | tr -d '\r' | head -n1)
HOMEPAGE=https://github.com/huangjingquan20/LetterDance

for tool in cargo dpkg-deb rpmbuild objdump sha256sum desktop-file-validate; do
    command -v "$tool" >/dev/null || { echo "缺少工具: $tool" >&2; exit 1; }
done

if cargo zigbuild --help >/dev/null 2>&1; then
    cargo zigbuild --release --locked --target "$TARGET.$MAX_GLIBC"
else
    cargo build --release --locked --target "$TARGET"
fi
BIN=${CARGO_TARGET_DIR:-target}/$TARGET/release/letter_dance

# 强、弱符号版本需求都不能超过上限。
NEEDED=$(objdump -p "$BIN" | grep -o 'GLIBC_[0-9.]*' | sed 's/GLIBC_//' | sort -Vu | tail -n1)
if [ "$(printf '%s\n%s\n' "$NEEDED" "$MAX_GLIBC" | sort -V | tail -n1)" != "$MAX_GLIBC" ]; then
    echo "二进制需要 GLIBC $NEEDED > $MAX_GLIBC；请安装 cargo-zigbuild 后重试" >&2
    exit 1
fi
echo "最高 GLIBC 版本需求: $NEEDED"

desktop-file-validate packaging/linux/letterdance.desktop

WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT
chmod 755 "$WORK"
mkdir -p dist

# ---- 系统包公共文件树 ----
ROOT=$WORK/root
install -Dm755 "$BIN" "$ROOT/usr/bin/letter_dance"
install -Dm644 packaging/linux/letterdance.desktop "$ROOT/usr/share/applications/letterdance.desktop"
install -Dm644 packaging/linux/letterdance.svg "$ROOT/usr/share/icons/hicolor/scalable/apps/letterdance.svg"
install -Dm644 LICENSE "$ROOT/usr/share/doc/letter-dance/copyright"
install -Dm644 README.md "$ROOT/usr/share/doc/letter-dance/README.md"

# ---- deb ----
DEB=dist/letter-dance_${VERSION}_amd64.deb
cp -a "$ROOT" "$WORK/deb"
mkdir "$WORK/deb/DEBIAN"
cat >"$WORK/deb/DEBIAN/control" <<EOF
Package: letter-dance
Version: $VERSION
Architecture: amd64
Maintainer: huangjingquan20 <266102174+huangjingquan20@users.noreply.github.com>
Homepage: $HOMEPAGE
Installed-Size: $(du -sk "$ROOT" | cut -f1)
Depends: libc6 (>= $MAX_GLIBC), libgcc-s1, at-spi2-core
Recommends: libgtk-3-0t64 | libgtk-3-0, xdg-utils, picom | compton | xcompmgr
Conflicts: letterdance
Replaces: letterdance
Provides: letterdance
Section: utils
Priority: optional
Description: Typing animation overlay for X11 desktops
 Newly typed characters rise into place, including Chinese IME commits.
EOF
dpkg-deb --root-owner-group --build "$WORK/deb" "$DEB" >/dev/null

# ---- rpm（只用 soname 依赖，不写某个发行版的包名） ----
cat >"$WORK/letter-dance.spec" <<EOF
%global debug_package %{nil}
%global __strip /bin/true
%global __os_install_post %{nil}
%global _build_id_links none
Name: letter-dance
Version: $VERSION
Release: 1
Summary: Typing animation overlay for X11 desktops
License: MIT
URL: $HOMEPAGE
AutoReqProv: no
Requires: libc.so.6()(64bit)
Requires: libc.so.6(GLIBC_$MAX_GLIBC)(64bit)
Requires: libgcc_s.so.1()(64bit)
Recommends: libgtk-3.so.0()(64bit)
Recommends: at-spi2-core
Recommends: xdg-utils

%description
Newly typed characters rise into place, including Chinese IME commits.

%install
cp -a "$ROOT/." "%{buildroot}/"

%files
/usr/bin/letter_dance
/usr/share/applications/letterdance.desktop
/usr/share/icons/hicolor/scalable/apps/letterdance.svg
%dir /usr/share/doc/letter-dance
%license /usr/share/doc/letter-dance/copyright
%doc /usr/share/doc/letter-dance/README.md
EOF
rpmbuild --quiet -bb --target x86_64 --define "_topdir $WORK/rpm" \
    --define "_dbpath $WORK/rpmdb" "$WORK/letter-dance.spec"
RPM=dist/letter-dance-${VERSION}-1.x86_64.rpm
cp "$WORK/rpm/RPMS/x86_64/letter-dance-${VERSION}-1.x86_64.rpm" "$RPM"

# ---- tar.gz ----
NAME=LetterDance-v${VERSION}-linux-x86_64
TAR=dist/$NAME.tar.gz
install -Dm755 "$BIN" "$WORK/$NAME/letter_dance"
install -Dm755 packaging/linux/install.sh "$WORK/$NAME/install.sh"
install -Dm755 packaging/linux/uninstall.sh "$WORK/$NAME/uninstall.sh"
install -Dm644 packaging/linux/letterdance.desktop "$WORK/$NAME/letterdance.desktop"
install -Dm644 packaging/linux/letterdance.svg "$WORK/$NAME/icons/letterdance.svg"
install -Dm644 LICENSE "$WORK/$NAME/LICENSE"
install -Dm644 README.md "$WORK/$NAME/README.md"
tar -C "$WORK" --owner=0 --group=0 --numeric-owner -czf "$TAR" "$NAME"

# ---- 校验和：替换 Linux 条目，保留其他平台的条目 ----
SUMS=dist/SHA256SUMS.txt
touch "$SUMS"
{
    # Windows 打包脚本写出的行尾可能含 CR，先统一再匹配旧条目。
    sed -E 's/\r$//; /[ *](letter-?dance[_-].*\.(deb|rpm)|LetterDance-v.*-linux-.*\.tar\.gz)$/d' "$SUMS"
    (cd dist && sha256sum "${DEB#dist/}" "${RPM#dist/}" "${TAR#dist/}")
} >"$WORK/sums"
install -m644 "$WORK/sums" "$SUMS"

(cd dist && sha256sum --ignore-missing -c SHA256SUMS.txt)
ls -l "$DEB" "$RPM" "$TAR" "$SUMS"
