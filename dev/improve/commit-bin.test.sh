#!/usr/bin/env bash
# Tests of the install of a commit's tool bin (dev/improve/commit-bin.sh) in real git repositories: a launcher repository
# holds one commit, the runner's checkout is a clone of it, and each case installs into a bin under a temporary
# directory. A part that must stay is checked by its inode and by a marker file, so a removed and rebuilt tree fails.
#
#   dev/improve/commit-bin.test.sh
set -euo pipefail

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
TMP_ROOT=$(mktemp -d)
trap 'rm -rf -- "$TMP_ROOT"' EXIT
export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1
export GIT_AUTHOR_NAME=test GIT_AUTHOR_EMAIL=test@example.invalid
export GIT_COMMITTER_NAME=test GIT_COMMITTER_EMAIL=test@example.invalid

# The runner's fail(): the module calls it on a refusal. A refusal inside a case ends that case's subshell.
fail() {
  local code=$1
  shift
  printf 'commit-bin test: %s\n' "$*" >&2
  exit "$code"
}

die() {
  printf 'commit-bin test: %s\n' "$*" >&2
  exit 1
}

RUNNER_ROOT=$TMP_ROOT/runner
export RUNNER_ROOT
# shellcheck source=dev/improve/commit-bin.sh
source "$SCRIPT_DIR/commit-bin.sh"

# A launcher repository with one commit: the three files of the bin's single-file parts, the dev/ and scripts/release/
# trees, and skills/.
LAUNCHER=$TMP_ROOT/launcher
git init -q --initial-branch=main "$LAUNCHER"
mkdir -p "$LAUNCHER/dev/improve" "$LAUNCHER/scripts/release" "$LAUNCHER/skills"
printf 'gh shim\n' >"$LAUNCHER/dev/improve/gh-shim.sh"
printf 'scanner\n' >"$LAUNCHER/dev/check-skills-host-leak.sh"
printf 'patterns\n' >"$LAUNCHER/dev/leak-patterns.sh"
printf 'trial\n' >"$LAUNCHER/scripts/release/trial.sh"
printf 'rule\n' >"$LAUNCHER/skills/rule.md"
git -C "$LAUNCHER" add -A
git -C "$LAUNCHER" commit -q -m "commit under test"
COMMIT=$(git -C "$LAUNCHER" rev-parse HEAD)

# The runner's checkout holds the commit's objects, so the install reads them without a fetch.
mkdir -p "$RUNNER_ROOT"
git clone -q -- "$LAUNCHER" "$RUNNER_ROOT/charlie-bot"
ORIGIN=$LAUNCHER
# An origin that cannot be fetched from: a run that fetches fails on it.
UNREACHABLE_ORIGIN=$TMP_ROOT/no-such-origin

inode_of() {
  stat -c %i -- "$1"
}

expect_inode() {  # <path> <inode before the install>
  local now
  now=$(inode_of "$1")
  [[ $now == "$2" ]] || die "$1 was replaced: inode $2 became $now"
}

expect_content() {  # <path> <content>
  [[ -f $1 && $(cat -- "$1") == "$2" ]] || die "$1 does not hold the expected content: $2"
}

# Runs the install in a subshell, so a refusal by the module is named here with its exit status.
install_case() {  # <bin> <origin>
  local status=0
  ( install_commit_bin "$COMMIT" "$1" "$2" ) || status=$?
  (( status == 0 )) || die "the install into $1 refused with exit $status"
}

# Case 1: a bin installed before kit/scripts/release joined the install check. It holds the gh shim, the leak files, kit/dev
# and skills, and no kit/scripts/release. A live round may run from it, so the install adds kit/scripts/release and leaves
# every other part as it is.
missing_release_bin=$TMP_ROOT/missing-release/bin
mkdir -p "$missing_release_bin/kit/dev/improve" "$missing_release_bin/skills"
printf 'old gh\n' >"$missing_release_bin/gh"
printf 'old scanner\n' >"$missing_release_bin/check-skills-host-leak.sh"
printf 'old patterns\n' >"$missing_release_bin/leak-patterns.sh"
printf 'kit dev marker\n' >"$missing_release_bin/kit/dev/improve/marker.txt"
printf 'skills marker\n' >"$missing_release_bin/skills/marker.txt"
kit_dev_inode=$(inode_of "$missing_release_bin/kit/dev")
skills_inode=$(inode_of "$missing_release_bin/skills")
gh_inode=$(inode_of "$missing_release_bin/gh")
scanner_inode=$(inode_of "$missing_release_bin/check-skills-host-leak.sh")
patterns_inode=$(inode_of "$missing_release_bin/leak-patterns.sh")

install_case "$missing_release_bin" "$ORIGIN"

expect_inode "$missing_release_bin/kit/dev" "$kit_dev_inode"
expect_inode "$missing_release_bin/skills" "$skills_inode"
expect_content "$missing_release_bin/kit/dev/improve/marker.txt" 'kit dev marker'
expect_content "$missing_release_bin/skills/marker.txt" 'skills marker'
expect_inode "$missing_release_bin/gh" "$gh_inode"
expect_inode "$missing_release_bin/check-skills-host-leak.sh" "$scanner_inode"
expect_inode "$missing_release_bin/leak-patterns.sh" "$patterns_inode"
expect_content "$missing_release_bin/gh" 'old gh'
expect_content "$missing_release_bin/kit/scripts/release/trial.sh" 'trial'
echo 'ok: a bin missing kit/scripts/release gains it, and its kit/dev, skills and file parts stay'

# Case 2: a fresh bin. Every part is installed, and the gh shim is executable. ensure_cli makes the bin's directory before
# the install, so the case does the same.
fresh_bin=$TMP_ROOT/fresh/bin
mkdir -p -- "$fresh_bin"
install_case "$fresh_bin" "$ORIGIN"

[[ -x $fresh_bin/gh ]] || die "the gh shim is not executable: $fresh_bin/gh"
expect_content "$fresh_bin/gh" 'gh shim'
expect_content "$fresh_bin/check-skills-host-leak.sh" 'scanner'
expect_content "$fresh_bin/leak-patterns.sh" 'patterns'
expect_content "$fresh_bin/kit/dev/improve/gh-shim.sh" 'gh shim'
expect_content "$fresh_bin/kit/scripts/release/trial.sh" 'trial'
expect_content "$fresh_bin/skills/rule.md" 'rule'
echo 'ok: a fresh bin receives every part'

# Case 3: the complete bin of case 2, with an origin that cannot be fetched from. The install needs no fetch, so it
# succeeds, and every part keeps its inode.
complete_kit_dev_inode=$(inode_of "$fresh_bin/kit/dev")
complete_release_inode=$(inode_of "$fresh_bin/kit/scripts/release")
complete_skills_inode=$(inode_of "$fresh_bin/skills")
complete_gh_inode=$(inode_of "$fresh_bin/gh")
install_case "$fresh_bin" "$UNREACHABLE_ORIGIN"

expect_inode "$fresh_bin/kit/dev" "$complete_kit_dev_inode"
expect_inode "$fresh_bin/kit/scripts/release" "$complete_release_inode"
expect_inode "$fresh_bin/skills" "$complete_skills_inode"
expect_inode "$fresh_bin/gh" "$complete_gh_inode"
echo 'ok: a complete bin runs no fetch and keeps every part'
