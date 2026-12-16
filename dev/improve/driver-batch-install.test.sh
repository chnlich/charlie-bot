#!/usr/bin/env bash
# Tests of the ux driver batch install: driver-manifest-check.sh and driver-batch-install.sh, run for real on a
# temporary HOME, so the drivers directory, the copy, the backup and the install record are the paths under
# $HOME/improve/ux.
# The stop check sees fake rounds: shell scripts under $HOME/improve/launch/ that sleep, started with the arguments
# the launcher gives remote-runner.sh and trial-side.sh. The restore case puts a mv stub on PATH that fails once, on
# the rename of the copy into drivers. The ps case puts a ps stub on PATH that fails.
#
#   dev/improve/driver-batch-install.test.sh
set -uo pipefail

TEST_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
CHECK="$TEST_DIR/driver-manifest-check.sh"
INSTALL="$TEST_DIR/driver-batch-install.sh"
ROOT=$(mktemp -d)
REAL_MV=$(command -v mv)
FAKE_ROUNDS=()
shopt -s nullglob

# stop_fake_rounds: ends each fake round and the sleep it runs.
stop_fake_rounds() {
  local pid
  for pid in "${FAKE_ROUNDS[@]}"; do
    pkill -P "$pid" 2>/dev/null
    kill "$pid" 2>/dev/null
  done
  FAKE_ROUNDS=()
}
cleanup() {
  stop_fake_rounds
  rm -rf -- "$ROOT"
}
trap cleanup EXIT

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
# expect_in <name> <needle> <file>: the file holds the needle as a fixed string.
expect_in() {
  if grep -qF -- "$2" "$3"; then pass "$1"; else fail "$1: $3 holds: $(cat -- "$3")"; fi
}
# expect_same <name> <tree a> <tree b>: the two trees hold the same files with the same bytes.
expect_same() {
  if diff -r -- "$2" "$3" >/dev/null; then pass "$1"; else fail "$1: $2 and $3 differ"; fi
}
# expect_exists <name> <path> <yes|no>
expect_exists() {
  local got=no
  if [[ -e $2 ]]; then got=yes; fi
  expect "$1" "$3" "$got"
}
# make_batch <dir> <file>...: a directory of files with a MANIFEST.sha256 over them, written as sha256sum writes it.
make_batch() {
  local dir=$1 f
  shift
  mkdir -p -- "$dir"
  for f in "$@"; do printf '// %s\n' "$f" >"$dir/$f"; done
  (cd -- "$dir" && sha256sum -- "$@" >MANIFEST.sha256)
}
# seal <dir>: writes MANIFEST.sha256 over the .mjs files in <dir>, for a batch whose files a test writes itself.
seal() { (cd -- "$1" && sha256sum -- *.mjs >MANIFEST.sha256); }
# new_home <case>: a fresh HOME whose drivers directory holds the old set, two files with a MANIFEST.
new_home() {
  HOME="$ROOT/$1/home"
  export HOME
  make_batch "$HOME/improve/ux/drivers" old-a.mjs old-b.mjs
}
ux_dir() { printf '%s/improve/ux' "$HOME"; }
# start_round <launch id> <script> <args...>: starts a fake process from this HOME's launch directory, with the
# arguments the launcher gives the script, and waits until ps shows it. The stop check reads the process line only.
start_round() {
  local id=$1 script=$2 path ps_now
  shift 2
  path="$HOME/improve/launch/$id/$script"
  mkdir -p -- "$(dirname -- "$path")"
  printf 'sleep 300\n' >"$path"
  bash "$path" "$@" >/dev/null 2>&1 &
  FAKE_ROUNDS+=("$!")
  disown "$!"
  for _ in $(seq 1 50); do
    ps_now=$(ps -eww -o args=)
    if grep -qF -- "$path" <<<"$ps_now"; then return 0; fi
    sleep 0.1
  done
  fail "the fake $script of $id did not start"
}
# round_case <name> <expected exit> <launch id> <script> <args...>: runs the install while one fake process runs. Exit 0
# installs the batch; any other exit leaves the old set in place and names the process on stderr.
round_case() {
  local name=$1 want=$2 id=$3 script=$4 rc
  shift 4
  new_home "$name"
  make_batch "$ROOT/$name/batch" r-a.mjs
  cp -a -- "$HOME/improve/ux/drivers" "$ROOT/$name/old-snapshot"
  start_round "$id" "$script" "$@"
  "$INSTALL" "$ROOT/$name/batch" "$name-b1" >/dev/null 2>"$ROOT/err"
  rc=$?
  stop_fake_rounds
  expect "$name: install exits $want" "$want" "$rc"
  if (( want == 0 )); then
    expect_exists "$name: the batch is installed" "$(ux_dir)/drivers/r-a.mjs" yes
  else
    expect_same "$name: drivers is untouched" "$(ux_dir)/drivers" "$ROOT/$name/old-snapshot"
    expect_in "$name: the refusal names the process" "$id/$script" "$ROOT/err"
  fi
}

