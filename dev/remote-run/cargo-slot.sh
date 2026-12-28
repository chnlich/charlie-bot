#!/usr/bin/env bash
# Run a Cargo command on the build host through run.sh, from the directory to run in.
#
#   cargo-slot.sh <cargo args...>
#
# In a git checkout whose Cargo workspace is rust/, a call from a directory that has no Cargo.toml in it or above it, up
# to the checkout root, runs in rust/ and says so on stderr. A call that names --manifest-path keeps its directory.
set -euo pipefail

SCRIPT_DIR=$(cd -- "$(dirname -- "$0")" && pwd -P)

# True when the call must move to <checkout root>/rust, which it leaves in workspace.
needs_workspace_dir() {
  local arg root dir
  for arg in "$@"; do
    [[ "$arg" != --manifest-path && "$arg" != --manifest-path=* ]] || return 1
  done
  root=$(git rev-parse --show-toplevel 2>/dev/null) || return 1
  root=$(cd -- "$root" && pwd -P)
  workspace=$root/rust
  [[ -f "$workspace/Cargo.toml" ]] || return 1
  dir=$(pwd -P)
  while [[ "$dir" == "$root" || "$dir" == "$root/"* ]]; do
    [[ ! -f "$dir/Cargo.toml" ]] || return 1
    dir=${dir%/*}
  done
}

if needs_workspace_dir "$@"; then
  printf 'cargo-slot: no Cargo.toml here; running cargo in %s\n' "$workspace" >&2
  cd -- "$workspace"
fi
exec "$SCRIPT_DIR/run.sh" cargo "$@"
