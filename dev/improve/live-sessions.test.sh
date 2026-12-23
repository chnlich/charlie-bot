#!/usr/bin/env bash
# Runs live_sessions_record against a stub charliebot on PATH, so no live server is read. The stub serves a fixture
# tree in pages of two rows and fails one continuation page as each case says. Each case checks the record it writes,
# or the failure it names, and the calls the walk made: the record lists each session the tree lists, and the walk makes
# no `screenshots` call. The walk runs on the parallel path and, in one case, on the serial path (IMPROVE_LAUNCH_PARALLEL=0),
# which must give the same output.
#
#   dev/improve/live-sessions.test.sh
set -euo pipefail

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
MODULE=$SCRIPT_DIR/live-sessions.sh

TMP_ROOT=$(mktemp -d)
trap 'rm -rf -- "$TMP_ROOT"' EXIT
export HOME=$TMP_ROOT/home
export PATH=$HOME/bin:$PATH
export STUB_LOG=$TMP_ROOT/stub.log
export STUB_DIR=$TMP_ROOT/stub
export TREE_DIR=$TMP_ROOT/tree
mkdir -p -- "$HOME/bin" "$STUB_DIR" "$TREE_DIR"

# The stub charliebot. `session tree` serves the fixture page of the root and cursor it names. It fails the
# continuation page of $FAIL_ROOT as $FAIL_MODE says: `once` fails the first such call, `always` each such call, and
# `other` each such call with another error. `lost-once` and `lost-always` do the same with a lost answer, and
# `unavailable` fails every call with `server_unavailable`. The CLI prints a failure on stderr, and so does the stub. Any other
# command, `screenshots` included, is an error, so a walk that checked sessions one by one would fail its case.
cat >"$HOME/bin/charliebot" <<'EOF'
#!/usr/bin/env bash
printf '%s\n' "$*" >>"$STUB_LOG"
# error_body <message>: the body the CLI prints for a server rejection, with the message as `error.message`.
error_body() {
  printf '{"error": {"message": "%s", "blockers": ["%s"]}, "code": "server_error", "effect": "none"}\n' "$1" "$1" >&2
}
case "${1-}:${2-}" in
  session:tree)
    parent= cursor= fail=
    shift 2
    while (( $# > 0 )); do
      case $1 in
        --root) parent=$2; shift 2 ;;
        --cursor) cursor=$2; shift 2 ;;
        *) shift ;;
      esac
    done
    if [[ -n $cursor && $parent == "$FAIL_ROOT" ]]; then
      case $FAIL_MODE in
        once) if [[ ! -e $STUB_DIR/failed ]]; then : >"$STUB_DIR/failed"; fail=repaginate; fi ;;
        always) fail=repaginate ;;
        other) fail=other ;;
        lost-once) if [[ ! -e $STUB_DIR/failed ]]; then : >"$STUB_DIR/failed"; fail=outcome_unknown; fi ;;
        lost-always) fail=outcome_unknown ;;
      esac
    fi
    [[ $FAIL_MODE != unavailable ]] || fail=server_unavailable
    case $fail in
      repaginate) error_body 'task tree changed during pagination; refresh and re-paginate'; exit 1 ;;
      other) error_body 'malformed tree page cursor: \"p2\"'; exit 1 ;;
      outcome_unknown | server_unavailable)
        printf '{"error": "error sending request for url (http://stub)", "code": "%s", "effect": "none"}\n' "$fail" >&2
        exit 1
        ;;
    esac
    cat -- "$TREE_DIR/${parent:-roots}${cursor:+-$cursor}.json"
    ;;
  # The classifier's reading for the View-line check: CHECK_OUT is its output and CHECK_STATUS its exit, set by each case.
  screenshots:check)
    [[ -z ${CHECK_OUT-} ]] || printf '%s\n' "$CHECK_OUT"
    exit "${CHECK_STATUS-0}"
    ;;
  *)
    printf 'the walk ran an unexpected charliebot command: %s\n' "$*" >&2
    exit 1
    ;;
esac
EOF
chmod 755 -- "$HOME/bin/charliebot"

# The fixture tree: roots A and B on the first page and C on the second; A has children A1 and A2 on its first page
# and A3 on its second; C has child C1. B has no children.
cat >"$TREE_DIR/roots.json" <<'EOF'
{"items": [{"id": "A", "name": "Session A", "child_count": 3},
           {"id": "B", "name": "Session B", "child_count": 0}], "next_cursor": "p2"}
