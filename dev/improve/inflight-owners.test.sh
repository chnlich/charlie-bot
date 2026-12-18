#!/usr/bin/env bash
# Runs the owner lookup of inflight-owners.sh against a fixture task store of many sessions, on the parallel path and on
# the serial path. A stub charliebot serves the task tree from the fixture's rows. The closed sessions are unreadable to
# this user, so a lookup that opened them would refuse. The lookup reads the open tasks only, so it succeeds, and each
# candidate takes the state that the open tasks and the tags give it.
#
#   dev/improve/inflight-owners.test.sh
set -euo pipefail

KIT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
TMP_ROOT=$(mktemp -d)
TMP_ROOT=$(cd -- "$TMP_ROOT" && pwd -P)
# An unreadable session directory is restored before the removal, so the removal can list it.
trap 'chmod -R u+rwx -- "$TMP_ROOT"; rm -rf -- "$TMP_ROOT"' EXIT

# The fixture makes session directories unreadable, which a root user reads anyway.
(( $(id -u) != 0 )) || {
  printf 'inflight-owners test: run as a non-root user; the fixture makes session directories unreadable\n' >&2
  exit 1
}

export CHARLIEBOT_HOME=$TMP_ROOT/home
ROWS=$CHARLIEBOT_HOME/tree-rows.ndjson
mkdir -p -- "$TMP_ROOT/bin" "$CHARLIEBOT_HOME/sessions"
: >"$ROWS"

# The stub charliebot answers `session tree`: the rows of $CHARLIEBOT_HOME/tree-rows.ndjson beneath --root, as the
# server lists them, and it refuses any other call. STUB_TREE=silent makes it answer nothing; STUB_TREE=down makes it
# fail as an unreachable server does.
cat >"$TMP_ROOT/bin/charliebot" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
[[ $1 == session && $2 == tree ]] || { printf 'charliebot stub: unexpected call: %s\n' "$*" >&2; exit 2; }
case ${STUB_TREE:-} in
  silent) exit 0 ;;
  down) printf 'charliebot: the server is unreachable\n' >&2; exit 1 ;;
esac
parent=
prev=
for arg in "$@"; do
  [[ $prev != --root ]] || parent=$arg
  prev=$arg
done
jq -s --arg parent "$parent" '{items: [.[] | select(.parent == $parent) | del(.parent)], next_cursor: null}' \
  "$CHARLIEBOT_HOME/tree-rows.ndjson"
EOF
chmod +x "$TMP_ROOT/bin/charliebot"
export PATH=$TMP_ROOT/bin:$PATH

# session <id> <parent> <task state> <open descendant count>: a session with its row in the tree and its lifecycle log.
session() {
  local dir=$CHARLIEBOT_HOME/sessions/$1
  mkdir -p -- "$dir/data"
  printf '{"id": "%s"}\n' "$1" >"$dir/metadata.json"
  printf '{"id": "1", "type": "task_created"}\n' >"$dir/data/chat_events.jsonl"
  if [[ $3 == closed ]]; then
    printf '{"id": "2", "type": "task_closed"}\n' >>"$dir/data/chat_events.jsonl"
  fi
  printf '{"id": "%s", "parent": "%s", "task_state": "%s", "child_count": 0, "open_descendant_count": %s}\n' \
    "$1" "$2" "$3" "$4" >>"$ROWS"
}

# run <session id> <tag> <worktree>: the session's run record, whose name starts with the tag and names the worktree.
run() {
  local dir=$CHARLIEBOT_HOME/sessions/$1/data/runs/$2-run
  mkdir -p -- "$dir"
  printf '{"id": "%s-run", "worktree_path": "%s"}\n' "$2" "$3" >"$dir/metadata.json"
}

WT=$TMP_ROOT/worktrees
OPEN=$WT/charliebot-task-1796000001-aaaa1111
GROUPED=$WT/charliebot-task-1796000002-bbbb2222
CLOSED=$WT/charliebot-task-1796000003-cccc3333
UNREADABLE=$WT/charliebot-task-1796000004-dddd4444
NO_RUN=$WT/charliebot-task-1796000006-ffff6666
PLAIN=$WT/plainwt
CANDIDATES=("$OPEN" "$GROUPED" "$CLOSED" "$UNREADABLE" "$NO_RUN" "$PLAIN")

