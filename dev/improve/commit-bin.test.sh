#!/usr/bin/env bash
# Tests of the install of a commit's tool bin (dev/improve/commit-bin.sh) in real git repositories: a launcher repository
# holds one commit, the runner's checkout is a clone of it, and each case installs into a bin under a temporary
# directory. A part that must stay is checked by its inode and by a marker file, so a removed and rebuilt tree fails.
# The last cases check that the kit an install exports holds each file its scripts source (dev/improve/kit-closure.sh)
# and each file its JavaScript imports by a relative path.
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
# shellcheck source=dev/improve/kit-closure.sh
source "$SCRIPT_DIR/kit-closure.sh"

# A launcher repository with one commit: the three files of the bin's single-file parts, each part of the kit, and
# skills/.
LAUNCHER=$TMP_ROOT/launcher
git init -q --initial-branch=main "$LAUNCHER"
mkdir -p "$LAUNCHER/dev/improve" "$LAUNCHER/scripts/release" "$LAUNCHER/web/tests/lib" "$LAUNCHER/skills"
printf 'gh shim\n' >"$LAUNCHER/dev/improve/gh-shim.sh"
printf 'scanner\n' >"$LAUNCHER/dev/check-skills-host-leak.sh"
printf 'patterns\n' >"$LAUNCHER/dev/leak-patterns.sh"
printf 'home paths\n' >"$LAUNCHER/scripts/home-paths.sh"
printf 'trial\n' >"$LAUNCHER/scripts/release/trial.sh"
printf 'login cookie\n' >"$LAUNCHER/scripts/login_cookie.js"
for name in lib/browser_driver.js lib/static_sources.js lib/talk_voice.js for_you_rule.json; do
  printf '%s\n' "$name" >"$LAUNCHER/web/tests/$name"
done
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
# and skills, and no kit/scripts/release or kit/scripts/home-paths.sh. A live round may run from it, so the install adds
# those two and leaves every other part as it is.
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
expect_content "$missing_release_bin/kit/scripts/home-paths.sh" 'home paths'
echo 'ok: a bin missing kit/scripts/release gains it and scripts/home-paths.sh, and its other parts stay'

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
expect_content "$fresh_bin/kit/scripts/home-paths.sh" 'home paths'
expect_content "$fresh_bin/kit/scripts/login_cookie.js" 'login cookie'
for name in lib/browser_driver.js lib/static_sources.js lib/talk_voice.js for_you_rule.json; do
  expect_content "$fresh_bin/kit/web/tests/$name" "$name"
done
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

# Case 4: the complete bin of case 3 without scripts/home-paths.sh, as a bin installed before the export held it.
# The install adds the file and keeps the release tree that the file's directory belongs to.
rm -- "$fresh_bin/kit/scripts/home-paths.sh"
install_case "$fresh_bin" "$ORIGIN"
expect_inode "$fresh_bin/kit/scripts/release" "$complete_release_inode"
expect_content "$fresh_bin/kit/scripts/home-paths.sh" 'home paths'
echo 'ok: a bin lacking only scripts/home-paths.sh gains it'

# The same for a bin installed before the export held scripts/login_cookie.js.
rm -- "$fresh_bin/kit/scripts/login_cookie.js"
install_case "$fresh_bin" "$ORIGIN"
expect_inode "$fresh_bin/kit/scripts/release" "$complete_release_inode"
expect_content "$fresh_bin/kit/scripts/login_cookie.js" 'login cookie'
echo 'ok: a bin lacking only scripts/login_cookie.js gains it'

# Case 5: the kit of the present commit, exported into an empty bin, holds each file that its scripts source.
# The test runs from a checkout of that commit, so a script that sources a file the export lacks fails here.
present_repo=$(git -C "$SCRIPT_DIR" rev-parse --show-toplevel)
present_commit=$(git -C "$present_repo" rev-parse HEAD)
present_runner=$TMP_ROOT/present-runner
mkdir -p -- "$present_runner"
git clone -q -- "$present_repo" "$present_runner/charlie-bot"
present_bin=$TMP_ROOT/present/bin
mkdir -p -- "$present_bin"
( RUNNER_ROOT=$present_runner; install_commit_bin "$present_commit" "$present_bin" "$present_repo" ) \
  || die "the install of commit $present_commit into $present_bin refused"
present_missing=$(kit_missing_sources "$present_bin/kit" "$present_repo") \
  || die "the kit of commit $present_commit sources files that it does not hold:"$'\n'"$present_missing"
echo 'ok: the kit of the present commit holds each file that its scripts source'

# The same kit holds each file that its JavaScript imports or requires by a quoted relative path.
js_missing=
while IFS=: read -r script line specifier; do
  specifier=${specifier#*[\'\"]}
  target=$(dirname -- "$script")/${specifier%[\'\"]}
  [[ -f $target || -f $target.js ]] || js_missing+="${script#"$present_bin/kit/"}:$line: $specifier"$'\n'
done < <(grep -rnoE --include='*.js' --include='*.mjs' --include='*.cjs' \
  "(^import |^(import|export) .* from |^\} from |require\(|import\()[[:space:]]*['\"]\.\.?/[^'\"]*['\"]" "$present_bin/kit")
[[ -z $js_missing ]] \
  || die "the kit of commit $present_commit imports files that it does not hold:"$'\n'"$js_missing"
echo 'ok: the kit of the present commit holds each file that its JavaScript imports'

# Case 6: scripts/home-paths.sh sources from the exported kit with no checkout around it: a directory outside every git
# tree, and a bare environment.
outside_git=$TMP_ROOT/outside-git
mkdir -p -- "$outside_git/home"
(
  cd -- "$outside_git"
  env -i HOME="$outside_git/home" PATH="$PATH" bash -c '. "$1" && [[ -n ${CHARLIEBOT_PROFILE_HOME-} ]]' _ \
    "$present_bin/kit/scripts/home-paths.sh"
) || die "scripts/home-paths.sh does not source from the exported kit"
echo 'ok: scripts/home-paths.sh sources from the exported kit with no checkout around it'

# Case 7: a fixture kit whose script sources a file outside the export, and a file the export lacks. The check
# names both lines by script and line number. Its source of a run-time argument (line 6) is not followed, so it is
# not named.
closure_fixture=$TMP_ROOT/closure
mkdir -p -- "$closure_fixture/kit/scripts/release" "$closure_fixture/outside"
printf 'helper\n' >"$closure_fixture/outside/helper.sh"
printf 'present\n' >"$closure_fixture/kit/scripts/release/present.sh"
cat >"$closure_fixture/kit/scripts/release/escape.sh" <<'EOF'
#!/usr/bin/env bash
SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)
source "$SCRIPT_DIR/present.sh"
source "$SCRIPT_DIR/../../../outside/helper.sh"
source "$SCRIPT_DIR/absent.sh"
source "$1"
EOF
closure_status=0
closure_report=$(kit_missing_sources "$closure_fixture/kit" "$closure_fixture") || closure_status=$?
(( closure_status == 1 )) || die "the check on the fixture exits $closure_status, not 1"
[[ $(wc -l <<<"$closure_report") -eq 2 ]] || die "the check names other than the two failing sources: $closure_report"
[[ $closure_report == *'scripts/release/escape.sh:4: '* ]] \
  || die "the check misses the source that leaves the export: $closure_report"
[[ $closure_report == *'scripts/release/escape.sh:5: '* ]] \
  || die "the check misses the source of an absent file: $closure_report"
echo 'ok: the check names a source that leaves the export and a source of an absent file, by script and line'
