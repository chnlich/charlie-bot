#!/usr/bin/env bash
# Runs open_task_ids against a stub charliebot on PATH, so no live server is read. The stub serves a fixture tree and
# fails a page as each case says. Each case runs on the parallel walk and on the serial walk (IMPROVE_LAUNCH_PARALLEL=0).
#
#   dev/improve/open-tasks.test.sh
set -euo pipefail

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
MODULE=$SCRIPT_DIR/open-tasks.sh

TMP_ROOT=$(mktemp -d)
trap 'rm -rf -- "$TMP_ROOT"' EXIT
export PATH=$TMP_ROOT/bin:$PATH
export STUB_LOG=$TMP_ROOT/stub.log
export TREE_DIR=$TMP_ROOT/tree
mkdir -p -- "$TMP_ROOT/bin" "$TREE_DIR"

# The stub charliebot. FAIL_MODE says which `session tree` calls fail: `six` the first six continuation pages of A with
# the re-paginate error, `lost-always` each continuation page of A with a lost answer, `unavailable` each call. The
# failure bodies are the CLI's, on stderr.
cat >"$TMP_ROOT/bin/charliebot" <<'STUB'
#!/usr/bin/env bash
printf '%s\n' "$*" >>"$STUB_LOG"
parent= cursor=
shift 2
while (( $# > 0 )); do
  case $1 in
    --root) parent=$2; shift 2 ;;
    --cursor) cursor=$2; shift 2 ;;
    *) shift ;;
  esac
done
fail() {  # fail <error> <code>
  printf '{"error": %s, "code": "%s", "effect": "none"}\n' "$1" "$2" >&2
  exit 1
}
if [[ $parent == A && -n $cursor ]]; then
  case $FAIL_MODE in
    six)
      echo >>"$TREE_DIR/failed"
      (( $(wc -l <"$TREE_DIR/failed") > 6 )) \
        || fail '{"message": "task tree changed during pagination; refresh and re-paginate"}' server_error
      ;;
    lost-always) fail '"no answer"' outcome_unknown ;;
  esac
fi
[[ $FAIL_MODE != unavailable ]] || fail '"no server"' server_unavailable
cat -- "$TREE_DIR/${parent:-roots}${cursor:+-$cursor}.json"
STUB
chmod 755 -- "$TMP_ROOT/bin/charliebot"

# page <file> <next cursor> <id> <open descendant count>: one fixture page of one open task.
page() {
  printf '{"items": [{"id": "%s", "task_state": "open", "open_descendant_count": %s}], "next_cursor": %s}\n' \
    "$3" "$4" "$2" >"$TREE_DIR/$1.json"
}
page roots '"p2"' A 2
page roots-p2 null B 1
page A '"p2"' A1 0
page A-p2 null A2 0
page B null B1 0

# read_ids <switch value> <fail mode>: run open_task_ids with the waits between tries cut in the sourced file; leave its
# exit, stdout and stderr in status, out and err.
read_ids() {
  rm -f -- "$STUB_LOG" "$TREE_DIR/failed"
  status=0
  IMPROVE_LAUNCH_PARALLEL=$1 FAIL_MODE=$2 bash -c 'set -euo pipefail; source "$1"
    TREE_READ_PAUSE_SECONDS=0.1 TREE_READ_SPAN_SECONDS=1; open_task_ids' _ "$MODULE" \
    >"$TMP_ROOT/out" 2>"$TMP_ROOT/err" || status=$?
  out=$(<"$TMP_ROOT/out")
  err=$(<"$TMP_ROOT/err")
}

fail_case() {  # fail_case <what is wrong>
  printf 'FAIL %s (IMPROVE_LAUNCH_PARALLEL=%s): %s; stderr:\n%s\n' "$case_name" "$switch" "$1" "$err" >&2
  exit 1
}

for switch in 1 0; do
  case_name=six-refusals
  read_ids "$switch" six
  (( status == 0 )) || fail_case "exit $status, want 0"
  [[ $out == $'A\nB\nA1\nA2\nB1' ]] || fail_case "wrong ids: $out"
  # Two pages of the roots, one of B, and seven tries of A's two pages.
  (( $(wc -l <"$STUB_LOG") == 17 )) || fail_case "the tree was read $(wc -l <"$STUB_LOG") times, want 17"

  case_name=lost-always
  read_ids "$switch" lost-always
  (( status == 1 )) || fail_case "exit $status, want 1"
  [[ -z $out ]] || fail_case "a partial walk printed ids: $out"
  grep -qE -- 'outcome_unknown, effect none\).* the listing of A failed on all [0-9]+ tries' <<<"$err" \
    || fail_case "the reason, the parent and the tries are not named"

  case_name=server-unavailable
  read_ids "$switch" unavailable
  (( status == 1 )) || fail_case "exit $status, want 1"
  (( $(wc -l <"$STUB_LOG") == 1 )) || fail_case "the tree was read $(wc -l <"$STUB_LOG") times, want 1"
done
printf 'ok: a failed listing is read again within its bound, and server_unavailable ends the walk at once\n'