# Case 1: the manifest check names each failing file and passes a good directory.
check_dir="$ROOT/check"
make_batch "$check_dir/good" good-a.mjs good-b.mjs
out=$("$CHECK" "$check_dir/good" 2>"$ROOT/err")
rc=$?
expect "check: a good directory exits 0" 0 "$rc"
expect "check: a good directory reports 2/2" "2/2" "$out"

make_batch "$check_dir/changed" c-a.mjs c-b.mjs
printf 'changed\n' >>"$check_dir/changed/c-b.mjs"
"$CHECK" "$check_dir/changed" 2>"$ROOT/err"
rc=$?
expect "check: a changed file exits 1" 1 "$rc"
expect_in "check: the changed file is named" "c-b.mjs: FAILED" "$ROOT/err"

make_batch "$check_dir/extra" x-a.mjs
printf '// stray\n' >"$check_dir/extra/x-stray.mjs"
"$CHECK" "$check_dir/extra" 2>"$ROOT/err"
rc=$?
expect "check: an unlisted .mjs exits 1" 1 "$rc"
expect_in "check: the unlisted file is named" "x-stray.mjs: in" "$ROOT/err"

make_batch "$check_dir/missing" m-a.mjs m-b.mjs
rm -- "$check_dir/missing/m-b.mjs"
"$CHECK" "$check_dir/missing" 2>"$ROOT/err"
rc=$?
expect "check: a listed file that is gone exits 1" 1 "$rc"
expect_in "check: the missing file is named" "m-b.mjs" "$ROOT/err"

# Case 1b: a relative import of a missing file fails the check, each miss is named once, and nothing is written.
bad_dir="$check_dir/bad"
mkdir -p -- "$bad_dir"
cat >"$bad_dir/d-a.mjs" <<'MJS'
import { tap } from './tap-path.mjs';
import { again } from './tap-path.mjs';
export * from './gone.mjs';
const lazy = await import('../above.mjs');
MJS
cat >"$bad_dir/d-d.mjs" <<'MJS'
const re = /\/*/; import './regex-hidden.mjs';
MJS
seal "$bad_dir"
cp -a -- "$bad_dir" "$ROOT/bad-before"
"$CHECK" "$bad_dir" 2>"$ROOT/err"
rc=$?
expect "imports: a missing relative import exits 1" 1 "$rc"
expect "imports: a miss imported twice is reported once" 1 \
  "$(grep -cF 'd-a.mjs imports ./tap-path.mjs' "$ROOT/err")"
expect_in "imports: a missing export-from target is named" "d-a.mjs imports ./gone.mjs" "$ROOT/err"
expect_in "imports: a missing dynamic-import target is named" "d-a.mjs imports ../above.mjs" "$ROOT/err"
expect_in "imports: a miss after a regex literal holding /* is named" "d-d.mjs imports ./regex-hidden.mjs" "$ROOT/err"
expect_same "imports: the check writes nothing" "$bad_dir" "$ROOT/bad-before"

# Case 1c: comments, strings, package, node: and kit imports are outside the check; a present helper passes.
clean_dir="$check_dir/clean"
mkdir -p -- "$clean_dir"
cat >"$clean_dir/d-b.mjs" <<'MJS'
// import { x } from './commented-line.mjs';
/* import './commented-block.mjs'; */
import fs from 'node:fs';
import pkg from 'some-package';
import { ok } from './d-c.mjs';
const note = "import './in-string.mjs'";
const kit = kitModule('live-read-guard.mjs');
MJS
printf 'export const ok = 1;\n' >"$clean_dir/d-c.mjs"
seal "$clean_dir"
out=$("$CHECK" "$clean_dir" 2>"$ROOT/err")
rc=$?
expect "imports: commented, package, node and kit imports pass" 0 "$rc"
expect "imports: the clean directory reports 2/2" "2/2" "$out"