EOF
cat >"$TREE_DIR/roots-p2.json" <<'EOF'
{"items": [{"id": "C", "name": "Session C", "child_count": 1}], "next_cursor": null}
EOF
cat >"$TREE_DIR/A.json" <<'EOF'
{"items": [{"id": "A1", "name": "Session A1", "child_count": 0},
           {"id": "A2", "name": "Session A2", "child_count": 0}], "next_cursor": "p2"}
EOF
cat >"$TREE_DIR/A-p2.json" <<'EOF'
{"items": [{"id": "A3", "name": "Session A3", "child_count": 0}], "next_cursor": null}
EOF
cat >"$TREE_DIR/C.json" <<'EOF'
{"items": [{"id": "C1", "name": "Session C1", "child_count": 0}], "next_cursor": null}
EOF

ROOT_PAGE='session tree --include-archived --limit 500'
case_name=
exit_status=0

# Runs the walk and the record in a fresh shell under the launcher's `set -euo pipefail`, with IMPROVE_LAUNCH_PARALLEL set
# to $1 (1 for the parallel walk, 0 for the serial one) and the stub failing the continuation page of $2 as $3 says. The
# shell's status is in exit_status, its stderr in $TMP_ROOT/stderr, and the record in $TMP_ROOT/record.tsv when one is
# written. The walks the record made, from live_sessions_walks, are in $TMP_ROOT/record.tsv.walks, also on failure.
walk_fixture() {  # walk_fixture <switch value> <fail root> <fail mode>
  rm -f -- "$STUB_LOG" "$STUB_DIR/failed" "$TMP_ROOT/record.tsv" "$TMP_ROOT/record.tsv.walks"
  exit_status=0
  IMPROVE_LAUNCH_PARALLEL=$1 FAIL_ROOT=$2 FAIL_MODE=$3 \
    bash -c 'set -euo pipefail; source "$1"; status=0; live_sessions_record "$2" || status=$?
      printf "%s\n" "$live_sessions_walks" >"$2.walks"; exit "$status"' _ "$MODULE" \
    "$TMP_ROOT/record.tsv" 2>"$TMP_ROOT/stderr" || exit_status=$?
}

fail_case() {  # fail_case <what is wrong>
  printf 'FAIL %s: %s; stderr:\n' "$case_name" "$1" >&2
  cat -- "$TMP_ROOT/stderr" >&2
  exit 1
}

# The number of stub calls whose arguments are exactly $1.
calls_of() {
  awk -v want="$1" '$0 == want { n++ } END { print n + 0 }' "$STUB_LOG"
}

# A continuation page of A's children answers the re-paginate error once. The walk starts again from the roots with
# empty state, so the record lists each session once, in walk order, and the roots are listed on both walks. B has no
# children and is listed like the others.
check_repaginate_once_restarts_and_writes_record() {
  local want records
  case_name=repaginate-once
  walk_fixture 1 A once
  (( exit_status == 0 )) || fail_case "the walk exited $exit_status, want 0"
  want=$'A\tSession A\nB\tSession B\nC\tSession C\nA1\tSession A1\nA2\tSession A2\nA3\tSession A3\nC1\tSession C1'
  records=$(tail -n +2 -- "$TMP_ROOT/record.tsv")
  [[ $(head -n 1 -- "$TMP_ROOT/record.tsv") == read_at$'\t'* ]] \
    || fail_case "the record does not open with its read time"
  [[ $records == "$want" ]] || fail_case "the record holds the wrong sessions:
$records"
  if grep -q '^screenshots' -- "$STUB_LOG"; then fail_case "the walk checked a session with a screenshots call"; fi
  (( $(calls_of "$ROOT_PAGE") == 2 )) || fail_case "the roots were listed $(calls_of "$ROOT_PAGE") times, want 2"
  walks=$(cat -- "$TMP_ROOT/record.tsv.walks")
  (( walks == 2 )) || fail_case "the record made $walks walks, want 2"
  if ! grep -qF -- "restarting from the roots" "$TMP_ROOT/stderr"; then fail_case "the restart is not named"; fi
  printf 'ok %s: the walk restarts from the roots and writes the record\n' "$case_name"
}

