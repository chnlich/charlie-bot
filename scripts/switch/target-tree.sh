#!/usr/bin/env bash
# Run the target commit's complete scripts tree in the switch's transient unit, beside the files outside scripts/ that
# the tree reads at run time.
set -euo pipefail

# The files outside scripts/ that the exported scripts read at run time, each at its path in the target commit. The page
# capture (scripts/live-shot.mjs) imports the request guard, the page facts and the input profile from dev/improve, it
# and the chat check (scripts/switch/chat-check.mjs) import the Chrome driver from there, and the input profile imports
# the window-size list. A commit that predates a file has no script that reads it, so the export
# takes each path only when it holds it.
TARGET_TREE_FILES=(
  dev/improve/chrome-pipe.mjs
  dev/improve/live-read-guard.mjs
  dev/improve/live-page-facts.mjs
  dev/improve/ux-input-profile.mjs
  dev/window-sizes.json
)

# export_target_tree REPO TARGET TREE: unpacks the scripts tree of TARGET, and each of TARGET_TREE_FILES that TARGET
# holds, into TREE.
export_target_tree() {
  local repo=$1 target=$2 tree=$3 file
  local paths=(scripts)
  git -C "$repo" cat-file -e "$target^{commit}"
  for file in "${TARGET_TREE_FILES[@]}"; do
    if git -C "$repo" cat-file -e "$target:$file" 2> /dev/null; then
      paths+=("$file")
    fi
  done
  git -C "$repo" archive --format=tar "$target" "${paths[@]}" | tar -x -C "$tree"
}

repo=$1
target=$2
log=$3
shift 3
# In memory, like every temporary file of a switch: a switch writes nothing to the on-disk temporary directory.
tree=$(mktemp -d /dev/shm/charliebot-switch.XXXXXXXXXX)
# Older target scripts derive the checkout from the logical parent of their scripts directory. The ignored link keeps
# that parent at the runtime checkout while every sibling script comes from the target archive.
link="$repo/.charliebot-switch-${tree##*/}.log"
trap 'rm -rf "$tree"' EXIT

git -C "$repo" fetch --quiet origin
export_target_tree "$repo" "$target" "$tree"
git -C "$repo" check-ignore -q --no-index "$link" || {
  echo "switch: $link is not ignored by the runtime checkout" >&2
  exit 1
}
ln -s "$tree/scripts" "$link"
trap 'rm -f "$link"; rm -rf "$tree"' EXIT

# The state database decides what the files hold once its user_version is 2 or more, and only a target whose own
# switch-server.sh has the state-copy step can write the copies it owes. The serving release's `charliebot` answers
# `switch-helper state-decides` for the profile home; `database` with a target that lacks the step refuses the
# switch here, before anything stops. `files`, and every other answer — a binary that lacks the verb included —
# allows the target as before.
profile_home="${CHARLIEBOT_HOME:-$HOME/.charliebot}"
releases_dir="${CHARLIEBOT_RELEASES_DIR:-$HOME/tools/charliebot-releases}"
decision=""
decider="$releases_dir/current/charliebot"
if [ -x "$decider" ]; then
  decision="$("$decider" switch-helper state-decides "$profile_home" 2> /dev/null || true)"
fi
if [ "$decision" = database ] && ! grep -q 'owed_state_copies' "$tree/scripts/switch-server.sh"; then
  echo "switch: $target's switch-server.sh has no state-copy step, and the state database decides for $profile_home;" \
    "switch first to a release that has the step and in which the files decide, then to $target" >&2
  exit 1
fi

CHARLIEBOT_REPO_ROOT="$repo" bash "$link/switch-server.sh" "$@" --detached "$log"
