#!/usr/bin/env bash
# 卸载便携包安装的 LetterDance。用法: ./uninstall.sh [--prefix DIR] [--purge-config]
# --purge-config 同时删除用户配置、自启项、运行时文件和导出的诊断报告。
set -euo pipefail

SELF_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
PREFIX=""
PURGE=0
while [ $# -gt 0 ]; do
    case $1 in
        --prefix) [ $# -ge 2 ] || { echo "--prefix 需要目录" >&2; exit 2; }; PREFIX=$2; shift 2 ;;
        --prefix=*) PREFIX=${1#--prefix=}; shift ;;
        --purge-config) PURGE=1; shift ;;
        -h|--help) sed -n '2,3p' "${BASH_SOURCE[0]}" | sed 's/^# //'; exit 0 ;;
        *) echo "未知参数: $1" >&2; exit 2 ;;
    esac
done
if [ -z "$PREFIX" ]; then
    case $SELF_DIR in
        */share/letterdance) PREFIX=${SELF_DIR%/share/letterdance} ;;
        *) if [ "$(id -u)" = 0 ]; then PREFIX=/usr/local; else PREFIX="${HOME:?}/.local"; fi ;;
    esac
fi
case $PREFIX in /*) ;; *) PREFIX="$PWD/$PREFIX" ;; esac

BIN="$PREFIX/bin/letter_dance"
MANIFEST_DIR="$PREFIX/share/letterdance"

# 只停掉从这个安装位置启动的进程。
if [ -e "$BIN" ]; then
    REAL=$(readlink -f -- "$BIN")
    for exe in /proc/[0-9]*/exe; do
        if [ "$(readlink -- "$exe" 2>/dev/null || true)" = "$REAL" ]; then
            pid=${exe#/proc/}
            kill -TERM "${pid%/exe}" 2>/dev/null || true
        fi
    done
    sleep 0.5
fi

CONFIG=${XDG_CONFIG_HOME:-}
case $CONFIG in /*) ;; *) CONFIG="${HOME:?}/.config" ;; esac
AUTOSTART="$CONFIG/autostart/letterdance.desktop"
# 指向本安装的自启项即使不清配置也要删掉（%、\ 等在 Exec 里有转义，用解码后比较）。
if [ -f "$AUTOSTART" ]; then
    exec_line=$(sed -n 's/^Exec=\(env \)\{0,1\}"\(.*\)" --autostart$/\2/p' "$AUTOSTART")
    exec_line=${exec_line//'%%'/'%'}
    exec_line=${exec_line//'\\\\'/'\'}
    exec_line=${exec_line//'\\'/}
    if [ "$exec_line" = "$BIN" ]; then rm -f -- "$AUTOSTART"; fi
fi

rm -f -- "$BIN" \
    "$PREFIX/share/applications/letterdance.desktop" \
    "$PREFIX/share/icons/hicolor/scalable/apps/letterdance.svg" \
    "$MANIFEST_DIR/LICENSE" "$MANIFEST_DIR/uninstall.sh"

if [ "$PURGE" = 1 ]; then
    rm -f -- "$AUTOSTART"
    rm -rf -- "$CONFIG/letterdance"
    rm -f -- "${HOME:?}/letterdance-diagnostics.txt"
    rm -rf -- "/tmp/letterdance-$(id -u)" "$HOME/.cache/letterdance-run"
    case ${XDG_RUNTIME_DIR:-} in /*) rm -rf -- "$XDG_RUNTIME_DIR/letterdance" ;; esac
    echo "已卸载并清除用户配置"
else
    echo "已卸载（用户配置保留在 $CONFIG/letterdance）"
fi
if [ -f "$MANIFEST_DIR/created-dirs" ]; then
    mapfile -t CREATED <"$MANIFEST_DIR/created-dirs"
    rm -f -- "$MANIFEST_DIR/created-dirs"
    # 深的目录先删；非空目录保留。
    while IFS= read -r dir; do
        rmdir -- "$dir" 2>/dev/null || true
    done < <(printf '%s\n' "${CREATED[@]}" | awk '{ print length($0) "\t" $0 }' | sort -rn | cut -f2-)
fi
