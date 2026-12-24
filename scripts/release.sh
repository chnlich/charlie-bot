#!/usr/bin/env bash
# Install the server and CLI binaries that CI built for one commit on main.
#
#   scripts/release.sh <full main commit>
#
# The host release lock: one lock file per host, outside the repository, named once by scripts/release/lock.sh. This
# script takes it before its first stage and holds it to its exit, so two releases of one host run one at a time. A
# caller that finds the lock held exits 2 at once and prints the holder's record — script, commit, pid and start
# time — read from beside the lock; a holder that died left the lock free, because the lock is `flock` on an open
# descriptor. The switch this release hands over to takes the lock in its turn.
#
# Exit codes:
#   2  the preflight refused and wrote nothing: the argument is not a full 40-character sha on origin/main, the
#      release directory already exists as a whole release (a directory the prune reduced to its text files is
#      replaced instead), the user manager does not answer, gh is not authenticated for this repository,
#      gh fails while it reads the CI runs or the check runs, the commit's ci.yml run (push or manual) concluded
#      other than success or none completed inside the wait, a required check (dev/required-checks.txt at the commit)
#      concluded other than success or has no run (the refusal names the check and its run URL, or the commit's checks
#      page),
#      or another release holds the host release lock.
#   1  the caller gate refused, or a stage failed; the stage name and its log path are printed for a stage failure.
#      A download, units or install failure installs nothing. A prune failure leaves the new release installed, and
#      the prune log names the directory it failed on.
#   0  the release is installed; the switch command is printed.
#
# The preflight reads the commit's CI before any stage. A ci.yml run of the commit, started by a push or by hand
# (workflow_dispatch), must have release-build green: it holds the artifact the download stage reads. The gate in
# scripts/release/ci-run.sh waits for the commit's newest such run that is not cancelled while it is absent or still
# running, on the cadence and bound the required-check gate uses, and refuses a run that concluded other than success.
# Every required check that dev/required-checks.txt names at the commit must have a
# passing run on it (success, skipped or neutral), and no run of a required check may have failed. The gate in
# scripts/release/required-checks.sh waits for a check still running and for a check whose rows have not appeared
# while the commit's workflow runs can still bring them, and refuses a commit whose required check is red,
# cancelled, timed out or has no run once every workflow run completed, naming the check and its URL. A check run of
# a workflow run that GitHub cancelled is superseded and not counted, and a ci.yml run that concluded cancelled is
# superseded the same way. A commit that the required list does not cover, or that no check run reaches, is
# refused.
#
# The stages run in order:
#   download   gh downloads the charliebot-server-<commit> artifact into a temporary directory outside the log
#              directory, sha256sum -c passes on both binaries, and the log directory keeps a copy of the artifact's
#              sha256sums.txt;
#   units      scripts/install-slice-units.sh installs the commit's slice units and reloads the user manager, so the
#              server the switch starts runs against the units the release ships. A release that stops after this
#              stage leaves the new units installed while the live server keeps running; the restore step is in that
#              script's header;
#   install    the release directory is built under a temporary name, with the commit's served trees (web, prompts and
#              skills) and the markdown files of dev/improve and dev/cron beside the binaries, and renamed to <commit>;
#   prune      keeps whole the KEPT_VERSIONS most recently installed releases, the one just installed among them,
#              the one `current` names, and each version a running process executes from. Every other version
#              directory is reduced to its text files — prompts/, skills/, dev/ and the release's records stay, its
#              binaries and web/ go — so a session that still names the version's rule and skill files can read them.
#              Such a directory is deleted once its install is older than REDUCED_KEEP_SECS. A deleted or reduced
#              version re-releases with `scripts/release.sh <commit>` while CI keeps its artifact for 30 days;
#   release-logs runs the installed CLI's disk_sweep `release_logs` selector, writes its candidates to the stage log,
#              then removes only logs past the 7-day line that are not among the newest five, `current`, rollback or
#              in-use evidence.
#
# The release checks live on the switch, not here: scripts/switch-server.sh runs every check that needs no model
# before it stops the old server, and reads the new server back, probes a turn and checks a delegation once it is
# ready. A release therefore ends when the binaries are installed, and a bad release is proven on the production home
# after the switch, which switches back when the failure is the server's.
#
# The release directory holds charliebot-server and charliebot from the same CI build, release.log with each stage's
# verdict, the served trees of the commit (web/, prompts/ and skills/, and the markdown files of dev/improve/ and dev/cron/), and
# sha256sums.txt over all of them. It also holds charliebot-prod, a link to charliebot-server: scripts/start-server.sh
# runs the production server through it. The server reads its pages, prompt documents, skill files and cron prompt
# files from those trees (see charliebot_core::served_tree). It does not change the current link.
#
# The log directory holds each stage's text log and a copy of the artifact's sha256sums.txt, and holds no binary: the
# binaries stay in the temporary directory, which every exit of the script removes, a failed stage and an interrupt
# included, and can be re-downloaded from CI for 30 days.
#
# Environment: CHARLIEBOT_HOME (default $HOME/.charliebot, used to read the server address for the caller gate);
# CHARLIEBOT_RELEASES_DIR and CHARLIEBOT_RELEASE_LOG_DIR replace the release and log roots for one run. Their defaults
# are $HOME/tools/charliebot-releases and $CHARLIEBOT_HOME/logs/release, as named by scripts/home-paths.sh.
# CHARLIEBOT_REPO_ROOT names the runtime clone: the units stage reads the commit's units from it and writes its path into
# the boot unit, so a reboot before the switch starts from that clone. Unset means the script's own checkout. The caller
# fetches the commit in that clone first.
set -uo pipefail
umask 077

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
readonly REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
# The top-level trees that the server reads from its release directory, each at its repository path. The lookup in
# charliebot_core::served_tree takes a tree from the release only when the release holds it, so these three travel
# together. The served directories dev/improve and dev/cron travel as their markdown files only (SERVED_PROMPT_DIRS):
# programs stay in the checkout. The Rust list in charliebot_core::served_tree::SERVED_DIRS names the same directories.
readonly SERVED_TREES=(web prompts skills)
readonly SERVED_PROMPT_DIRS=(dev/improve dev/cron)
. "$SCRIPT_DIR/home-paths.sh"
readonly RELEASES_DIR="${CHARLIEBOT_RELEASES_DIR:-$CHARLIEBOT_RELEASES_HOME}"
readonly HOME_DIR="$CHARLIEBOT_PROFILE_HOME"
readonly LOG_ROOT="${CHARLIEBOT_RELEASE_LOG_DIR:-$CHARLIEBOT_RELEASE_LOG_HOME}"
readonly SLICE_INSTALL="$REPO_ROOT/scripts/install-slice-units.sh"
readonly SYSTEMD_USER="$REPO_ROOT/scripts/systemd-user.sh"
readonly ARTIFACT_NAME_PREFIX="charliebot-server-"
# The version directories the prune keeps, the one just installed included. The `current` target is kept beyond them.
readonly KEPT_VERSIONS=10
# How long after its install a version directory outside the whole ones keeps its text files, in seconds: 7 days.
readonly REDUCED_KEEP_SECS=604800
# The entries a reduction removes from a version directory, charliebot-server first (see release_is_whole).
readonly REDUCED_ENTRIES=(charliebot-server charliebot charliebot-prod web)