# Case 2: a good batch installs, its record line is written, the old set is kept as the backup.
new_home good
make_batch "$ROOT/good/batch" g-a.mjs g-b.mjs
cp -a -- "$HOME/improve/ux/drivers" "$ROOT/good/old-snapshot"
"$INSTALL" "$ROOT/good/batch" good-b1 >/dev/null 2>"$ROOT/err"
rc=$?
expect "install: a good batch exits 0" 0 "$rc"
expect_exists "install: the batch's first file is installed" "$(ux_dir)/drivers/g-a.mjs" yes
expect_exists "install: the old set's file is gone from drivers" "$(ux_dir)/drivers/old-a.mjs" no
expect_exists "install: no copy is left" "$(ux_dir)/drivers.new-good-b1" no
bak_dirs=("$(ux_dir)"/drivers.bak-*)
expect "install: one backup directory" 1 "${#bak_dirs[@]}"
expect_same "install: the backup is the old set" "${bak_dirs[0]}" "$ROOT/good/old-snapshot"
expect "install: the .mjs mode is 600" 600 "$(stat -c %a -- "$(ux_dir)/drivers/g-a.mjs")"
expect "install: the MANIFEST mode is 644" 644 "$(stat -c %a -- "$(ux_dir)/drivers/MANIFEST.sha256")"
record="$(ux_dir)/install-record.tsv"
expect "install: the record has one line" 1 "$(grep -c . "$record")"
IFS=$'\t' read -r rec_batch rec_time rec_check <"$record"
expect "install: the record names the batch" good-b1 "$rec_batch"
expect "install: the record holds the post-check result" pass "$rec_check"
if [[ $rec_time =~ ^[0-9]{8}T[0-9]{6}Z$ ]]; then
  pass "install: the record holds a UTC install time"
else
  fail "install: the record time is not a UTC stamp: $rec_time"
fi

# Case 3: a bad checksum refuses, names the file, and leaves drivers, the copy and the record alone.
new_home badsum
make_batch "$ROOT/badsum/batch" b-a.mjs b-b.mjs
printf 'tampered\n' >>"$ROOT/badsum/batch/b-b.mjs"
cp -a -- "$HOME/improve/ux/drivers" "$ROOT/badsum/old-snapshot"
"$INSTALL" "$ROOT/badsum/batch" bad-b1 2>"$ROOT/err"
rc=$?
expect "bad checksum: install exits 1" 1 "$rc"
expect_in "bad checksum: the file is named" "b-b.mjs: FAILED" "$ROOT/err"
expect_same "bad checksum: drivers is untouched" "$(ux_dir)/drivers" "$ROOT/badsum/old-snapshot"
expect_exists "bad checksum: no copy is made" "$(ux_dir)/drivers.new-bad-b1" no
bak_dirs=("$(ux_dir)"/drivers.bak-*)
expect "bad checksum: no backup is made" 0 "${#bak_dirs[@]}"
expect_exists "bad checksum: no record is written" "$(ux_dir)/install-record.tsv" no

# Case 4: a round running under this HOME's launch directory refuses the install.
new_home running
make_batch "$ROOT/running/batch" r-a.mjs
cp -a -- "$HOME/improve/ux/drivers" "$ROOT/running/old-snapshot"
mkdir -p -- "$HOME/improve/launch/test-round"
for name in remote-runner.sh trial-side.sh; do
  printf 'sleep 300\n' >"$HOME/improve/launch/test-round/$name"
  bash "$HOME/improve/launch/test-round/$name" >/dev/null 2>&1 &
  FAKE_ROUNDS+=("$!")
  disown "$!"
done
for _ in $(seq 1 50); do
  ps_now=$(ps -eww -o args=)
  if [[ $(grep -cF "$HOME/improve/launch/test-round/" <<<"$ps_now") -ge 2 ]]; then break; fi
  sleep 0.1
done
"$INSTALL" "$ROOT/running/batch" run-b1 2>"$ROOT/err"
rc=$?
expect "running round: install exits 1" 1 "$rc"
expect_in "running round: remote-runner.sh is named" "test-round/remote-runner.sh" "$ROOT/err"
expect_in "running round: trial-side.sh is named" "test-round/trial-side.sh" "$ROOT/err"
expect_same "running round: drivers is untouched" "$(ux_dir)/drivers" "$ROOT/running/old-snapshot"
expect_exists "running round: no copy is made" "$(ux_dir)/drivers.new-run-b1" no
expect_exists "running round: no record is written" "$(ux_dir)/install-record.tsv" no
stop_fake_rounds

