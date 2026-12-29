#!/usr/bin/env bash
# Installs the pinned prebuilt cargo-nextest into $CARGO_HOME/bin, and leaves an installed pinned release as it is.
# CI runs this file, and dev/remote-run/setup.sh sends its text to a build host, which has no checkout: keep it in
# one file that needs no login and no tool beyond curl, sha256sum and tar.
set -euo pipefail

VERSION="0.9.150"
arch=$(uname -m)
# Each checksum is the sha256 of the release's .tar.gz asset.
case "$arch" in
  x86_64) checksum=b0959bc64232974224cf9fb22c915845398c0e8668fa7831eb5b43fb1eef781f ;;
  aarch64) checksum=9164568e9840c6509177086828ac7d3178c2d8feb0658b4d2bff62fa620e98c8 ;;
  *)
    printf 'install-cargo-nextest: no release asset for architecture %s\n' "$arch" >&2
    exit 2
    ;;
esac
ASSET="cargo-nextest-${VERSION}-${arch}-unknown-linux-gnu.tar.gz"
URL="https://github.com/nextest-rs/nextest/releases/download/cargo-nextest-${VERSION}/${ASSET}"

DEST="${CARGO_HOME:-$HOME/.cargo}/bin"
mkdir -p "$DEST"
export PATH="$DEST:$PATH"

installed=''
if [[ -x "$DEST/cargo-nextest" ]]; then
  installed=$("$DEST/cargo-nextest" nextest --version)
fi
if [[ "$installed" != "cargo-nextest ${VERSION} "* ]]; then
  archive=$(mktemp)
  trap 'rm -f -- "$archive"' EXIT
  curl --proto '=https' --tlsv1.2 --retry 3 -fsSL "$URL" -o "$archive"
  printf '%s  %s\n' "$checksum" "$archive" | sha256sum --check --status
  tar -xzf "$archive" -C "$DEST"
fi

cargo nextest --version
