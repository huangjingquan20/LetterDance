#!/usr/bin/env bash
# Run in an isolated X11 session with GTK3, AT-SPI2 and no tray host.
set -euo pipefail
if [[ ${1:-} != --session ]]; then
    bin=$(realpath "${1:-target/debug/letter_dance}")
    tmp=$(mktemp -d)
    trap 'rm -rf "$tmp"' EXIT
    HOME="$tmp" XDG_RUNTIME_DIR="$tmp" XDG_CONFIG_HOME="$tmp/.config" \
        XDG_SESSION_TYPE=x11 GDK_BACKEND=x11 NO_AT_BRIDGE=0 \
        timeout 30s xvfb-run -a -s "-screen 0 1280x800x${DEPTH:-24}" \
        dbus-run-session -- bash "$0" --session "$bin"
    exit
fi
bin=$2
cd "$HOME"
if [[ -n ${CJK_FONT:-} ]]; then
    mkdir -p .local/share/fonts
    ln -s "$CJK_FONT" .local/share/fonts/
fi
openbox >wm.log 2>&1 &
wm=$!
trap 'kill "$wm" ${app:-} ${editor:-} ${comp:-} ${visual:-} 2>/dev/null || true' EXIT
trap 'tail -40 app.log >&2' ERR
touch app.log
for _ in {1..60}; do
    if xprop -root _NET_SUPPORTING_WM_CHECK | grep -q 'window id'; then break; fi
    sleep .05
done
kill -0 "$wm"
"$bin" --diagnose
"$bin" --autostart --debug 2>app.log &
app=$!
wait_log() {
    for _ in {1..60}; do
        if grep -q "$1" app.log; then return; fi
        sleep .05
    done
    return 1
}
wait_log 'ready,'
"$bin" --settings
for _ in {1..60}; do
    xwininfo -root -tree >windows.log
    if grep -q '"LetterDance 参数设置' windows.log; then break; fi
    sleep .05
done
grep -q '"LetterDance 参数设置' windows.log
cat >editor.py <<'PY'
import gi, sys
gi.require_version("Gtk", "3.0")
from gi.repository import Gtk
w = Gtk.Window(title=sys.argv[1])
w.set_default_size(400, 100)
box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL)
# Simulate an IME inserting a whole word in response to a physical key.
def commit_word(entry, event):
    if event.string != "j":
        return False
    entry.set_position(entry.insert_text("中文", entry.get_position()))
    return True

for visible in [True, False]:
    entry = Gtk.Entry()
    entry.connect("key-press-event", commit_word)
    entry.set_visibility(visible)
    box.add(entry)
w.add(box)
w.show_all()
Gtk.main()
PY
/usr/bin/python3 editor.py "Typing test" &
editor=$!
id=$(timeout 5 xdotool search --sync --onlyvisible --name '^Typing test$' | head -1)
xdotool windowactivate --sync "$id"
sleep .5
xdotool type --delay 130 'sample'
wait_log 'spawn role='
wait_log 'frame particles=.*uploaded=true'
sleep .3
xdotool key j
wait_log 'spawn role=.*inserted=2 .*glyphs=2'
xdotool key ctrl+alt+shift+k
wait_log 'enabled=false'
sleep .4
frames=$(grep -c 'frame particles=' app.log)
xdotool type --delay 100 'pause'
sleep .4
test "$(grep -c 'frame particles=' app.log)" = "$frames"
xdotool key ctrl+alt+shift+k
wait_log 'enabled=true'
xdotool key Tab
sleep .3
xdotool type --delay 100 'secret'
sleep .4
test "$(grep -c 'frame particles=' app.log)" = "$frames"
xdotool key shift+Tab
if [[ ${DEPTH:-24} == 24 ]]; then
    xcompmgr >comp.log 2>&1 &
    comp=$!
    sleep .5
    kill -0 "$comp"
fi
xdotool type --delay 130 'resume'
sleep .4
test "$(grep -c 'frame particles=' app.log)" -gt "$frames"
# A second process without an accessibility bridge exercises the pixel fallback.
NO_AT_BRIDGE=1 /usr/bin/python3 editor.py "Visual test" &
visual=$!
id=$(timeout 5 xdotool search --sync --onlyvisible --name '^Visual test$' | head -1)
xdotool windowactivate --sync "$id"
sleep .6
before=$(grep -c 'spawn source=visual' app.log || true)
xdotool type --delay 170 'fallback'
sleep .4
test "$(grep -c 'spawn source=visual' app.log)" -gt "$before"
"$bin" --quit
wait "$app"
echo "X11 GTK smoke passed, $(grep -c 'frame particles=' app.log) frames"