# The continuation page answers the re-paginate error on every walk. After five walks the walk fails, naming the
# error and the attempt count, and writes no record.
check_repaginate_on_every_walk_fails_after_the_bound() {
  case_name=repaginate-always
  walk_fixture 1 A always
  (( exit_status == 1 )) || fail_case "the walk exited $exit_status, want 1"
  [[ ! -e $TMP_ROOT/record.tsv ]] || fail_case "a record was written"
  if ! grep -qF -- "the task tree changed during pagination on the last of" "$TMP_ROOT/stderr"; then
    fail_case "the failure does not name the error"
  fi
  if ! grep -qF -- "on the last of 5 walks" "$TMP_ROOT/stderr"; then
    fail_case "the failure does not name the attempt count"
  fi
  (( $(calls_of "$ROOT_PAGE") == 5 )) || fail_case "the roots were listed $(calls_of "$ROOT_PAGE") times, want 5"
  walks=$(cat -- "$TMP_ROOT/record.tsv.walks")
  (( walks == 5 )) || fail_case "the failed record made $walks walks, want 5"
  printf 'ok %s: five walks, then a failure that names the error and the count\n' "$case_name"
}

# Another error fails the walk at once, with the server's error in the failure text, and the roots are listed once.
check_other_error_fails_without_restart() {
  local walk_status=0
  case_name=other-error
  walk_fixture 1 A other
  (( exit_status == 1 )) || fail_case "the walk exited $exit_status, want 1"
  [[ ! -e $TMP_ROOT/record.tsv ]] || fail_case "a record was written"
  if ! grep -qF -- "charliebot session tree failed; no record was written" "$TMP_ROOT/stderr"; then
    fail_case "the failure is not named"
  fi
  if ! grep -qF -- "malformed tree page cursor" "$TMP_ROOT/stderr"; then
    fail_case "the server's error is not in the failure text"
  fi
  if grep -qF -- "restarting from the roots" "$TMP_ROOT/stderr"; then fail_case "the walk restarted"; fi
  (( $(calls_of "$ROOT_PAGE") == 1 )) || fail_case "the roots were listed $(calls_of "$ROOT_PAGE") times, want 1"
  FAIL_ROOT=A FAIL_MODE=other bash -c '
    set -uo pipefail
    source "$1"
    declare -a walked=()
    live_sessions_walk walked
  ' _ "$MODULE" 2>"$TMP_ROOT/walk.stderr" || walk_status=$?
  (( walk_status == 1 )) || fail_case "the other error returned walk status $walk_status, want 1"
  printf 'ok %s: another error fails at once, with no restart\n' "$case_name"
}

# A lost answer restarts the walk as the re-paginate error does, on both walks: one lost answer gives the complete list
# once, a lost answer on every walk ends the record with its name, and server_unavailable ends it after one call.
check_lost_answer_restarts_and_server_unavailable_does_not() {
  local switch want
  want=$'A\tSession A\nB\tSession B\nC\tSession C\nA1\tSession A1\nA2\tSession A2\nA3\tSession A3\nC1\tSession C1'
  for switch in 1 0; do
    case_name="lost-once (IMPROVE_LAUNCH_PARALLEL=$switch)"
    walk_fixture "$switch" A lost-once
    (( exit_status == 0 )) || fail_case "the walk exited $exit_status, want 0"
    [[ $(tail -n +2 -- "$TMP_ROOT/record.tsv") == "$want" ]] || fail_case "the record holds the wrong sessions"

    case_name="lost-always (IMPROVE_LAUNCH_PARALLEL=$switch)"
    walk_fixture "$switch" A lost-always
    (( exit_status == 1 )) || fail_case "the walk exited $exit_status, want 1"
    [[ ! -e $TMP_ROOT/record.tsv ]] || fail_case "a record was written"
    grep -qF -- 'outcome_unknown, effect none) on the last of 5 walks' "$TMP_ROOT/stderr" \
      || fail_case "the reason is not named"

    case_name="server-unavailable (IMPROVE_LAUNCH_PARALLEL=$switch)"
    walk_fixture "$switch" none unavailable
    (( exit_status == 1 )) || fail_case "the walk exited $exit_status, want 1"
    (( $(wc -l <"$STUB_LOG") == 1 )) || fail_case "the tree was read $(wc -l <"$STUB_LOG") times, want 1"
  done
  printf 'ok lost-answer: the walk restarts within its bound, and server_unavailable ends it at once\n'
}

# The serial walk writes the parallel walk's record of the fixture tree, so the switch changes no output. The failure
# paths are checked on the parallel walk above, and the failed parallel worker is checked in launch-parallel.test.sh.
check_serial_walk_matches_parallel_walk() {
  case_name=serial-walk-matches-parallel-walk
  walk_fixture 1 none none
  (( exit_status == 0 )) || fail_case "the parallel walk exited $exit_status, want 0"
  tail -n +2 -- "$TMP_ROOT/record.tsv" >"$TMP_ROOT/record.parallel"
  walk_fixture 0 none none
  (( exit_status == 0 )) || fail_case "the serial walk exited $exit_status, want 0"
  cmp -s -- "$TMP_ROOT/record.parallel" <(tail -n +2 -- "$TMP_ROOT/record.tsv") \
    || fail_case "the serial walk's record differs from the parallel walk's"
  printf 'ok %s: the serial walk writes the same record\n' "$case_name"
}