session task-open-a "" open 0
run task-open-a aaaa1111 "$OPEN"
session task-group "" closed 1
session task-open-b task-group open 0
run task-open-b bbbb2222 "$GROUPED"
session task-closed-c "" closed 0
run task-closed-c cccc3333 "$CLOSED"
session task-closed-d "" closed 0
run task-closed-d dddd4444 "$UNREADABLE"
# Thirty closed sessions that this user cannot read. The first also holds a run that names the open task's worktree.
for n in $(seq 1 30); do
  session "task-filler-$n" "" closed 0
done
run task-filler-1 aaaa1111 "$OPEN"
chmod 000 -- "$CHARLIEBOT_HOME"/sessions/task-filler-* "$CHARLIEBOT_HOME/sessions/task-closed-d"

# owner_states <switch>: each candidate's state from the owner lookup, one line per candidate: its name, a tab and its
# state.
owner_states() {
  env IMPROVE_LAUNCH_PARALLEL="$1" bash -c '
    set -euo pipefail
    source "$1"
    read_worktree_task_states "$2" "${@:3}"
    for candidate in "${@:3}"; do
      printf "%s\t%s\n" "${candidate##*/}" "${task_state_by_worktree["$candidate"]}"
    done
  ' _ "$KIT_DIR/inflight-owners.sh" "$CHARLIEBOT_HOME" "${CANDIDATES[@]}"
}

# The open task owns its worktree; the open task beneath a closed group owns the second; a closed task's worktree and a
# worktree with a closed task's run are closed, as is one that no run names; an untagged worktree is no_task.
want=$(printf '%s\t%s\n' \
  charliebot-task-1796000001-aaaa1111 open \
  charliebot-task-1796000002-bbbb2222 open \
  charliebot-task-1796000003-cccc3333 closed \
  charliebot-task-1796000004-dddd4444 closed \
  charliebot-task-1796000006-ffff6666 closed \
  plainwt no_task)
for switch in 1 0; do
  got=$(owner_states "$switch") || {
    printf 'inflight-owners test: the lookup refused with IMPROVE_LAUNCH_PARALLEL=%s\n' "$switch" >&2
    exit 1
  }
  [[ $got == "$want" ]] || {
    printf 'inflight-owners test: IMPROVE_LAUNCH_PARALLEL=%s gives:\n%s\nwant:\n%s\n' "$switch" "$got" "$want" >&2
    exit 1
  }
done

# A server read that answers nothing, or cannot be reached, refuses the lookup on both paths; no owner is read from it.
for mode in silent down; do
  case $mode in
    silent) msg='the tree page is not the expected JSON' ;;
    down) msg='charliebot session tree failed' ;;
  esac
  for switch in 1 0; do
    if got=$(STUB_TREE=$mode owner_states "$switch" 2>&1); then
      printf 'inflight-owners test: the lookup read past a %s server read with IMPROVE_LAUNCH_PARALLEL=%s\n' \
        "$mode" "$switch" >&2
      exit 1
    fi
    [[ $got == *"$msg"* ]] || {
      printf 'inflight-owners test: %s server read, IMPROVE_LAUNCH_PARALLEL=%s refused without "%s":\n%s\n' \
        "$mode" "$switch" "$msg" "$got" >&2
      exit 1
    }
  done
done

# An open session that this user cannot read still refuses the lookup, on both paths, with the existing refusal.
chmod 000 -- "$CHARLIEBOT_HOME/sessions/task-open-a"
for switch in 1 0; do
  if got=$(owner_states "$switch" 2>&1); then
    printf 'inflight-owners test: the lookup read an unreadable open session with IMPROVE_LAUNCH_PARALLEL=%s\n' \
      "$switch" >&2
    exit 1
  fi
  [[ $got == *"cannot list $CHARLIEBOT_HOME/sessions"* ]] || {
    printf 'inflight-owners test: IMPROVE_LAUNCH_PARALLEL=%s refused without the listing refusal:\n%s\n' "$switch" \
      "$got" >&2
    exit 1
  }
done

printf 'inflight-owners tests passed\n'