# Case 4b: the launcher's two process forms, with the direction as the whole argument. A round of a driver-free
# direction reads no driver and installs. A ux round, an unknown direction, a form with no direction and a trial side
# refuse.
# The wrapper form is remote-runner.sh <launch id> <direction> <commit> <kind> <version> <review kind> <review version>;
# the scope form is remote-runner.sh --in-scope <launch id> <direction> <kind>.
round_case perf-wrapper 0 round-perf remote-runner.sh round-perf perf 0123abc codex 1.0.0 codex 1.0.0
round_case perf-scope 0 round-perf remote-runner.sh --in-scope round-perf perf codex
round_case code-style-wrapper 0 round-cs remote-runner.sh round-cs code_style 0123abc codex 1.0.0 codex 1.0.0
round_case dead-code-scope 0 round-dc remote-runner.sh --in-scope round-dc dead_code codex
round_case decoupling-wrapper 0 round-dp remote-runner.sh round-dp decoupling 0123abc codex 1.0.0 codex 1.0.0
round_case ux-wrapper 1 round-ux remote-runner.sh round-ux ux 0123abc codex 1.0.0 codex 1.0.0
round_case ux-scope 1 round-ux remote-runner.sh --in-scope round-ux ux codex
round_case unknown-direction 1 round-odd remote-runner.sh round-odd nosuch 0123abc codex 1.0.0 codex 1.0.0
round_case no-direction 1 round-prep remote-runner.sh --prepare round-prep
round_case trial-side 1 round-trial trial-side.sh round-trial perf
round_case ux-named-round 0 ux-probe remote-runner.sh ux-probe perf 0123abc codex 1.0.0 codex 1.0.0
round_case perf-named-round 1 perf-probe remote-runner.sh perf-probe ux 0123abc codex 1.0.0 codex 1.0.0

# Case 4c: a ux round beside a perf round refuses, and the refusal prints only the ux round's process line.
new_home mixed-rounds
make_batch "$ROOT/mixed-rounds/batch" m-a.mjs
cp -a -- "$HOME/improve/ux/drivers" "$ROOT/mixed-rounds/old-snapshot"
start_round round-perf-mix remote-runner.sh --in-scope round-perf-mix perf codex
start_round round-ux-mix remote-runner.sh round-ux-mix ux 0123abc codex 1.0.0 codex 1.0.0
"$INSTALL" "$ROOT/mixed-rounds/batch" mixed-rounds-b1 >/dev/null 2>"$ROOT/err"
rc=$?
stop_fake_rounds
expect "mixed rounds: install exits 1" 1 "$rc"
expect_in "mixed rounds: the ux round is named" "round-ux-mix/remote-runner.sh" "$ROOT/err"
expect "mixed rounds: the perf round is not named" 0 "$(grep -cF -- "round-perf-mix/" "$ROOT/err")"
expect_same "mixed rounds: drivers is untouched" "$(ux_dir)/drivers" "$ROOT/mixed-rounds/old-snapshot"

# Case 4d: a ps that fails refuses the install, though no round runs.
new_home ps-fails
make_batch "$ROOT/ps-fails/batch" p-a.mjs
cp -a -- "$HOME/improve/ux/drivers" "$ROOT/ps-fails/old-snapshot"
mkdir -p -- "$ROOT/ps-fails/stubs"
cat >"$ROOT/ps-fails/stubs/ps" <<'STUB'
#!/usr/bin/env bash
# Fails every call, so the stop check cannot read the process list.
echo "ps stub: injected failure" >&2
exit 1
STUB
chmod 755 -- "$ROOT/ps-fails/stubs/ps"
PATH="$ROOT/ps-fails/stubs:$PATH" "$INSTALL" "$ROOT/ps-fails/batch" ps-fails-b1 2>"$ROOT/err"
rc=$?
expect "ps failure: install exits 1" 1 "$rc"
expect_in "ps failure: the refusal says the stop check cannot run" "ps failed; the stop check cannot run" "$ROOT/err"
expect_same "ps failure: drivers is untouched" "$(ux_dir)/drivers" "$ROOT/ps-fails/old-snapshot"
expect_exists "ps failure: no copy is made" "$(ux_dir)/drivers.new-ps-fails-b1" no

