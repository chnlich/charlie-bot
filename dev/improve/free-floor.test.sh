#!/usr/bin/env bash
# Tests of the free-space floor that the improve kit's copies check before they start: free_floor_check in
# scripts/release/free-floor.sh, the seed-home copy of scripts/release/trial.sh (copy_seed_sessions, extracted from the
# script) and the usage-ledger copy of scripts/release/trial-seed-ledger.sh. A df stub on PATH reports the free space, so
# no case depends on the host's disk. Below the floor a copy exits with the retry status and writes nothing; at or above
# it the copy proceeds. The whole serve trial, which the side's floor reaches through trial-side.sh, runs in the release
# suite (rust/crates/app/script-tests/tests/release). The round-start trim of target-cache.sh runs last: its df and du
# stubs model the caches on the filesystem, so each removal raises the free space that the trim reads back.
#
#   dev/improve/free-floor.test.sh
set -uo pipefail

TEST_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
REPO_ROOT=$(cd -- "$TEST_DIR/../.." && pwd)
FREE_FLOOR_MODULE="$REPO_ROOT/scripts/release/free-floor.sh"
LEDGER_MODULE="$REPO_ROOT/scripts/release/trial-seed-ledger.sh"
TRIAL_SCRIPT="$REPO_ROOT/scripts/release/trial.sh"
ROOT=$(mktemp -d)
trap 'rm -rf -- "$ROOT"' EXIT

# The floor comes from its owner. No case holds a copy of its number.
source "$TEST_DIR/target-cache.sh"
readonly FLOOR=$TARGET_FREE_FLOOR_MIB

# The df stub answers `df -P -k -- <directory>` with the free KiB that df.free-kib beside it names, and it logs each
# directory it is asked about in df.calls. Any other df call runs the real df.
mkdir -p -- "$ROOT/bin"
cat >"$ROOT/bin/df" <<'STUB'
#!/bin/sh
dir=$(dirname "$0")
if [ "$1" = -P ] && [ "$2" = -k ] && [ "$3" = -- ]; then
  printf '%s\n' "$4" >>"$dir/df.calls"
  printf 'Filesystem 1024-blocks Used Available Capacity Mounted on\n'
  printf 'stub 1 0 %s 0%% %s\n' "$(cat "$dir/df.free-kib")" "$4"
  exit 0
fi
exec /usr/bin/df "$@"
STUB
chmod 755 -- "$ROOT/bin/df"
export PATH="$ROOT/bin:$PATH"

failures=0
pass() { printf 'PASS %s\n' "$1"; }
fail() {
  printf 'FAIL %s\n' "$1" >&2
  failures=$((failures + 1))
}
# expect <name> <expected> <actual>
expect() {
  if [[ $2 == "$3" ]]; then pass "$1"; else fail "$1: expected $2, got $3"; fi
}
# expect_in_stderr <name> <needle>: the last case's stderr holds the needle as a fixed string.
expect_in_stderr() {
  if grep -qF -- "$2" "$ROOT/stderr"; then pass "$1"; else fail "$1: stderr was: $(cat "$ROOT/stderr")"; fi
}
# expect_absent <name> <path>: nothing exists at the path.
expect_absent() {
  if [[ -e $2 ]]; then fail "$1: $2 exists"; else pass "$1"; fi
}
# expect_present <name> <path>: something exists at the path.
expect_present() {
  if [[ -e $2 ]]; then pass "$1"; else fail "$1: $2 is missing"; fi
}

# set_free_mib <MiB>: the free space the df stub reports from now on.
set_free_mib() {
  printf '%s\n' $(($1 * 1024)) >"$ROOT/bin/df.free-kib"
}

# extract_function <name>: the text of the function in trial.sh, from its definition to its closing brace.
extract_function() {
  sed -n "/^$1() {\$/,/^}\$/p" "$TRIAL_SCRIPT"
}

echo '== free_floor_check'

set_free_mib 1
rm -f -- "$ROOT/bin/df.calls"
bash -c 'source "$1"; free_floor_check 0 "$2" "the test copy"' _ "$FREE_FLOOR_MODULE" "$ROOT" 2>"$ROOT/stderr"
expect "a floor of 0 returns 0 below any free space" 0 "$?"
expect "a floor of 0 reads no free space" "" "$(cat "$ROOT/bin/df.calls" 2>/dev/null)"

