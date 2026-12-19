#!/usr/bin/env bash
# Runs the launch's live record step (launch-live-record.sh) and its step stamps (launch-steps.sh) with a stub
# live_sessions_record, so no live server is read. Each case checks one behavior: a stamp line names its step, its
# times and the walks the record made, and holds no other argument; the step's stamp covers the record's time; a failed
# record prints its failure text, and the round still starts; and a stamp that cannot be written stops the launch with
# its text.
#
#   dev/improve/launch-live-record.test.sh
set -euo pipefail

KIT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
TMP_ROOT=$(mktemp -d)
trap 'rm -rf -- "$TMP_ROOT"' EXIT
export STDERR_PREFIX=test-launch
export TMPDIR=$TMP_ROOT

source "$KIT_DIR/launch-steps.sh"
source "$KIT_DIR/launch-live-record.sh"

fail() {
  printf 'launch-live-record test %s: %s\n' "$CASE" "$*" >&2
  exit 1
}

# The stub record. STUB_MODE says what it does: `ok` writes the file; `slow` writes it after 1 s; `fail` writes a
# message to its stderr and returns 2. STUB_WALKS is the walk count it reports, 1 when unset.
live_sessions_record() {
  live_sessions_walks=${STUB_WALKS:-1}
  case ${STUB_MODE:-ok} in
    ok) printf 'read_at\t2026-12-17T00:00:00Z\n' >"$1" ;;
    slow)
      sleep 1
      printf 'read_at\t2026-12-17T00:00:00Z\n' >"$1"
      ;;
    fail)
      printf 'live sessions: stub failure\n' >&2
      return 2
      ;;
  esac
}

# new_case_dirs: a fresh payload and failure directory for one case, named in payload and failure.
new_case_dirs() {
  payload=$(mktemp -d "$TMP_ROOT/payload.XXXX")
  failure=$(mktemp -d "$TMP_ROOT/failure.XXXX")
}

# The stamp line of the record: one tab-separated line with the step, the start and end in UTC, the seconds to the
# millisecond, the load average at the start, and the walks the record made. The walk count is the only field after
# load5, so no argument of the step reaches the log.
CASE=stamp-line-names-the-record-and-its-times-and-walks
new_case_dirs
STUB_MODE=slow STUB_WALKS=3
launch_live_record "$payload" "$failure"
[[ -e $payload/live-sessions.tsv ]] || fail "no record was written"
line=$(cat -- "$payload/launch-steps.log")
line_re="^live-sessions"$'\t'"start=[0-9T:.-]+Z"$'\t'"end=[0-9T:.-]+Z"$'\t'"seconds=[0-9]+\.[0-9]{3}"
line_re+=$'\t'"load5=[0-9.]+"$'\t'"walks=3$"
[[ $line =~ $line_re ]] || fail "the stamp line is not the expected form: $line"
seconds=${line#*seconds=}
seconds=${seconds%%	*}
(( ${seconds%.*} >= 1 )) || fail "the stamp covers $seconds s, but the record took 1 s"
printf 'ok %s\n' "$CASE"

# A failed record prints its failure text and the notice that no record was sent; the function returns 0, so the round
# starts. The step's stamp is still written.
CASE=failed-record-names-the-failure-and-the-round-starts
new_case_dirs
STUB_MODE=fail
out=$TMP_ROOT/record.out
launch_live_record "$payload" "$failure" >"$out" 2>&1 || fail "the record returned $?, want 0 so the round starts"
grep -qF -- "live sessions: stub failure" "$out" || fail "the failure text is not printed: $(cat -- "$out")"
grep -qF -- "test-launch no live sessions record was sent for this round; the failure text is in" "$out" \
  || fail "the notice is not printed: $(cat -- "$out")"
[[ ! -e $payload/live-sessions.tsv ]] || fail "a record was written after a failed read"
grep -qE '^live-sessions	start=' "$payload/launch-steps.log" || fail "the failed record's stamp is missing"
printf 'ok %s\n' "$CASE"

# A stamp that cannot be written stops the launch with its text, whatever the record did: the log is a directory, so
# the record's stamp cannot be appended, and the launcher's set -e ends the launch with status 1.
CASE=unwritable-stamp-stops-the-launch-with-its-text
new_case_dirs
mkdir -- "$payload/launch-steps.log"
STUB_MODE=ok
status=0
# A new bash runs the launch's shell: a subshell of an `||` list would not take set -e.
bash -c '
  set -euo pipefail
  source "$1"
  source "$2"
  live_sessions_record() { live_sessions_walks=1; printf "read_at\t2026-12-17T00:00:00Z\n" >"$1"; }
  launch_live_record "$3" "$4"
  printf "reached the end\n"
' _ "$KIT_DIR/launch-steps.sh" "$KIT_DIR/launch-live-record.sh" "$payload" "$failure" 2>"$TMP_ROOT/err" || status=$?
(( status == 1 )) || fail "the launch exited $status, want 1"
grep -qF -- "cannot write the step stamp of live-sessions to $payload/launch-steps.log" "$TMP_ROOT/err" \
  || fail "the stamp's text is not printed: $(cat -- "$TMP_ROOT/err")"
printf 'ok %s\n' "$CASE"
