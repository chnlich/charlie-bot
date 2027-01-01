#!/usr/bin/env bash
# Keeps the sherpa-onnx native libraries available to Cargo outside the target directory.
#
# sherpa-onnx-sys's build script unpacks its prebuilt static libraries into <target dir>/sherpa-onnx-prebuilt.
# rust-cache keeps only a profile's build/, .fingerprint/ and deps/ of the target directory, so a cache hit restores
# the build script's done record without the libraries, and linking a binary that uses the voice crate fails. The
# build script reads SHERPA_ONNX_LIB_DIR first and uses that directory as is; the cargo-cache action caches this
# script's directory by itself, so the libraries survive every cargo cache state.
#
#   sherpa-onnx.sh select   print `key=` and `dir=` lines for $GITHUB_OUTPUT: the cache key and directory
#   sherpa-onnx.sh fill     make <dir>/lib hold the libraries, then export SHERPA_ONNX_LIB_DIR into $GITHUB_ENV
#
# Run from the repository root: the sherpa-onnx-sys version comes from rust/Cargo.lock (SHERPA_CARGO_LOCK
# overrides the path). The archive is the sherpa-onnx release asset of that version for this machine's OS and
# architecture, checked against the sha256 recorded below. A run downloads it only when the cache lacks a complete
# lib directory, and tries a failed download again; the archive itself stays out of the cache, whose whole content
# compresses to less than the archive does. A version or architecture without a recorded checksum stops the step:
# fetch the asset once, check it, and add its sha256.
set -euo pipefail

# The static libraries sherpa-onnx-sys 2.0.4's build script links (SHERPA_ONNX_STATIC_LIBS in its build.rs). A lib
# directory counts as complete only when it holds each of them.
readonly -a SHERPA_LIBS=(
  sherpa-onnx-c-api
  sherpa-onnx-core
  kaldi-hmm-gmm-core
  kaldi-native-io-core
  kaldi-decoder-core
  sherpa-onnx-kaldifst-core
  sherpa-onnx-fstfar
  sherpa-onnx-fstlookahead
  sherpa-onnx-fstngram
  sherpa-onnx-fst
  kaldi-native-fbank-core
  kissfft-float
  onnxruntime
  ssentencepiece_core
  utf8proc
)

die() {
  printf 'sherpa-onnx.sh: %s\n' "$*" >&2
  exit 1
}

# spec: sets SPEC_STEM, SPEC_URL, SPEC_SHA256 and SPEC_DIR for this machine and the locked crate version.
spec() {
  local lock=${1:-rust/Cargo.lock}
  SPEC_VERSION=$(awk '
    /^name = "sherpa-onnx-sys"$/ { found = 1; next }
    found && /^version = "/ { gsub(/"/, "", $3); print $3; exit }
  ' "$lock") || die "cannot read $lock"
  [ -n "$SPEC_VERSION" ] || die "no sherpa-onnx-sys version in $lock"
  [ "$(uname -s)" = Linux ] || die "the recorded archives are linux only; $(uname -s) has none"
  case "$(uname -m)" in
    x86_64) SPEC_ARCH=linux-x64 ;;
    aarch64 | arm64) SPEC_ARCH=linux-aarch64 ;;
    *) die "no recorded sherpa-onnx archive for $(uname -m)" ;;
  esac
  SPEC_STEM="sherpa-onnx-v${SPEC_VERSION}-${SPEC_ARCH}-static-lib"
  SPEC_URL="https://github.com/k2-fsa/sherpa-onnx/releases/download/v${SPEC_VERSION}/${SPEC_STEM}.tar.bz2"
  # Each checksum is the sha256 of the release asset.
  case "$SPEC_STEM" in
    sherpa-onnx-v2.0.4-linux-x64-static-lib)
      SPEC_SHA256=26b2dcc7d07885bf3d0662c656bd6f8bdd24f83dad024fead68b1571aba052ed
      ;;
    sherpa-onnx-v2.0.4-linux-aarch64-static-lib)
      SPEC_SHA256=c0bf26fb6bee71201992fed8b331d5788041f95c5a38697f10d4926787502916
      ;;
    *)
      die "no recorded sha256 for $SPEC_STEM ($SPEC_URL): download the asset, check it, and add its sha256"
      ;;
  esac
  SPEC_DIR="${SHERPA_ONNX_CACHE_DIR:-$HOME/.cache/charliebot/sherpa-onnx}"
}

lib_complete() {
  local lib=$1 name
  for name in "${SHERPA_LIBS[@]}"; do
    [ -f "$lib/lib${name}.a" ] || return 1
  done
}

select_mode() {
  spec "${SHERPA_CARGO_LOCK:-}"
  printf 'key=%s\n' "$SPEC_STEM"
  printf 'dir=%s\n' "$SPEC_DIR"
}

fill() {
  spec "${SHERPA_CARGO_LOCK:-}"
  local lib="$SPEC_DIR/lib" archive="$SPEC_DIR/${SPEC_STEM}.tar.bz2" extract="$SPEC_DIR/.extracting"
  if ! lib_complete "$lib"; then
    mkdir -p "$SPEC_DIR"
    local ok=0 attempt
    for attempt in 1 2 3; do
      echo "sherpa-onnx.sh: downloading $SPEC_URL (attempt $attempt of 3)" >&2
      if curl --proto '=https' --tlsv1.2 --retry 3 -fsSL --connect-timeout 30 --max-time 600 \
          --output "$archive.download" "$SPEC_URL" \
        && printf '%s  %s\n' "$SPEC_SHA256" "$archive.download" | sha256sum --check --status; then
        mv "$archive.download" "$archive"
        ok=1
        break
      fi
      rm -f "$archive.download"
    done
    [ "$ok" -eq 1 ] || die "could not download a verified $SPEC_STEM archive"
    rm -rf "$lib" "$extract"
    mkdir -p "$extract"
    tar -xjf "$archive" -C "$extract"
    mv "$extract/$SPEC_STEM/lib" "$lib"
    rm -rf "$extract" "$archive"
    lib_complete "$lib" || die "the verified $SPEC_STEM archive lacks a library sherpa-onnx-sys links"
  fi
  printf 'SHERPA_ONNX_LIB_DIR=%s\n' "$lib" >> "${GITHUB_ENV:-/dev/null}"
  echo "sherpa-onnx.sh: SHERPA_ONNX_LIB_DIR=$lib"
}

case "${1:-}" in
  select) select_mode ;;
  fill) fill ;;
  *)
    printf 'usage: %s select|fill\n' "$0" >&2
    exit 2
    ;;
esac
