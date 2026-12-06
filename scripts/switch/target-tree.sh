#!/usr/bin/env bash
# Run the target commit's complete scripts tree in the switch's transient unit.
set -euo pipefail

repo=$1
target=$2
log=$3
shift 3
tree=$(mktemp -d "${TMPDIR:-/tmp}/charliebot-switch.XXXXXXXXXX")
# Older target scripts derive the checkout from the logical parent of their scripts directory. The ignored link keeps
# that parent at the runtime checkout while every sibling script comes from the target archive.
link="$repo/.charliebot-switch-${tree##*/}.log"
trap 'rm -rf "$tree"' EXIT

git -C "$repo" fetch --quiet origin
git -C "$repo" cat-file -e "$target^{commit}"
git -C "$repo" archive --format=tar "$target" scripts | tar -x -C "$tree"
git -C "$repo" check-ignore -q --no-index "$link" || {
  echo "switch: $link is not ignored by the runtime checkout" >&2
  exit 1
}
ln -s "$tree/scripts" "$link"
trap 'rm -f "$link"; rm -rf "$tree"' EXIT
CHARLIEBOT_REPO_ROOT="$repo" bash "$link/switch-server.sh" "$@" --detached "$log"
