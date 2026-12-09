#!/usr/bin/env bash
# Pre-seed cargo-packager's cached AppRun with mode 0755.
#
# cargo-packager 0.11.8 writes the downloaded AppRun with mode 0764. Its build
# script copies the file into the AppDir with `cp`, and the process umask
# (0022 on CI) turns that into 0744, which appimagetool rejects because group
# and other users cannot execute it. cargo-packager skips the download when the
# cached file already exists, so seeding a 0755 copy works around the bug.
# Remove once a release includes
# https://github.com/crabnebula-dev/cargo-packager/issues/492.
set -euo pipefail

if [[ "$(uname -s)" != Linux ]]; then
  exit 0
fi

case "$(uname -m)" in
  x86_64 | aarch64) arch="$(uname -m)" ;;
  i686 | i386) arch=i686 ;;
  armv7l | armhf) arch=armhf ;;
  *)
    echo "fix-apprun-permissions: unsupported architecture: $(uname -m)" >&2
    exit 1
    ;;
esac

cache_dir="${XDG_CACHE_HOME:-$HOME/.cache}/.cargo-packager/AppImage"
apprun="$cache_dir/AppRun-$arch"

mkdir -p "$cache_dir"
tmp="$(mktemp "$cache_dir/AppRun-$arch.XXXXXX")"
trap 'rm -f "$tmp"' EXIT
curl --fail --silent --show-error --location \
  --output "$tmp" \
  "https://github.com/tauri-apps/binary-releases/releases/download/apprun-old/AppRun-$arch"
chmod 0755 "$tmp"
mv -f "$tmp" "$apprun"
trap - EXIT
