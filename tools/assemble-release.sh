#!/bin/sh
# Assemble the complete relocatable /usr/local-shaped product payload.
set -eu

if [ "$#" -ne 3 ]; then
    printf 'usage: %s <product-root> <hydration-api-root> <output.tar.gz>\n' "$0" >&2
    exit 2
fi

product=$(cd "$1" && pwd)
framework=$(cd "$2" && pwd)
output=$3
case "$output" in
    /*) ;;
    *) output=$(pwd)/$output ;;
esac

if [ -n "${CARGO_BUILD_TARGET:-}" ]; then
    product_bin_dir="$product/target/$CARGO_BUILD_TARGET/release"
    framework_bin_dir="$framework/target/$CARGO_BUILD_TARGET/release"
else
    product_bin_dir="$product/target/release"
    framework_bin_dir="$framework/target/release"
fi

stage=$(mktemp -d "${TMPDIR:-/tmp}/onedrive-hydration-release.XXXXXX")
trap 'rm -rf -- "$stage"' EXIT HUP INT TERM
payload=$stage/payload

install -d -m 0755 \
    "$payload/bin" \
    "$payload/share/doc/onedrive-hydration" \
    "$payload/share/onedrive-hydration"

for binary in \
    onedrive-hydration-daemon \
    onedrive-hydrationctl \
    onedrive-hydration-dbus \
    onedrive-hydration-tray \
    onedrive-hydration-install
do
    install -m 0755 "$product_bin_dir/$binary" "$payload/bin/$binary"
done
# The validated installer expects every unit payload in the configured
# --bin-dir. Keep the privileged helper beside the product binaries rather
# than inventing a libexec path the installer cannot use.
install -m 0755 "$framework_bin_dir/hydrationd" "$payload/bin/hydrationd"

install -m 0644 \
    "$product/README.md" \
    "$product/LICENSE-APACHE" \
    "$product/LICENSE-MIT" \
    "$payload/share/doc/onedrive-hydration/"
cp -a "$product/docs" "$payload/share/doc/onedrive-hydration/"
cp -a "$product/packaging" "$payload/share/onedrive-hydration/"
# Exclude test suites and stray local build directories from the release tarball.
rm -rf -- \
    "$payload/share/onedrive-hydration/packaging/plasmoid/tests" \
    "$payload/share/onedrive-hydration/packaging/dolphin/overlay/tests" \
    "$payload/share/onedrive-hydration/packaging/dolphin/overlay/build"
chmod -R u=rwX,go=rX,go-w "$payload/share"

revision=$("$product/tools/hydration-api-rev.sh" "$product/Cargo.lock")
printf '%s\n' "$revision" > "$payload/share/doc/onedrive-hydration/HYDRATION_API_REVISION"
chmod 0644 "$payload/share/doc/onedrive-hydration/HYDRATION_API_REVISION"
(
    cd "$payload"
    find . -type f ! -path ./share/doc/onedrive-hydration/MANIFEST.sha256 -print0 \
        | LC_ALL=C sort -z \
        | xargs -0 sha256sum > share/doc/onedrive-hydration/MANIFEST.sha256
    chmod 0644 share/doc/onedrive-hydration/MANIFEST.sha256
)

epoch=${SOURCE_DATE_EPOCH:-0}
mkdir -p "$(dirname "$output")"
tar \
    --sort=name \
    --mtime="@$epoch" \
    --owner=0 --group=0 --numeric-owner \
    -cf - -C "$payload" . \
    | gzip -n > "$output"
(
    cd "$(dirname "$output")"
    sha256sum "$(basename "$output")"
) > "$output.sha256"