# live_session_view_lines selects each View line, marked or not, with its leading and trailing space shed as the
# landing's parser sheds it, and no other line. The record check judges each selected line, and the resolver refuses a
# value that is not a path and query, so a scheme-and-host value is selected too.
check_view_lines_select_each_view_line() {
  local selected want
  case_name=view-lines-select-each-view-line
  printf '%s\n' 'Demo: a.png' 'View: /?session' 'View: /plans' 'View (not-found): /?session=abc' 'View: /?session=' \
    'View:   /?session=x  ' 'View: /?%73ession=abc' '  View: /?session=known' '  View (not-found): /?session=gone' \
    'View: /sessions/abc/events' 'View: /sessions/abc/events?tab=x' 'View (not-found): /sessions/gone/events' \
    'View: https://view.example.invalid/host-auth' \
    >"$TMP_ROOT/body.md"
  selected=$(bash -c 'set -euo pipefail; source "$1"; live_session_view_lines "$2"' _ "$MODULE" \
    "$TMP_ROOT/body.md") || {
    printf 'FAIL %s: the selector exited non-zero\n' "$case_name" >&2
    exit 1
  }
  want=$(printf '%s\n' 'View: /?session' 'View: /plans' 'View (not-found): /?session=abc' 'View: /?session=' \
    'View:   /?session=x' 'View: /?%73ession=abc' 'View: /?session=known' 'View (not-found): /?session=gone' \
    'View: /sessions/abc/events' 'View: /sessions/abc/events?tab=x' 'View (not-found): /sessions/gone/events' \
    'View: https://view.example.invalid/host-auth')
  if [[ $selected != "$want" ]]; then
    printf 'FAIL %s: the selector printed [%s], want [%s]\n' "$case_name" "$selected" "$want" >&2
    exit 1
  fi
  printf 'ok %s: each View line is selected, a scheme-and-host value included\n' "$case_name"
}

# web_change <changed paths file> <confirm>: live_sessions_web_change's output and exit, run as the callers run it.
web_change() {
  bash -c 'set -euo pipefail; source "$1"; live_sessions_web_change "$2" origin/main HEAD "$3"' _ "$MODULE" "$1" "$2"
}

# A protected path that alters no page is no web page change for the View lines: its screenshot step is pr-merge's.
check_protected_path_without_a_page_is_no_web_change() {
  case_name='a protected path without a page is no web change for the View lines'
  local changed=$TMP_ROOT/changed.txt out
  printf 'dev/improve/web-evidence.sh\n' >"$changed"
  out=$(CHECK_STATUS=3 CHECK_OUT=$'protected path: 1 path(s)\ndev/improve/web-evidence.sh' web_change "$changed" 0)
  [[ -z $out ]] || { printf 'FAIL %s: printed %s\n' "$case_name" "$out" >&2; exit 1; }
  printf 'ok %s: no View line is judged\n' "$case_name"
}

# A logging-only change needs no View line when the caller confirms it, and is a web change without the confirmation.
check_logging_only_confirmation_exempts_the_view_lines() {
  case_name='a logging-only change needs the confirmation to skip the View lines'
  local changed=$TMP_ROOT/changed.txt out
  printf 'web/app.js\n' >"$changed"
  out=$(CHECK_STATUS=0 CHECK_OUT='logging-only web page change: 1 path(s), which needs no screenshots' \
    web_change "$changed" 1)
  [[ -z $out ]] || { printf 'FAIL %s: confirmed, printed %s\n' "$case_name" "$out" >&2; exit 1; }
  out=$(CHECK_STATUS=1 CHECK_OUT='the changed paths alter a web page, so this check needs --dir' web_change "$changed" 0)
  [[ $out == web ]] || { printf 'FAIL %s: unconfirmed, printed %s\n' "$case_name" "$out" >&2; exit 1; }
  printf 'ok %s: the confirmation exempts it, and without it the change is judged\n' "$case_name"
}

check_repaginate_once_restarts_and_writes_record
check_repaginate_on_every_walk_fails_after_the_bound
check_other_error_fails_without_restart
check_lost_answer_restarts_and_server_unavailable_does_not
check_serial_walk_matches_parallel_walk
check_view_lines_select_each_view_line
check_protected_path_without_a_page_is_no_web_change
check_logging_only_confirmation_exempts_the_view_lines