# Case 5: a failure after the first rename puts the old set back at drivers and says so.
new_home restore
make_batch "$ROOT/restore/batch" s-a.mjs
cp -a -- "$HOME/improve/ux/drivers" "$ROOT/restore/old-snapshot"
mkdir -p -- "$ROOT/restore/stubs"
cat >"$ROOT/restore/stubs/mv" <<'STUB'
#!/usr/bin/env bash
# Fails once, on the rename of the copy into drivers. Every other mv is the real one.
if [[ ${!#} == "$FAIL_MV_TARGET" && -e $FAIL_MV_FLAG ]]; then
  rm -f -- "$FAIL_MV_FLAG"
  echo "mv stub: injected failure" >&2
  exit 1
fi
exec "$REAL_MV" "$@"
STUB
chmod 755 -- "$ROOT/restore/stubs/mv"
: >"$ROOT/restore/fail-flag"
PATH="$ROOT/restore/stubs:$PATH" REAL_MV="$REAL_MV" FAIL_MV_TARGET="$(ux_dir)/drivers" \
  FAIL_MV_FLAG="$ROOT/restore/fail-flag" "$INSTALL" "$ROOT/restore/batch" restore-b1 2>"$ROOT/err"
rc=$?
expect "restore: install exits 1" 1 "$rc"
expect_in "restore: the message says the old set was restored" "restored the old drivers directory" "$ROOT/err"
expect_exists "restore: the injected failure fired once" "$ROOT/restore/fail-flag" no
expect_same "restore: drivers holds the old set again" "$(ux_dir)/drivers" "$ROOT/restore/old-snapshot"
bak_dirs=("$(ux_dir)"/drivers.bak-*)
expect "restore: no backup remains" 0 "${#bak_dirs[@]}"
expect_exists "restore: the failed copy is kept for inspection" "$(ux_dir)/drivers.new-restore-b1/s-a.mjs" yes
expect_exists "restore: no record is written" "$(ux_dir)/install-record.tsv" no

# Case 6: a batch name that is not one path component is refused, and an existing copy is never removed.
new_home names
make_batch "$ROOT/names/batch" n-a.mjs
cp -a -- "$HOME/improve/ux/drivers" "$ROOT/names/old-snapshot"
"$INSTALL" "$ROOT/names/batch" "../escape" 2>"$ROOT/err"
rc=$?
expect "batch name: a name with a slash exits 1" 1 "$rc"
expect_in "batch name: the refusal names the rule" "not one path component" "$ROOT/err"
new_dirs=("$(ux_dir)"/drivers.new-*)
expect "batch name: no copy is made" 0 "${#new_dirs[@]}"
mkdir -- "$(ux_dir)/drivers.new-names-b1"
echo "left by an earlier run" >"$(ux_dir)/drivers.new-names-b1/keep.txt"
"$INSTALL" "$ROOT/names/batch" names-b1 2>"$ROOT/err"
rc=$?
expect "existing copy: install exits 1" 1 "$rc"
expect_in "existing copy: the refusal names the directory" "drivers.new-names-b1" "$ROOT/err"
expect_exists "existing copy: the directory is left as it was" "$(ux_dir)/drivers.new-names-b1/keep.txt" yes
expect_same "existing copy: drivers is untouched" "$(ux_dir)/drivers" "$ROOT/names/old-snapshot"

# Case 7: a batch whose driver imports a helper the batch lacks is refused before anything is written; a batch that
# holds the helper installs.
new_home helper
mkdir -p -- "$ROOT/helper/lacks"
printf "import { tap } from './helper.mjs';\n" >"$ROOT/helper/lacks/d-a.mjs"
seal "$ROOT/helper/lacks"
cp -a -- "$HOME/improve/ux/drivers" "$ROOT/helper/old-snapshot"
"$INSTALL" "$ROOT/helper/lacks" helper-b1 2>"$ROOT/err"
rc=$?
expect "missing helper: install exits 1" 1 "$rc"
expect_in "missing helper: stderr names the driver and its missing import" "d-a.mjs imports ./helper.mjs" "$ROOT/err"
expect_same "missing helper: drivers is untouched" "$(ux_dir)/drivers" "$ROOT/helper/old-snapshot"
expect_exists "missing helper: no copy is made" "$(ux_dir)/drivers.new-helper-b1" no
expect_exists "missing helper: no record is written" "$(ux_dir)/install-record.tsv" no

new_home helper-complete
mkdir -p -- "$ROOT/helper-complete/batch"
printf "import { tap } from './helper.mjs';\n" >"$ROOT/helper-complete/batch/d-a.mjs"
printf 'export const tap = 1;\n' >"$ROOT/helper-complete/batch/helper.mjs"
seal "$ROOT/helper-complete/batch"
"$INSTALL" "$ROOT/helper-complete/batch" helper-b2 >/dev/null 2>"$ROOT/err"
rc=$?
expect "complete batch: install exits 0" 0 "$rc"
expect_exists "complete batch: the helper is installed" "$(ux_dir)/drivers/helper.mjs" yes

if (( failures > 0 )); then
  printf '%d failure(s)\n' "$failures" >&2
  exit 1
fi
printf 'all driver batch install tests passed\n'
