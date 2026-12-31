#!/usr/bin/env bash
# The evidence copy (evidence-copy.sh) on fixture trees. A fake ssh runs each remote command in a fake remote home, as
# ssh's remote shell would, and logs it. A fake rsync logs the names of each transfer, stops with status 124 at the name
# that a case sets (the status a copy's limit leaves), and otherwise runs the real rsync. The cases cover the order of
# the copy (the rounds before the root's files), the size test of an archive, the resume of a partial archive, the
# settling of a closed round, and the line that a stop by the limit prints.
#
#   dev/improve/evidence-copy.test.sh
set -euo pipefail

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)
REAL_RSYNC=$(command -v rsync) || {
  printf 'evidence-copy test: rsync is not on PATH\n' >&2
  exit 1
}
TMP_ROOT=$(mktemp -d /tmp/evidence-copy.XXXXXX)
trap 'rm -rf -- "$TMP_ROOT"' EXIT

test_fail() {
  printf 'evidence-copy test: %s\n' "$*" >&2
  exit 1
}

BIN=$TMP_ROOT/bin
mkdir -p -- "$BIN"
cat >"$BIN/ssh" <<'EOF'
#!/usr/bin/env bash
# Fake ssh: log the remote command, then run it in the fake remote home, where a login session starts.
set -euo pipefail
while [[ $1 == -* ]]; do
  if [[ $1 == -o ]]; then
    shift
  fi
  shift
