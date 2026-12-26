#!/usr/bin/env bash
# 安装 LetterDance（便携包）。用法: ./install.sh [--prefix DIR] [--autostart]
# 默认前缀：root 为 /usr/local，其他用户为 ~/.local。卸载见 uninstall.sh。
set -euo pipefail

HERE=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
PREFIX=""
AUTOSTART=0
usage() { sed -n '2,3p' "${BASH_SOURCE[0]}" | sed 's/^# //'; }
while [ $# -gt 0 ]; do
    case $1 in
        --prefix) [ $# -ge 2 ] || { echo "--prefix 需要目录" >&2; exit 2; }; PREFIX=$2; shift 2 ;;
        --prefix=*) PREFIX=${1#--prefix=}; shift ;;
        --autostart) AUTOSTART=1; shift ;;
        -h|--help) usage; exit 0 ;;
        *) echo "未知参数: $1" >&2; usage >&2; exit 2 ;;
    esac
done
if [ -z "$PREFIX" ]; then
    if [ "$(id -u)" = 0 ]; then PREFIX=/usr/local; else PREFIX="${HOME:?}/.local"; fi
fi
case $PREFIX in *$'\n'*) echo "前缀不能包含换行" >&2; exit 2 ;; esac
# 保证从已安装的卸载脚本推导出的路径和自启项一致（相对路径、尾随斜杠等）。
PREFIX=$(realpath -m -- "$PREFIX")

MANIFEST_DIR="$PREFIX/share/letterdance"
MANIFEST="$MANIFEST_DIR/created-dirs"
CREATED=()
# 记录本次新建的目录，卸载时只删这些（且仅当为空）。
make_dir() {
    local dir=$1 missing=()
    while [ ! -d "$dir" ]; do
        missing=("$dir" "${missing[@]}")
        dir=$(dirname -- "$dir")
    done
    [ ${#missing[@]} -eq 0 ] && return 0
    mkdir -p -- "$1"
    CREATED+=("${missing[@]}")
}

# Desktop Entry 的 Exec 参数转义（与程序自身写自启项的规则一致）。
exec_quote() {
    local s=$1 out="" c i
    for ((i = 0; i < ${#s}; i++)); do
        c=${s:i:1}
        case $c in
            '"' | '`' | '$') out+='\\'"$c" ;;
            '\') out+='\\\\' ;;
            '%') out+='%%' ;;
            *) out+=$c ;;
        esac
    done
    # GLib 在展开 %% 之前就检查首个参数是否存在，路径含 % 时用 env 做首个参数。
    case $s in
        *=*) ;;
        *%*) printf 'env ' ;;
    esac
    printf '"%s"' "$out"
}

BIN="$PREFIX/bin/letter_dance"
ICON="$PREFIX/share/icons/hicolor/scalable/apps/letterdance.svg"
DESKTOP="$PREFIX/share/applications/letterdance.desktop"
for d in "$PREFIX/bin" "$(dirname -- "$ICON")" "$(dirname -- "$DESKTOP")" "$MANIFEST_DIR"; do
    make_dir "$d"
done
install -m755 -- "$HERE/letter_dance" "$BIN"
install -m644 -- "$HERE/icons/letterdance.svg" "$ICON"
install -m755 -- "$HERE/uninstall.sh" "$MANIFEST_DIR/uninstall.sh"
install -m644 -- "$HERE/LICENSE" "$MANIFEST_DIR/LICENSE"

QUOTED=$(exec_quote "$BIN")
ICON_VALUE=${ICON//\\/\\\\}
while IFS= read -r line || [ -n "$line" ]; do
    case $line in
        Exec=letter_dance*) printf 'Exec=%s%s\n' "$QUOTED" "${line#Exec=letter_dance}" ;;
        Icon=*) printf 'Icon=%s\n' "$ICON_VALUE" ;;
        *) printf '%s\n' "$line" ;;
    esac
done <"$HERE/letterdance.desktop" >"$DESKTOP"
chmod 644 -- "$DESKTOP"

if [ "$AUTOSTART" = 1 ]; then
    CONFIG=${XDG_CONFIG_HOME:-}
    case $CONFIG in /*) ;; *) CONFIG="${HOME:?}/.config" ;; esac
    make_dir "$CONFIG/autostart"
    printf '[Desktop Entry]\nType=Application\nName=LetterDance\nExec=%s --autostart\nTerminal=false\n' \
        "$QUOTED" >"$CONFIG/autostart/letterdance.desktop"
    chmod 600 -- "$CONFIG/autostart/letterdance.desktop"
fi

# 重复安装时保留第一次记录的目录。
if [ ${#CREATED[@]} -gt 0 ]; then
    printf '%s\n' "${CREATED[@]}" >>"$MANIFEST"
fi

echo "已安装到 $PREFIX"
echo "启动: $BIN    卸载: $MANIFEST_DIR/uninstall.sh [--purge-config]"