# The host release lock, defined once in scripts/release/lock.sh.
. "$SCRIPT_DIR/release/lock.sh"
# The required-check gate, defined once in scripts/release/required-checks.sh.
. "$SCRIPT_DIR/release/required-checks.sh"
# The CI-run gate, defined once in scripts/release/ci-run.sh; it shares the wait bounds required-checks.sh sets.
. "$SCRIPT_DIR/release/ci-run.sh"
if ! . "$SCRIPT_DIR/release/executor.sh" || ! declare -F release_executor_check >/dev/null; then
  echo "release.sh: cannot load release executor check from $SCRIPT_DIR/release/executor.sh" >&2
  exit 1
fi

usage() {
  echo "usage: release.sh <full main commit>" >&2
  exit 2
}

refuse() {
  echo "release: preflight refused: $*" >&2
  exit 2
}

# release_is_whole DIR: whether DIR holds an installed release, which is one with its server binary. reduce_version
# removes that binary first, so an interrupted reduction leaves a whole release or one that fails this test.
release_is_whole() { [ -f "$1/charliebot-server" ] && [ ! -L "$1/charliebot-server" ]; }

# reduce_version DIR: removes DIR's binaries and web/ tree and keeps the text files. Prints the names it removed,
# space-separated, or nothing when none were left.
reduce_version() {
  local dir=$1 entry removed=()
  for entry in "${REDUCED_ENTRIES[@]}"; do
    if [ -e "$dir/$entry" ] || [ -L "$dir/$entry" ]; then
      rm -rf -- "$dir/$entry" || return 1
      removed+=("$entry")
    fi
  done
  [ "${#removed[@]}" -eq 0 ] || printf '%s\n' "${removed[*]}"
}

