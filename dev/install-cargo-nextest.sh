#!/usr/bin/env bash
# Installs the pinned prebuilt cargo-nextest into $CARGO_HOME/bin, and leaves an installed pinned release as it is.
# The download first tries the public release address; when it fails and GH_TOKEN is set, the script downloads the
# same asset through the GitHub API, and the token goes to api.github.com only. CI runs this file, and
# dev/remote-run/setup.sh sends its text to a build host, which has no checkout and no token: keep it in one file
# that needs no login and no tool beyond curl, sha256sum and tar.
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
API="https://api.github.com/repos/nextest-rs/nextest"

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
  status=0
  curl --proto '=https' --tlsv1.2 --retry 3 -fsSL "$URL" -o "$archive" || status=$?
  if (( status != 0 )); then
    if [[ -z ${GH_TOKEN:-} ]]; then
      exit "$status"
    fi
    printf 'install-cargo-nextest: the public release download failed; trying the GitHub API\n' >&2
    # The token travels in a curl config read from stdin, so no command line shows it, and the asset request
    # follows no redirect while the header is attached, so the API's redirect target gets no token.
    api_curl() {
      printf 'header = "Authorization: Bearer %s"\n' "$GH_TOKEN" |
        curl --proto '=https' --tlsv1.2 --retry 3 -K - "$@"
    }
    release=$(api_curl -fsS -H 'Accept: application/vnd.github+json' \
      "$API/releases/tags/cargo-nextest-${VERSION}")
    # The asset's url field holds its id and precedes its name in the release JSON, with no object between.
    asset_pattern="\"url\": *\"${API}/releases/assets/([0-9]+)\"[^{}]*\"name\": *\"${ASSET//./\\.}\""
    if [[ ! $release =~ $asset_pattern ]]; then
      printf 'install-cargo-nextest: the GitHub API release has no asset %s\n' "$ASSET" >&2
      exit 1
    fi
    asset_id=${BASH_REMATCH[1]}
    # The asset endpoint answers the archive or a redirect to its signed address; a redirect target needs no token.
    location=$(api_curl -fsS -o "$archive" -w '%{redirect_url}' \
      -H 'Accept: application/octet-stream' "$API/releases/assets/$asset_id")
    if [[ -n $location ]]; then
      curl --proto '=https' --tlsv1.2 --retry 3 -fsSL "$location" -o "$archive"
    fi
  fi
  printf '%s  %s\n' "$checksum" "$archive" | sha256sum --check --status
  tar -xzf "$archive" -C "$DEST"
fi

cargo nextest --version