set_free_mib $((FLOOR - 1))
rm -f -- "$ROOT/bin/df.calls"
bash -c 'source "$1"; free_floor_check "$2" "$3" "the test copy"' _ "$FREE_FLOOR_MODULE" "$FLOOR" "$ROOT" \
  2>"$ROOT/stderr"
expect "below the floor the check exits with the retry status" 74 "$?"
expect_in_stderr "the stop names the free MiB" "free=$((FLOOR - 1))MiB"
expect_in_stderr "the stop names the floor" "floor=${FLOOR}MiB"
expect_in_stderr "the stop names the path" "path=$ROOT"

set_free_mib "$FLOOR"
bash -c 'source "$1"; free_floor_check "$2" "$3" "the test copy"' _ "$FREE_FLOOR_MODULE" "$FLOOR" "$ROOT" \
  2>"$ROOT/stderr"
expect "at the floor the copy proceeds" 0 "$?"

set_free_mib $((FLOOR + 1))
bash -c 'source "$1"; free_floor_check "$2" "$3" "the test copy"' _ "$FREE_FLOOR_MODULE" "$FLOOR" "$ROOT" \
  2>"$ROOT/stderr"
expect "above the floor the copy proceeds" 0 "$?"

echo '== trial.sh seed-home copy'

SEED="$ROOT/seed"
mkdir -p -- "$SEED/session-a/data"
printf 'a\n' >"$SEED/session-a/data/chat_events.jsonl"
TRIAL_HOME_DIR="$ROOT/trial/.charliebot"
mkdir -p -- "$TRIAL_HOME_DIR"
{
  printf 'source %q\n' "$FREE_FLOOR_MODULE"
  grep -m 1 '^readonly HOST_AUTH_REQUESTS_DIR_NAME=' "$TRIAL_SCRIPT"
  extract_function copy_seed_sessions
  printf 'copy_seed_sessions\n'
} >"$ROOT/seed-copy.sh"

# run_seed_copy <floor MiB>: runs the extracted copy into a fresh trial home and sets rc.
run_seed_copy() {
  rm -rf -- "$TRIAL_HOME_DIR/sessions"
  rc=0
  env SEED_HOME="$SEED" TRIAL_CB_HOME="$TRIAL_HOME_DIR" SESSIONS_DIR="$TRIAL_HOME_DIR/sessions" \
    FREE_FLOOR_MIB="$1" bash "$ROOT/seed-copy.sh" 2>"$ROOT/stderr" || rc=$?
}

set_free_mib $((FLOOR - 1))
run_seed_copy "$FLOOR"
expect "a seed-home copy below the floor exits with the retry status" 74 "$rc"
expect_in_stderr "the seed-home stop names the trial home" "path=$TRIAL_HOME_DIR"
expect_absent "a seed-home copy below the floor copies no session" "$TRIAL_HOME_DIR/sessions"

set_free_mib $((FLOOR + 1))
run_seed_copy "$FLOOR"
expect "a seed-home copy above the floor exits 0" 0 "$rc"
expect_present "a seed-home copy above the floor copies the session" \
  "$TRIAL_HOME_DIR/sessions/session-a/data/chat_events.jsonl"

echo '== trial-seed-ledger.sh usage-ledger copy'

LEDGER_SEED="$ROOT/ledger-seed"
LEDGER_HOME="$ROOT/ledger-home"
LEDGER_EVIDENCE="$ROOT/ledger-evidence"
mkdir -p -- "$LEDGER_SEED" "$LEDGER_HOME" "$LEDGER_EVIDENCE"
printf '{"data_version": 16}\n' >"$LEDGER_SEED/manifest.json"
# The mock-home stub logs each copy-usage-ledger call and prints the week shift 0.
cat >"$ROOT/mock-home" <<'STUB'
#!/bin/sh
printf 'copy-usage-ledger\n' >>"$(dirname "$0")/mock-home.calls"
printf '0\n'
STUB
chmod 755 -- "$ROOT/mock-home"
cat >"$ROOT/ledger.sh.in" <<'DRIVER'
source "$1"
source "$2"
trial_seed_ledger_copy "$3" "$4" "$5" "$6" "$7" "$8"
DRIVER

# run_ledger_copy <floor MiB>: runs the usage-ledger copy into the trial home and sets rc.
run_ledger_copy() {
  rm -f -- "$ROOT/mock-home.calls"
  rc=0
  bash "$ROOT/ledger.sh.in" "$FREE_FLOOR_MODULE" "$LEDGER_MODULE" "$LEDGER_SEED" "$ROOT/mock-home" "$LEDGER_HOME" \
    "$LEDGER_EVIDENCE" "$ROOT/ledger.err" "$1" 2>"$ROOT/stderr" || rc=$?
}

