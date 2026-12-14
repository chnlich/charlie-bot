#!/usr/bin/env bash
# Builds one serve side's server binary from a commit of the round clone, and records the commit beside the binary.
#
#   dev/improve/side-build.sh build <commit> <dir>
#
# The clone is $HOME/improve/$IMPROVE_DIRECTION/charlie-bot, the clone that round-cargo.sh builds in. It must be checked
# out at <commit> with no tracked changes, and the script refuses before cargo runs otherwise. The build goes through
# round-cargo.sh, into the direction's pinned target directory. The script copies charliebot-server, charliebot and
# mock-home into <dir>, the mock-home that a trial of a seed with a usage ledger runs, and writes
# <dir>/charliebot-server.source-commit, the record that dev/improve/side-binary.sh reads. <dir>
# must not hold a charliebot-server already: each build takes a directory of its own, so no earlier side's binary
# changes under its record. The copy starts only when the filesystem of <dir> has TARGET_FREE_FLOOR_MIB free
# (scripts/release/free-floor.sh); below it the script exits 74 and copies nothing.
set -euo pipefail

readonly SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
source "$SCRIPT_DIR/side-binary.sh"
source "$SCRIPT_DIR/target-cache.sh"
source "$SCRIPT_DIR/../../scripts/release/free-floor.sh"

fail() {
  printf 'side-build: %s\n' "$*" >&2
  exit 1
}

if (( $# != 3 )) || [[ $1 != build ]]; then
  printf 'usage: side-build.sh build <commit> <dir>\n' >&2
  exit 2
fi
commit=$2
dir=$3
[[ $commit =~ ^[0-9a-f]{40}$ ]] || fail "the commit is a full lowercase sha: $commit"
: "${IMPROVE_DIRECTION:?side-build: the round runner exports IMPROVE_DIRECTION}"

clone="$HOME/improve/$IMPROVE_DIRECTION/charlie-bot"
head=$(git -C "$clone" rev-parse HEAD) || fail "cannot read the round clone $clone"
[[ $head == "$commit" ]] || fail "the round clone is at $head, not $commit: check $commit out there first"
changes=$(git -C "$clone" status --porcelain --untracked-files=no) || fail "cannot read the status of $clone"
[[ -z $changes ]] || fail "the round clone has tracked changes, so its build would not be $commit: $changes"
[[ ! -e $dir/charliebot-server ]] || fail "$dir/charliebot-server exists: build into a directory of its own"

# round-cargo.sh builds into this target directory; the copies below read from it.
target="$HOME/.cache/improve-target/$IMPROVE_DIRECTION"
( cd "$clone/rust" && "$SCRIPT_DIR/round-cargo.sh" build --locked --release \
  -p charliebot-server -p charliebot-cli -p charliebot-mock-home ) \
  || fail "the build failed at $commit"
mkdir -p -- "$dir"
free_floor_check "$TARGET_FREE_FLOOR_MIB" "$dir" "the build copy"
cp -- "$target/release/charliebot-server" "$target/release/charliebot" "$target/release/mock-home" "$dir/"
side_binary_record_write "$dir/charliebot-server" "$commit"
printf 'side-build: built %s into %s\n' "$commit" "$dir"
