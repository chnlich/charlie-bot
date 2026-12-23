#!/usr/bin/env bash
# Which failed `charliebot session tree` page lets a walk of the task tree start again from the roots. The open-task
# walk (open-tasks.sh), the live sessions walk (live-sessions.sh) and its parallel form (launch-parallel.sh) all ask
# here. A tree read changes nothing, so reading the tree again is safe. Each walk bounds its own restarts.
#
# Two answers allow it:
#   - the re-paginate error: a continuation page's task tree changed after its first page. The server raises it in
#     rust/crates/runtime/session-api/src/tree.rs, and routes.rs answers it as HTTP 409 with `detail.message`
#     (rust/crates/runtime/services/src/task_errors.rs). The CLI prints it on stderr as `error.message`.
#   - a lost answer: the request was sent and no readable answer came back. The CLI prints `code` "outcome_unknown",
#     with `effect` "none" for a read (rust/crates/infra/cli-common/src/client.rs). It does not send the request again.
#
# Sourced: the file defines functions and runs nothing.

TREE_READ_REPAGINATE='task tree changed during pagination; refresh and re-paginate'
# The return statuses of a walk that may start again. Any other walk failure returns 1.
TREE_READ_CONFLICT=3
TREE_READ_LOST=4

# tree_read_failure_status <reply>: return TREE_READ_CONFLICT or TREE_READ_LOST for the output of a failed
# `charliebot session tree` that allows another walk, and 1 for every other output.
tree_read_failure_status() {
  local kind
  kind=$(jq -r --arg repaginate "$TREE_READ_REPAGINATE" '
    if (.error.message? // "") == $repaginate then "repaginate"
    elif .code == "outcome_unknown" and .effect == "none" then "lost"
    else "other" end' <<<"$1") || return 1
  case $kind in
    repaginate) return "$TREE_READ_CONFLICT" ;;
    lost) return "$TREE_READ_LOST" ;;
    *) return 1 ;;
  esac
}

# tree_read_may_restart <status>: return success for a walk status that allows another walk.
tree_read_may_restart() {
  (( $1 == TREE_READ_CONFLICT || $1 == TREE_READ_LOST ))
}

# tree_read_reason <status>: print why a walk that returned that status may start again.
tree_read_reason() {
  case $1 in
    "$TREE_READ_CONFLICT") printf 'the task tree changed during pagination' ;;
    "$TREE_READ_LOST") printf 'a tree page got no answer (outcome_unknown, effect none)' ;;
    *)
      printf 'tree_read_reason: no reason for walk status %s\n' "$1" >&2
      return 1
      ;;
  esac
}
