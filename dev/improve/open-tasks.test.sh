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

# The stub charliebot. FAIL_MODE says which `session tree` calls fail: `lost-once` the first continuation page,
# `lost-always` each continuation page, `unavailable` each call. The failure bodies are the CLI's, on stderr.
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
fail() {  # fail <code>
  printf '{"error": "error sending request for url (http://stub)", "code": "%s", "effect": "none"}\n' "$1" >&2
  exit 1
}
case $FAIL_MODE in
  lost-once) if [[ -n $cursor && ! -e $TREE_DIR/failed ]]; then : >"$TREE_DIR/failed"; fail outcome_unknown; fi ;;
  lost-always) [[ -z $cursor ]] || fail outcome_unknown ;;
  unavailable) fail server_unavailable ;;
esac
cat -- "$TREE_DIR/${parent:-roots}${cursor:+-$cursor}.json"
STUB
chmod 755 -- "$TMP_ROOT/bin/charliebot"

cat >"$TREE_DIR/roots.json" <<'EOF2'
{"items": [{"id": "A", "task_state": "open", "open_descendant_count": 1}], "next_cursor": "p2"}
EOF2
cat >"$TREE_DIR/roots-p2.json" <<'EOF2'
{"items": [{"id": "B", "task_state": "open", "open_descendant_count": 0}], "next_cursor": null}
EOF2
cat >"$TREE_DIR/A.json" <<'EOF2'
{"items": [{"id": "A1", "task_state": "open", "open_descendant_count": 0}], "next_cursor": null}
EOF2

# read_ids <switch value> <fail mode>: run open_task_ids; leave its exit, stdout and stderr in status, out and err.
read_ids() {
  rm -f -- "$STUB_LOG" "$TREE_DIR/failed"
  status=0
  IMPROVE_LAUNCH_PARALLEL=$1 FAIL_MODE=$2 bash -c 'set -euo pipefail; source "$1"; open_task_ids' _ "$MODULE" \
    >"$TMP_ROOT/out" 2>"$TMP_ROOT/err" || status=$?
  out=$(<"$TMP_ROOT/out")
  err=$(<"$TMP_ROOT/err")
}

fail_case() {  # fail_case <what is wrong>
  printf 'FAIL %s (IMPROVE_LAUNCH_PARALLEL=%s): %s; stderr:\n%s\n' "$case_name" "$switch" "$1" "$err" >&2
  exit 1
}

for switch in 1 0; do
  case_name=lost-once
  read_ids "$switch" lost-once
  (( status == 0 )) || fail_case "exit $status, want 0"
  [[ $out == $'A\nB\nA1' ]] || fail_case "wrong ids: $out"

  case_name=lost-always
  read_ids "$switch" lost-always
  (( status == 1 )) || fail_case "exit $status, want 1"
  [[ -z $out ]] || fail_case "a partial walk printed ids: $out"
  grep -qF -- 'outcome_unknown, effect none) on the last of 5 walks' <<<"$err" || fail_case "the reason is not named"

  case_name=server-unavailable
  read_ids "$switch" unavailable
  (( status == 1 )) || fail_case "exit $status, want 1"
  (( $(wc -l <"$STUB_LOG") == 1 )) || fail_case "the tree was read $(wc -l <"$STUB_LOG") times, want 1"
done
printf 'ok: a lost answer restarts the walk within its bound, and server_unavailable ends it at once\n'