# running_versions: the name of each version directory that holds the executable of a running process, one a line.
# Only this user's processes are readable, and they are the ones that run this user's releases.
running_versions() {
  local root exe target
  root="$(realpath -- "$RELEASES_DIR")" || return 1
  for exe in /proc/[0-9]*/exe; do
    # A process that exits during the scan, or another user's, has no readable link.
    target="$(readlink -- "$exe" 2> /dev/null)" || continue
    case $target in
      "$root"/*)
        target=${target#"$root"/}
        printf '%s\n' "${target%%/*}"
        ;;
    esac
  done
}

[ $# -eq 1 ] || usage
COMMIT=$1
[[ $COMMIT =~ ^[0-9a-f]{40}$ ]] || refuse "$COMMIT is not a full 40-character commit sha"
release_executor_check "$RELEASES_DIR/current/charliebot" "$HOME_DIR" || exit 1

# The lock covers every stage from here to the exit, and the preflight too, so a second release stops before it
# races this one for a trial port.
release_lock_take release.sh "$COMMIT" || exit 2
# cleanup: the one EXIT handler. It removes the lock's holder record on every exit, and the artifact's temporary
# directory once the download stage has made it: success, a refusal, a failed stage and an interrupt.
cleanup() {
  local status=$?
  trap - EXIT INT TERM
  release_lock_release
  if [ -n "${ARTIFACT_DIR:-}" ]; then
    rm -rf -- "$ARTIFACT_DIR"
  fi
  exit "$status"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

# Check the user manager before downloading or installing anything. The wrapper probes the manager itself.
"$SYSTEMD_USER" --check || refuse "the user manager did not answer"

command -v gh > /dev/null 2>&1 || refuse "gh is not on PATH"
gh auth status > /dev/null 2>&1 || refuse "gh is not authenticated"
REPO_SLUG="$(cd "$REPO_ROOT" && gh repo view --json nameWithOwner --jq .nameWithOwner 2> /dev/null)" \
  || refuse "gh is not authenticated for this repository"

git -C "$REPO_ROOT" remote get-url origin > /dev/null 2>&1 \
  || refuse "origin remote is not configured in $REPO_ROOT"
git -C "$REPO_ROOT" fetch --quiet origin \
  || refuse "git fetch origin failed in $REPO_ROOT; origin/main may be stale"
git -C "$REPO_ROOT" rev-parse --verify --quiet origin/main > /dev/null \
  || refuse "origin/main is not in $REPO_ROOT; fetch origin first"
# The checkout itself must sit on origin/main: a release run from a stale or detached checkout would install a tree
# that is not the commit it names.
HEAD_SHA="$(git -C "$REPO_ROOT" rev-parse HEAD)" || refuse "cannot resolve HEAD in $REPO_ROOT"
ORIGIN_MAIN_SHA="$(git -C "$REPO_ROOT" rev-parse origin/main)" \
  || refuse "cannot resolve origin/main in $REPO_ROOT"
[ "$HEAD_SHA" = "$ORIGIN_MAIN_SHA" ] \
  || refuse "the checkout HEAD ($HEAD_SHA) is not origin/main ($ORIGIN_MAIN_SHA); check out origin/main and rerun"
git -C "$REPO_ROOT" merge-base --is-ancestor "$COMMIT" origin/main 2> /dev/null \
  || refuse "$COMMIT is not on origin/main"
if [ -e "$RELEASES_DIR/$COMMIT" ] || [ -L "$RELEASES_DIR/$COMMIT" ]; then
  # The install stage replaces a directory that the prune reduced to its text files. A whole release, a link or a
  # file at the name refuses.
  if [ ! -d "$RELEASES_DIR/$COMMIT" ] || [ -L "$RELEASES_DIR/$COMMIT" ] || release_is_whole "$RELEASES_DIR/$COMMIT"; then
    refuse "release $RELEASES_DIR/$COMMIT already exists"
  fi
fi

# The artifact's CI run: the gate in scripts/release/ci-run.sh waits for the commit's newest ci.yml push or manual run
# while it is absent or incomplete, then resolves the run whose release-build job built the artifact, or refuses.
CI_RUN="$(ci_run_gate "$REPO_SLUG" "$COMMIT")"
case $? in
  0) RUN_ID="$CI_RUN" ;;
  1) refuse "$CI_RUN" ;;
  3) refuse "gh could not read the CI runs for $COMMIT; gh's error is printed above" ;;
  *) refuse "the CI-run gate stopped for $COMMIT with status $?" ;;
esac

# Every required check of the commit must have a passing run and none may have failed. A check still running is
# waited for; the verdict names the first red check with its URL, or the check with no run with the commit's checks
# page.
REQUIRED_VERDICT="$(required_checks_gate "$REPO_SLUG" "$COMMIT")"
case $? in
  0) ;;
  1) refuse "$REQUIRED_VERDICT" ;;
  3) refuse "gh or git could not read the required checks of $COMMIT; the error is printed above" ;;
  *) refuse "the required-check gate stopped for $COMMIT with status $?" ;;
esac

RUN_DIR="$LOG_ROOT/${COMMIT}-$(date -u +%Y%m%dT%H%M%SZ)"
mkdir -p -m 700 "$RUN_DIR" || refuse "cannot create the log directory $RUN_DIR"
readonly RUN_DIR
export CHARLIEBOT_RELEASE_RUN_DIR="$RUN_DIR"

# The downloaded artifact lives outside the log directory, and every exit of the script removes it: success, a failed
# stage, and an interrupt.
ARTIFACT_DIR="$(mktemp -d "${TMPDIR:-/tmp}/charliebot-release-artifact-${COMMIT}.XXXXXXXXXX")" \
  || refuse "cannot create the artifact temporary directory"
readonly ARTIFACT_DIR

STAGE_LINES=()

# run_stage NAME COMMAND...: runs one stage, keeping its output as that stage's log. A failed stage prints its name
# and log path and exits 1 with nothing installed.
run_stage() {
  local name=$1
  shift
  local log="$RUN_DIR/$name.log"
  if "$@" >>"$log" 2>&1; then
    STAGE_LINES+=("stage=$name verdict=pass log=$log")
    return 0
  fi
  STAGE_LINES+=("stage=$name verdict=fail log=$log")
  echo "release: stage $name failed: $log" >&2
  exit 1
}

stage_download() {
  gh run download "$RUN_ID" --repo "$REPO_SLUG" --name "${ARTIFACT_NAME_PREFIX}${COMMIT}" --dir "$ARTIFACT_DIR" \
    || return 1
  (cd "$ARTIFACT_DIR" && sha256sum -c sha256sums.txt) || return 1
  # The log directory keeps the checksums and no binary: the binaries re-download from CI for 30 days.
  cp "$ARTIFACT_DIR/sha256sums.txt" "$RUN_DIR/sha256sums.txt"
}

stage_units() {
  "$SLICE_INSTALL" "${CHARLIEBOT_REPO_ROOT:-$REPO_ROOT}" "$COMMIT"
}

# stage_install: build the release directory under a temporary name, then rename it to the commit.
stage_install() {
  local tmp="$RELEASES_DIR/.$COMMIT.$$" line
  rm -rf "$tmp"
  mkdir -m 700 "$tmp" || return 1
  # charliebot-prod is the name scripts/start-server.sh runs the production server under; a relative link, so the
  # name follows the directory through its rename.
  if ! cp "$ARTIFACT_DIR/charliebot-server" "$ARTIFACT_DIR/charliebot" "$tmp/" \
    || ! chmod 755 "$tmp/charliebot-server" "$tmp/charliebot" \
    || ! ln -s charliebot-server "$tmp/charliebot-prod"; then
    rm -rf "$tmp"
    return 1
  fi
  # The commit's served trees, which the server reads from this directory: the pages and feature assets that the
  # binary's inline script table was built from, the prompt documents, the skill files and the cron prompt files of
  # dev/improve and dev/cron, so a checkout of the runtime clone does not change them until the next switch.
  # A commit from before a directory existed lacks it, and git archive refuses a pathspec that matches nothing.
  local listed prompt_dirs
  if ! listed="$(git -C "$REPO_ROOT" ls-tree --name-only "$COMMIT" -- "${SERVED_PROMPT_DIRS[@]}")"; then
    rm -rf "$tmp"
    return 1
  fi
  mapfile -t prompt_dirs <<< "$listed"
  local markdown=("${prompt_dirs[@]/#/:(glob)}")
  if ! git -C "$REPO_ROOT" archive "$COMMIT" "${SERVED_TREES[@]}" "${markdown[@]/%//**/*.md}" \
    | tar -x -C "$tmp" -f -; then
    rm -rf "$tmp"
    return 1
  fi
  {
    printf 'commit=%s\n' "$COMMIT"
    for line in "${STAGE_LINES[@]}"; do
      printf '%s\n' "$line"
    done
    printf 'stage=install verdict=pass log=%s\n' "$RUN_DIR/install.log"
  } > "$tmp/release.log" || {
    rm -rf "$tmp"
    return 1
  }
  # The checksums cover the binaries, the log and every file of the served trees and of that markdown, so the
  # switch's check refuses a release whose served files changed after the install.
  if ! (cd "$tmp" && sha256sum charliebot charliebot-server release.log > sha256sums.txt \
    && { find "${SERVED_TREES[@]}" -type f -print0; find "${prompt_dirs[@]}" -type f -name '*.md' -print0; } \
    | LC_ALL=C sort -z | xargs -0 -r sha256sum >> sha256sums.txt); then
    rm -rf "$tmp"
    return 1
  fi
  # The preflight admits only a reduced directory at the commit's name, and the host lock keeps other installs out.
  if ! rm -rf -- "$RELEASES_DIR/$COMMIT"; then
    rm -rf "$tmp"
    return 1
  fi
  if ! mv -T "$tmp" "$RELEASES_DIR/$COMMIT"; then
    rm -rf "$tmp"
    return 1
  fi
}