set_free_mib $((FLOOR - 1))
run_ledger_copy "$FLOOR"
expect "a ledger copy below the floor exits with the retry status" 74 "$rc"
expect_absent "a ledger copy below the floor runs no mock-home copy" "$ROOT/mock-home.calls"
expect_in_stderr "the ledger stop names the trial home" "path=$LEDGER_HOME"

set_free_mib $((FLOOR + 1))
run_ledger_copy "$FLOOR"
expect "a ledger copy above the floor exits 0" 0 "$rc"
expect_present "a ledger copy above the floor runs the mock-home copy" "$ROOT/mock-home.calls"

# A cargo stub for side-build.sh and outside-round.sh: writes dummy release binaries into $CARGO_TARGET_DIR/release.
cat >"$ROOT/bin/cargo" <<'STUB'
#!/bin/sh
mkdir -p -- "$CARGO_TARGET_DIR/release"
printf '#!/bin/sh\n' >"$CARGO_TARGET_DIR/release/charliebot-server"
printf '#!/bin/sh\n' >"$CARGO_TARGET_DIR/release/charliebot"
printf '#!/bin/sh\n' >"$CARGO_TARGET_DIR/release/mock-home"
chmod 755 -- "$CARGO_TARGET_DIR/release/charliebot-server" "$CARGO_TARGET_DIR/release/charliebot" \
  "$CARGO_TARGET_DIR/release/mock-home"
STUB
chmod 755 -- "$ROOT/bin/cargo"

echo '== side-build.sh build copy'

SB_HOME="$ROOT/sb-home"
SB_CLONE="$SB_HOME/improve/ux/charlie-bot"
mkdir -p -- "$SB_CLONE/rust"
: >"$SB_CLONE/rust/Cargo.toml"
git -C "$SB_CLONE" init -q -b main
git -C "$SB_CLONE" add -A
git -C "$SB_CLONE" -c user.name=test -c user.email=test@example.invalid commit -q -m init
SB_COMMIT=$(git -C "$SB_CLONE" rev-parse HEAD)
SB_OUT_LOW="$ROOT/sb-out-low"
SB_OUT_HIGH="$ROOT/sb-out-high"

set_free_mib $((FLOOR - 1))
rc=0
HOME=$SB_HOME IMPROVE_DIRECTION=ux bash "$TEST_DIR/side-build.sh" build "$SB_COMMIT" "$SB_OUT_LOW" \
  2>"$ROOT/stderr" || rc=$?
expect "a side-build below the floor exits with the retry status" 74 "$rc"
expect_in_stderr "the side-build stop names the output directory" "path=$SB_OUT_LOW"
expect_absent "a side-build below the floor copies no server binary" "$SB_OUT_LOW/charliebot-server"

set_free_mib $((FLOOR + 1))
rc=0
HOME=$SB_HOME IMPROVE_DIRECTION=ux bash "$TEST_DIR/side-build.sh" build "$SB_COMMIT" "$SB_OUT_HIGH" \
  2>"$ROOT/stderr" || rc=$?
expect "a side-build above the floor exits 0" 0 "$rc"
expect_present "a side-build above the floor copies the server binary" "$SB_OUT_HIGH/charliebot-server"
expect_present "a side-build above the floor writes the source-commit record" "$SB_OUT_HIGH/charliebot-server.source-commit"

echo '== outside-round.sh mirror, tree checkout, and build copy'

OR_ORIGIN="$ROOT/or-origin"
OR_HOME="$ROOT/or-home"
OR_ROOT="$OR_HOME/improve/outside-round"
mkdir -p -- "$OR_ORIGIN/rust" "$OR_ROOT"
: >"$OR_ORIGIN/rust/Cargo.toml"
git -C "$OR_ORIGIN" init -q -b main
git -C "$OR_ORIGIN" add -A
git -C "$OR_ORIGIN" -c user.name=test -c user.email=test@example.invalid commit -q -m init
OR_COMMIT=$(git -C "$OR_ORIGIN" rev-parse HEAD)

run_or_tree() {
  rc=0
  HOME=$OR_HOME bash -c 'source "$1"; outside_round_side_tree "$2" "$3"' _ \
    "$TEST_DIR/outside-round.sh" "$OR_ORIGIN" "$OR_COMMIT" 2>"$ROOT/stderr" || rc=$?
}

