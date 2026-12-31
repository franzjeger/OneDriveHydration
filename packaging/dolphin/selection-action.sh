#!/bin/sh
# Dispatch a mixed selection without parsing filenames as shell code.
set -fu
[ "$#" -ge 2 ] || exit 2
here=$(dirname "$(readlink -f "$0")")
verb=$1
shift
case "$verb" in
    keep)
        exec "$here/keep-on-device.sh" "$@"
        ;;
    free)
        has_dir=0
        for path in "$@"; do
            if [ -d "$path" ]; then
                has_dir=1
                break
            fi
        done
        if [ "$has_dir" -eq 1 ]; then
            exec "$here/free-up-space-folder.sh" "$@"
        else
            exec "$here/free-up-space.sh" "$@"
        fi
        ;;
    *)
        exit 2
        ;;
esac