# version_listing: one "<install time> <commit>" line per version directory, newest install first. A version
# directory is a real directory named by a full commit sha. Its install time is the mtime of its release.log, which
# stage_install writes and a reduction leaves alone; the directory's own mtime moves when entries are removed, and
# stands in only for a directory without that file.
version_listing() {
  local dir name time stamped
  for dir in "$RELEASES_DIR"/*; do
    name=${dir##*/}
    [[ $name =~ ^[0-9a-f]{40}$ ]] || continue
    [ -d "$dir" ] && [ ! -L "$dir" ] || continue
    stamped=$dir
    [ ! -f "$dir/release.log" ] || stamped="$dir/release.log"
    time="$(stat -c '%.9Y' "$stamped")" || return 1
    printf '%s %s\n' "$time" "$name"
  done | sort -rn
}

# stage_prune: keeps whole the KEPT_VERSIONS newest whole releases, the `current` target, and each version that a
# running process executes from, because such a process may run its own binary again by path. Every other version
# directory is reduced to its text files, and deleted once its install is older than REDUCED_KEEP_SECS. The release
# just installed is kept outright, so its place in the install-time order does not decide whether it stays. The log
# names each directory the stage removed entries from or deleted, with what went.
stage_prune() {
  local live="" listing running name dir rank=0 now installed removed
  if [ -L "$RELEASES_DIR/current" ]; then
    live="$(readlink "$RELEASES_DIR/current")" || return 1
    live=${live##*/}
  fi
  listing="$(version_listing)" || return 1
  running="$(running_versions)" || return 1
  now="$(date +%s)" || return 1
  while IFS=' ' read -r installed name; do
    [ "$name" = "$COMMIT" ] && continue
    dir="$RELEASES_DIR/$name"
    if release_is_whole "$dir"; then
      rank=$((rank + 1))
      [ "$rank" -lt "$KEPT_VERSIONS" ] && continue
    fi
    [ "$name" = "$live" ] && continue
    [[ $'\n'"$running"$'\n' == *$'\n'"$name"$'\n'* ]] && continue
    # Reduce before a deletion too, so a deletion that stops part way leaves no directory that counts as a release.
    removed="$(reduce_version "$dir")" || return 1
    [ -z "$removed" ] || echo "release: reduced $dir (removed $removed)"
    if [ $((now - ${installed%.*})) -gt "$REDUCED_KEEP_SECS" ]; then
      rm -rf -- "$dir" || return 1
      echo "release: deleted $dir"
    fi
  done <<< "$listing"
}

run_stage download stage_download
run_stage units stage_units
run_stage install stage_install
run_stage prune stage_prune
run_stage release-logs env CHARLIEBOT_RELEASES_DIR="$RELEASES_DIR" CHARLIEBOT_RELEASE_LOG_DIR="$LOG_ROOT" \
  "$RELEASES_DIR/$COMMIT/charliebot" disk-sweep release-logs --apply

echo "release: installed $RELEASES_DIR/$COMMIT"
echo "release: switch with: scripts/switch-server.sh rust $COMMIT"
exit 0
