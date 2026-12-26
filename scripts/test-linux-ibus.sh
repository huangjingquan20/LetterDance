#!/bin/bash
set -eu
if [[ $1 != --inside ]]; then
    bin=$(realpath "$1")
    tmp=$(mktemp -d)
    trap 'rm -rf "$tmp"' EXIT
    HOME="$tmp" XDG_RUNTIME_DIR="$tmp" XDG_CONFIG_HOME="$tmp/.config" XDG_SESSION_TYPE=x11 GDK_BACKEND=x11 GTK_IM_MODULE=ibus NO_AT_BRIDGE=0 LANG=C.UTF-8 timeout 45 xvfb-run -a dbus-run-session -- bash "$0" --inside "$bin"
    exit
fi
cd "$HOME"
openbox >wm.log 2>&1 &
wm=$!
trap 'kill "$wm" ${app:-} ${editor:-} 2>/dev/null || true' EXIT
ibus-daemon -drx --emoji-extension=disable
sleep 2
"$2" --autostart --debug 2>app.log &
app=$!
/usr/bin/python3 -u - >entry.log <<'PY' &
import gi
gi.require_version("Gtk","3.0")
from gi.repository import Gtk
w=Gtk.Window(title="Pinyin test")
e=Gtk.Entry()
e.connect("preedit-changed",lambda e,s: print("preedit",s))
e.connect("changed",lambda e: print("commit",e.get_text()))
w.add(e)
w.show_all()
Gtk.main()
PY
editor=$!
id=$(timeout 8 xdotool search --sync --onlyvisible --name '^Pinyin test$' | head -1)
xdotool windowactivate --sync "$id"
sleep .6
ibus engine libpinyin || true
sleep 1
ibus engine | grep -x libpinyin
for word in nihao zhongguo; do
    echo "typing $word"
    start=$(wc -l <app.log)
    xdotool type --delay 180 "$word"
    sleep .5
    tail -n +$((start+1)) app.log >preview.log
    grep "spawn " preview.log || true
    echo "Preview frames $(grep -c uploaded=true preview.log || true)"
    start=$(wc -l <app.log)
    xdotool key space
    sleep .7
    tail -n +$((start+1)) app.log >commit.log
    cat entry.log
    grep -E 'spawn |skip:' commit.log || true
    grep -c 'uploaded=true' commit.log || true
    grep -q 'spawn role=.*inserted=2 .*glyphs=2' commit.log
    grep -q 'uploaded=true' commit.log
done
grep -q '^commit 你好中国$' entry.log
grep -q '^preedit .' entry.log
"$2" --quit
wait "$app"
echo IBUS_PASS