set_free_mib $((FLOOR - 1))
run_or_tree
expect "an outside-round bare mirror below the floor exits with the retry status" 74 "$rc"
expect_in_stderr "the mirror stop names the outside-round root" "path=$OR_ROOT"
expect_absent "an outside-round bare mirror below the floor clones nothing" "$OR_ROOT/repo.git"

# Allow the mirror clone by creating the bare mirror, then test the tree worktree checkout below the floor.
git clone --quiet --bare -- "$OR_ORIGIN" "$OR_ROOT/repo.git"
set_free_mib $((FLOOR - 1))
run_or_tree
expect "an outside-round tree checkout below the floor exits with the retry status" 74 "$rc"
expect_in_stderr "the tree checkout stop names the trees directory" "path=$OR_ROOT/trees"
expect_absent "an outside-round tree checkout below the floor checks out nothing" "$OR_ROOT/trees/$OR_COMMIT"

set_free_mib $((FLOOR + 1))
run_or_tree
expect "an outside-round tree checkout above the floor exits 0" 0 "$rc"
expect_present "an outside-round tree checkout above the floor creates the worktree" "$OR_ROOT/trees/$OR_COMMIT/rust/Cargo.toml"

run_or_build() {
  rc=0
  HOME=$OR_HOME bash -c 'source "$1"; side_tree="$2"; outside_round_side_build "$3"' _ \
    "$TEST_DIR/outside-round.sh" "$OR_ROOT/trees/$OR_COMMIT" "$OR_COMMIT" 2>"$ROOT/stderr" || rc=$?
}

set_free_mib $((FLOOR - 1))
run_or_build
expect "an outside-round build copy below the floor exits with the retry status" 74 "$rc"
expect_in_stderr "the build stop names the build directory" "path=$OR_ROOT/build/$OR_COMMIT"
expect_absent "an outside-round build copy below the floor installs no binary" "$OR_ROOT/build/$OR_COMMIT/charliebot-server"

set_free_mib $((FLOOR + 1))
run_or_build
expect "an outside-round build copy above the floor exits 0" 0 "$rc"
expect_present "an outside-round build copy above the floor installs the server binary" \
  "$OR_ROOT/build/$OR_COMMIT/charliebot-server"

echo '== target-cache.sh round-start trim'

