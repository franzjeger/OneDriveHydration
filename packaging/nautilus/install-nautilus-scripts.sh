#!/bin/sh
# Install the GNOME Files (Nautilus) "Free Up Space" and "Keep on Device"
# scripts for the current user. User scope on purpose, like the Dolphin
# servicemenu: this needs no privileges, and the scripts are data — POSIX
# shell under ~/.local/share/nautilus/scripts, no toolkit, no new dependency.
#
# Nautilus shows a script under right-click → Scripts, named by its
# *filename*, so the generated files are called exactly what the menu should
# say. There is no mimetype filter at all — the entries appear on every
# selection — which is why the containment check lives inside the scripts,
# the same place KIO's wrappers keep it.
#
# The icons are a prerequisite only for the result notifications
# (notify-send names the hicolor application icon); ../icons/install-icons.sh
# installs them. Without them the notification shows no icon and everything
# else still works.
set -eu

here=$(dirname "$(readlink -f "$0")")
mount=$HOME/OneDrive
bin_dir=/usr/local/bin

usage() {
    cat >&2 <<EOF
usage: install-nautilus-scripts.sh [--mount <path>] [--bin-dir <dir>]

  --mount    the sync root; the scripts refuse files outside it.
             default: \$HOME/OneDrive
  --bin-dir  where onedrive-hydrationctl lives, baked in as an absolute path
             so the script never depends on the session's PATH.
             default: /usr/local/bin

Installs two scripts under \$XDG_DATA_HOME/nautilus/scripts
(default ~/.local/share/nautilus/scripts).
EOF
    exit 2
}

while [ "$#" -gt 0 ]; do
    case $1 in
        --mount) [ "$#" -ge 2 ] || usage; mount=$2; shift 2 ;;
        --bin-dir) [ "$#" -ge 2 ] || usage; bin_dir=$2; shift 2 ;;
        -h | --help) usage ;;
        *) printf 'unknown argument: %s\n\n' "$1" >&2; usage ;;
    esac
done

mount=${mount%/}
data_home=${XDG_DATA_HOME:-$HOME/.local/share}

# Refuse rather than guess, and say which fact was wrong — the installer's
# style, for the same reason: every one of these is baked into a generated
# file that nothing will validate later.
case "$mount$bin_dir$data_home" in
    *'
'*)
        printf 'refused: paths cannot contain newlines.\n' >&2
        exit 1
        ;;