done
shift
printf 'ssh: %s\n' "$*" >>"$EVIDENCE_TEST_LOG"
cd -- "$EVIDENCE_TEST_REMOTE_HOME"
HOME=$EVIDENCE_TEST_REMOTE_HOME exec bash -c "$*"
EOF
cat >"$BIN/rsync" <<'EOF'
#!/usr/bin/env bash
# Fake rsync: log the names of the transfer, stop with 124 at the stop name, else run the real rsync. The remote side
# runs `rsync --server` through the same PATH, which runs the real rsync unlogged.
set -euo pipefail
for arg in "$@"; do
  if [[ $arg == --server ]]; then
    exec "$EVIDENCE_TEST_REAL_RSYNC" "$@"
  fi
  if [[ $arg == --files-from=* ]]; then
    names=${arg#--files-from=}
  fi
done
list=()
while IFS= read -r -d '' name; do
  list+=("$name")
done <"$names"
printf 'rsync: %s\n' "${list[*]}" >>"$EVIDENCE_TEST_LOG"
for name in "${list[@]}"; do
  if [[ -n ${EVIDENCE_TEST_STOP_NAME-} && $name == "$EVIDENCE_TEST_STOP_NAME" ]]; then
    exit 124
  fi
done
exec "$EVIDENCE_TEST_REAL_RSYNC" "$@"
EOF
chmod +x "$BIN/ssh" "$BIN/rsync"
export PATH=$BIN:$PATH
export EVIDENCE_TEST_REAL_RSYNC=$REAL_RSYNC

source "$SCRIPT_DIR/evidence-copy.sh"

# new_case <name>: make the case's remote evidence root, local evidence root and work directory, and set the names the
# helpers read.
new_case() {
  CASE_DIR=$TMP_ROOT/$1
  REMOTE_ROOT=$CASE_DIR/remote/improve/perf/evidence
  LOCAL_ROOT=$CASE_DIR/local/improve/perf/evidence
  CALLS=$CASE_DIR/calls
  STOP_NAME=
  mkdir -p -- "$REMOTE_ROOT" "$LOCAL_ROOT"
  : >"$CALLS"
}

# copy_run: one evidence_copy_run of the case's trees, with a fresh work directory. The status is returned, not raised.
copy_run() {
  local status=0
  rm -rf -- "$CASE_DIR/work"
  mkdir -p -- "$CASE_DIR/work"
  (
    export EVIDENCE_TEST_LOG=$CALLS EVIDENCE_TEST_REMOTE_HOME=$CASE_DIR/remote EVIDENCE_TEST_STOP_NAME=$STOP_NAME
    evidence_copy_run host3 '$HOME/improve/perf/evidence' "$LOCAL_ROOT" "$CASE_DIR/work" 3 0 ''
  ) || status=$?
  return "$status"
}

# text_file <path> <bytes>: a file of the given size, with text content that a partial copy can prefix. The builtins
# write it, so a case's time goes to the copy.
text_file() {
  mkdir -p -- "$(dirname -- "$1")"
  printf -v TEXT '%s ' {1..400}
  printf '%.*s' "$2" "$TEXT" >"$1"
}

# line_of <text> <file>: the number of the file's first line that holds the text.
line_of() {
  grep -n -m1 -F -- "$1" "$2" | cut -d: -f1 || true
}

# case_round_before_root: the round's transfer runs before the root's, so a stop at the root leaves the round whole.
case_round_before_root() {
  new_case round_before_root
  text_file "$REMOTE_ROOT/root.tar" 40
  text_file "$REMOTE_ROOT/20261218T0100Z/a.log" 50
  text_file "$REMOTE_ROOT/20261218T0100Z/launch-steps.log" 20
  STOP_NAME=root.tar
  local status=0
  copy_run || status=$?
  [[ $status == 124 ]] || test_fail "round before root: the copy exited $status, not 124"
  local round_line root_line
  round_line=$(line_of '20261218T0100Z/a.log' "$CALLS")
  root_line=$(line_of 'rsync: root.tar' "$CALLS")
  [[ -n $round_line && -n $root_line ]] || test_fail "round before root: a transfer is missing from $CALLS"
  (( round_line < root_line )) || test_fail "round before root: the root's transfer ran before the round's"
  grep -qxF -- 20261218T0100Z "$LOCAL_ROOT/.copy-state" || test_fail "round before root: the round is not settled"
  cmp -s -- "$REMOTE_ROOT/20261218T0100Z/a.log" "$LOCAL_ROOT/20261218T0100Z/a.log" \
    || test_fail "round before root: the round's file differs from the host's"
}

# case_archives: an archive of the host's size is not sent again, and a partial one resumes in place to the source.
case_archives() {
  new_case archives
  text_file "$REMOTE_ROOT/same.tar" 100
  text_file "$REMOTE_ROOT/part.tar" 300
  cp -- "$REMOTE_ROOT/same.tar" "$LOCAL_ROOT/same.tar"
  head -c 100 -- "$REMOTE_ROOT/part.tar" >"$LOCAL_ROOT/part.tar"
  local inode status=0
  inode=$(stat -c %i -- "$LOCAL_ROOT/part.tar")
  copy_run || status=$?
  [[ $status == 0 ]] || test_fail "archives: the copy exited $status"
  if grep -qF -- 'same.tar' "$CALLS"; then
    test_fail "archives: the archive of the host's size was sent: $(<"$CALLS")"
  fi
  [[ $(grep -c -F -- 'rsync: part.tar' "$CALLS") == 1 ]] \
    || test_fail "archives: the partial archive was not sent exactly once"
  [[ $(stat -c %i -- "$LOCAL_ROOT/part.tar") == "$inode" ]] \
    || test_fail "archives: the partial archive was rewritten rather than resumed"
  cmp -s -- "$REMOTE_ROOT/part.tar" "$LOCAL_ROOT/part.tar" \
    || test_fail "archives: the partial archive is not equal to the source"
}

# case_settled_round: a round the index settles is not listed on the next copy, while a newer round that is still open
# is listed and not settled. The index holds the settled round as an earlier launch left it (case_round_before_root
# shows the launch that settles it).
case_settled_round() {
  new_case settled_round
  text_file "$REMOTE_ROOT/20261218T0100Z/a.log" 50
  text_file "$REMOTE_ROOT/20261218T0100Z/launch-steps.log" 20
  text_file "$REMOTE_ROOT/20261218T0200Z/a.log" 30
  printf '%s\n' 20261218T0100Z >"$LOCAL_ROOT/.copy-state"
  copy_run || test_fail "settled round: the copy failed"
  if grep -qF -- 'find 20261218T0100Z ' "$CALLS"; then
    test_fail "settled round: the settled round was listed again"
  fi
  grep -qF -- 'find 20261218T0200Z ' "$CALLS" || test_fail "settled round: the open round was not listed"
  if grep -qxF -- 20261218T0200Z "$LOCAL_ROOT/.copy-state"; then
    test_fail "settled round: the open round was settled"
  fi
}

# case_second_form_round: a closed round of the minute form and a later round of the same minute in the second form.
# The copy treats the second-form round as the newest, so the open one stays unsettled, and it brings both.
case_second_form_round() {
  new_case second_form_round
  text_file "$REMOTE_ROOT/20261218T0100Z/a.log" 50
  text_file "$REMOTE_ROOT/20261218T0100Z/launch-steps.log" 20
  text_file "$REMOTE_ROOT/20261218T010017Z/a.log" 30
  text_file "$REMOTE_ROOT/20261218T010017Z/report.md" 40
  copy_run || test_fail "second form round: the copy failed"
  cmp -s -- "$REMOTE_ROOT/20261218T0100Z/a.log" "$LOCAL_ROOT/20261218T0100Z/a.log" \
    || test_fail "second form round: the minute-form round's file differs from the host's"
  cmp -s -- "$REMOTE_ROOT/20261218T010017Z/report.md" "$LOCAL_ROOT/20261218T010017Z/report.md" \
    || test_fail "second form round: the second-form round's file differs from the host's"
  grep -qxF -- 20261218T0100Z "$LOCAL_ROOT/.copy-state" \
    || test_fail "second form round: the closed minute-form round is not settled"
  if grep -qxF -- 20261218T010017Z "$LOCAL_ROOT/.copy-state"; then
    test_fail "second form round: the open newest round was settled"
  fi
}

# case_cap_line: a stop at the root's files names the step and what is left, on one line.
case_cap_line() {
  new_case cap_line
  text_file "$REMOTE_ROOT/root.tar" 300
  head -c 100 -- "$REMOTE_ROOT/root.tar" >"$LOCAL_ROOT/root.tar"
  text_file "$REMOTE_ROOT/20261218T0100Z/a.log" 50
  text_file "$REMOTE_ROOT/20261218T0100Z/launch-steps.log" 20
  mkdir -p -- "$CASE_DIR/tmp"
  (
    export EVIDENCE_TEST_LOG=$CALLS EVIDENCE_TEST_REMOTE_HOME=$CASE_DIR/remote EVIDENCE_TEST_STOP_NAME=root.tar
    direction=perf
    HOME_DIR=$CASE_DIR/local
    REMOTE_HOST=host3
    SCRIPT_DIR=$SCRIPT_DIR
    STDERR_PREFIX='[test]'
    TEMP_ROOT=$CASE_DIR/tmp
    EVIDENCE_SSH_ATTEMPTS=3
    EVIDENCE_SSH_PAUSE_SECONDS=0
    evidence_age_hours=
    copy_evidence 60 2>"$CASE_DIR/err"
  )
  local expected="[test] the evidence copy stopped (status 124) while sending the root's files: "
  expected+="the copy's 60 s limit ended it; left: 1 files, 200 bytes; the next launch copies the rest"
  [[ $(<"$CASE_DIR/err") == "$expected" ]] \
    || test_fail "cap line: got '$(<"$CASE_DIR/err")', want '$expected'"
}

case_round_before_root
case_archives
case_settled_round
case_second_form_round
case_cap_line
printf 'evidence-copy test: ok\n'