# The model's filesystem: df reports FS_MODEL/free less the caches that still exist, and du reports each cache's size
# from FS_MODEL/size.<name>. Any other df or du call runs the real command.
TRIM_BIN="$ROOT/trim-bin"
TRIM_MODEL="$ROOT/trim-model"
TRIM_HOME="$ROOT/trim-home"
TRIM_CLONE="$ROOT/trim-clone"
mkdir -p -- "$TRIM_BIN"
cat >"$TRIM_BIN/df" <<'STUB'
#!/bin/sh
if [ "$1" = -P ] && [ "$2" = -k ] && [ "$3" = -- ]; then
  used=0
  for size in "$FS_MODEL"/size.*; do
    name=${size##*/size.}
    if [ -d "$4/$name" ]; then
      read -r mib <"$size"
      used=$((used + mib))
    fi
  done
  read -r free <"$FS_MODEL/free"
  printf 'Filesystem 1024-blocks Used Available Capacity Mounted on\n'
  printf 'stub 1 0 %s 0%% %s\n' $(((free - used) * 1024)) "$4"
  exit 0
fi
exec /usr/bin/df "$@"
STUB
cat >"$TRIM_BIN/du" <<'STUB'
#!/bin/sh
name=${3##*/}
if [ "$1" = -sm ] && [ "$2" = -- ] && [ -f "$FS_MODEL/size.$name" ]; then
  read -r mib <"$FS_MODEL/size.$name"
  printf '%s\t%s\n' "$mib" "$3"
  exit 0
fi
exec /usr/bin/du "$@"
STUB
# Every scope of these cases is inactive; a live round is named by the driver's round_is_live instead.
cat >"$TRIM_BIN/systemctl" <<'STUB'
#!/bin/sh
printf 'inactive\n'
STUB
chmod 755 -- "$TRIM_BIN/df" "$TRIM_BIN/du" "$TRIM_BIN/systemctl"

# set_trim_caches <free MiB> <name:MiB>...: models the filesystem with each named cache as a directory of the cache
# root, holding one file. The free space before the caches is the given free space plus their sizes, so the df stub
# reports the given free space while every named cache exists.
set_trim_caches() {
  local free=$1 entry name size total=0
  rm -rf -- "$TRIM_MODEL" "$TRIM_HOME" "$TRIM_CLONE"
  mkdir -p -- "$TRIM_MODEL" "$TRIM_HOME/.cache/improve-target" "$TRIM_CLONE"
  for entry in "${@:2}"; do
    name=${entry%%:*}
    size=${entry#*:}
    mkdir -p -- "$TRIM_HOME/.cache/improve-target/$name/debug/incremental"
    printf 'object\n' >"$TRIM_HOME/.cache/improve-target/$name/debug/incremental/session.o"
    printf '%s\n' "$size" >"$TRIM_MODEL/size.$name"
    total=$((total + size))
  done
  printf '%s\n' $((free + total)) >"$TRIM_MODEL/free"
}

# run_trim <live direction>: runs the trim of a round of code_style in the model. The named direction has a live round,
# and an empty name has none. Sets rc.
run_trim() {
  rc=0
  FS_MODEL="$TRIM_MODEL" PATH="$TRIM_BIN:$PATH" LIVE_DIRECTION="$1" bash -c '
    source "$1"
    STDERR_PREFIX="improve runner:"
    fail() { local code=$1; shift; printf "%s %s\n" "$STDERR_PREFIX" "$*" >&2; exit "$code"; }
    round_is_live() { [[ $1 == "$LIVE_DIRECTION" ]]; }
    trim_target_cache "$2" code_style "$3"
  ' _ "$TEST_DIR/target-cache.sh" "$TRIM_HOME" "$TRIM_CLONE" 2>"$ROOT/stderr" || rc=$?
}

# Between the stop floor and the trim goal, the trim removes idle listed caches and the round proceeds. Below the stop
# floor, a trim that cannot reach it removes no cache and the round stops.
MID=$(((FLOOR + TARGET_TRIM_GOAL_MIB) / 2))
CACHES="$TRIM_HOME/.cache/improve-target"

# The idle perf cache alone lifts the free space above the trim goal, so the trim removes it and stops there: the ux cache,
# the unlisted entry and the round's own cache stay.
set_trim_caches "$MID" code_style:1000 perf:"$FLOOR" ux:500 scratch:500
run_trim ''
expect "an idle listed cache between the floors lets the round proceed" 0 "$rc"
expect_absent "the trim removes the idle perf cache between the floors" "$CACHES/perf"
expect_present "the trim keeps an idle cache once the free space reaches the trim goal" \
  "$CACHES/ux/debug/incremental/session.o"
expect_present "the trim keeps an unlisted cache between the floors" "$CACHES/scratch/debug/incremental/session.o"
expect_present "the trim keeps the round's own cache between the floors" \
  "$CACHES/code_style/debug/incremental/session.o"
expect_in_stderr "the trim logs the removal of the idle perf cache" \
  "improve runner: target floor: removed the target directory of perf:"
expect_in_stderr "the trim re-reads the free space after its removals" \
  "free space after the trim: free=$((MID + FLOOR))MiB floor=${FLOOR}MiB"

set_trim_caches "$MID" code_style:1000 perf:"$FLOOR"
run_trim perf
expect "a live round's cache between the floors lets the round proceed" 0 "$rc"
expect_present "the trim keeps the live perf cache between the floors" "$CACHES/perf/debug/incremental/session.o"
expect_in_stderr "the trim names the kept live cache" \
  "improve runner: target floor: keeps the cache of perf: its round runs"

# The free space is 2000 MiB below the stop floor. The own cache and the idle perf cache project 1500 MiB back, so the
# projection stays below the stop floor: the round stops before any removal.
set_trim_caches $((FLOOR - 2000)) code_style:1000 perf:500
run_trim ''
expect "a round whose trim cannot reach the stop floor stops" 1 "$rc"
expect_present "the stop removes no idle cache" "$CACHES/perf/debug/incremental/session.o"
expect_present "the stop removes no own cache" "$CACHES/code_style/debug/incremental/session.o"
expect_in_stderr "the stop removes no cache" "removes no cache"
expect_in_stderr "the stop names the projection and the stop floor" \
  "projected free space is $((FLOOR - 500))MiB, below the floor of ${FLOOR}MiB"

if (( failures > 0 )); then
  printf 'free-floor tests: %s failed\n' "$failures" >&2
  exit 1
fi
echo 'free-floor tests: all passed'