esac
case "$mount" in
    /*) ;;
    *)
        printf 'refused: sync root %s must be an absolute path.\n' "$mount" >&2
        exit 1
        ;;
esac
if [ ! -d "$mount" ]; then
    printf 'refused: sync root %s does not exist.\n' "$mount" >&2
    printf 'Pass --mount, or set the deployment up first; this script bakes the\n' >&2
    printf 'path into the action and cannot discover it later.\n' >&2
    exit 1
fi
mount=$(readlink -f -- "$mount")
if [ ! -x "$bin_dir/onedrive-hydrationctl" ]; then
    printf 'refused: %s/onedrive-hydrationctl is missing or not executable.\n' "$bin_dir" >&2
    printf 'The script would appear in Files and fail only when clicked, which is\n' >&2
    printf 'too late to find out. Install the payload first, or pass --bin-dir.\n' >&2
    exit 1
fi
bin_dir=$(readlink -f -- "$bin_dir")
ctl_path=$bin_dir/onedrive-hydrationctl

shell_sq_escape() {
    awk -v s="$1" 'BEGIN { gsub(/\047/, "\047\\\047\047", s); printf "%s", s }'
}

render_template() {
    _in=$1; _out=$2
    _k1=$3; _v1=$4
    _k2=$5; _v2=$6
    awk -v k1="$_k1" -v v1="$_v1" -v k2="$_k2" -v v2="$_v2" '
        function replace_all(str, key, val,    pos, out) {
            if (key == "") return str
            out = ""
            while ((pos = index(str, key)) > 0) {
                out = out substr(str, 1, pos - 1) val
                str = substr(str, pos + length(key))
            }
            return out str
        }
        {
            line = $0
            line = replace_all(line, k1, v1)
            line = replace_all(line, k2, v2)
            print line
        }
    ' "$_in" > "$_out"
}

script_dir=$data_home/nautilus/scripts
mkdir -p "$script_dir"

mount_sq=$(shell_sq_escape "$mount")
ctl_sq=$(shell_sq_escape "$ctl_path")
for src_dst in "free-up-space.sh.in=Free Up Space" "keep-on-device.sh.in=Keep on Device"; do
    src=${src_dst%%=*}
    dst=$script_dir/${src_dst#*=}
    render_template "$here/$src" "$dst.tmp" "@MOUNT@" "$mount_sq" "@CTL@" "$ctl_sq"
    chmod 755 "$dst.tmp"
    mv -f "$dst.tmp" "$dst"
done

printf 'installed:\n  %s/Free Up Space\n  %s/Keep on Device\n' "$script_dir" "$script_dir"
printf 'sync root: %s\n' "$mount"
printf 'They appear under right-click -> Scripts in GNOME Files. If a window that\n'
printf 'is already open does not show them, close its Files windows (nautilus -q)\n'
printf 'and reopen; whether a running Nautilus rescans the directory was not\n'
printf 'measured here, so this does not claim it does.\n'

# The better surface, where its dependency exists: top-level context-menu
# entries need a MenuProvider extension, which needs nautilus-python — the
# nautilus-dropbox trade. The extension only builds the menu; every click
# runs the same generated wrappers above, so the protocol knowledge stays in
# one place. Detected, not assumed: the probe is the import Nautilus itself
# performs, so a false positive would have to break Nautilus first.
if python3 -c 'import gi
for v in ("4.1", "4.0"):
    try:
        gi.require_version("Nautilus", v)
        break
    except ValueError:
        pass
from gi.repository import Nautilus' 2>/dev/null; then
    ext_dir=$data_home/nautilus-python/extensions
    mkdir -p "$ext_dir"
    python3 - "$here/onedrive-hydration-menu.py.in" \
        "$ext_dir/onedrive-hydration-menu.py.tmp" \
        "$mount" \
        "$script_dir/Free Up Space" \
        "$script_dir/Keep on Device" <<'PYEOF'
import json, sys
src_path, dst_path, mount, free_path, keep_path = sys.argv[1:6]
with open(src_path, "r", encoding="utf-8") as f:
    text = f.read()
text = (
    text.replace('"@MOUNT@"', json.dumps(mount))
    .replace('"@FREE@"', json.dumps(free_path))
    .replace('"@KEEP@"', json.dumps(keep_path))
)
with open(dst_path, "w", encoding="utf-8") as f:
    f.write(text)
PYEOF
    mv -f "$ext_dir/onedrive-hydration-menu.py.tmp" "$ext_dir/onedrive-hydration-menu.py"
    printf '\ninstalled the context-menu extension (nautilus-python found):\n'
    printf '  %s/onedrive-hydration-menu.py\n' "$ext_dir"
    printf 'Both actions appear directly in the right-click menu for selections\n'
    printf 'inside the sync root. Extensions load at startup: quit Files\n'
    printf '(nautilus -q) and reopen for it to take effect.\n'
else
    printf '\nno nautilus-python, so no top-level context-menu entries — only the\n'
    printf 'Scripts submenu above. Install your distribution'"'"'s nautilus-python\n'
    printf '(Arch: nautilus-python, Debian/Ubuntu: python3-nautilus, Fedora:\n'
    printf 'nautilus-python) and re-run this script to add them.\n'
fi

if ! command -v zenity >/dev/null 2>&1 && ! command -v notify-send >/dev/null 2>&1; then
    printf '\nnote: neither zenity nor notify-send is installed, so the scripts have\n'
    printf 'nowhere to show their results — including the daemon reasons when it\n'
    printf 'keeps a file. They still work; the answers go to stderr.\n'
fi

# What GNOME does not get: per-file cloud/on-device emblems. The Dolphin
# side ships them as a compiled KF6 KOverlayIconPlugin, and GNOME Files has
# no equivalent overlay-plugin API to port it to — saying so here beats a
# reader hunting for an installer that does not exist.
printf '\nGNOME Files shows no cloud/on-device emblems: Nautilus has no overlay\n'
printf 'plugin API for the KF6 plugin the Dolphin side ships. The actions above\n'
printf 'work without them.\n'
