#!/usr/bin/env bash
# The reader of one listing of `charliebot session tree`: every page of the roots, or of one parent's children. The
# open-task walk (open-tasks.sh), the live sessions walk (live-sessions.sh) and its parallel form (launch-parallel.sh)
# all read through it. A tree read changes nothing, so reading a listing again is safe.
#
# A listing starts again from its first page, and drops the rows it read, after two answers:
#   - the re-paginate error: a continuation page's task tree changed after its first page. The server raises it in
#     rust/crates/runtime/session-api/src/tree.rs, and routes.rs answers it as HTTP 409 with `detail.message`
#     (rust/crates/runtime/services/src/task_errors.rs). The CLI prints it on stderr as `error.message`.
#   - a lost answer: the request was sent and no readable answer came back. The CLI prints `code` "outcome_unknown",
#     with `effect` "none" for a read (rust/crates/infra/cli-common/src/client.rs). It does not send the request again.
# The other listings keep their rows: no two listings are bound to one tree revision.
#
# Sourced: the file defines functions and runs nothing.

TREE_READ_REPAGINATE='task tree changed during pagination; refresh and re-paginate'
# The wait between two tries of a listing, and the time a failing listing is tried for before it fails. A server start,
# which changes the tree again and again, takes up to 60 s. A try that loses its answer lasts the client's 60 s request
# bound, so a listing gets at least two tries.
TREE_READ_PAUSE_SECONDS=2
TREE_READ_SPAN_SECONDS=60

# tree_read_retry_reason <reply>: for the output of a failed `charliebot session tree` that allows another try, print
# why. Every other output returns non-zero and prints nothing.
tree_read_retry_reason() {
  jq -er --arg repaginate "$TREE_READ_REPAGINATE" '
    if (.error.message? // "") == $repaginate then "the task tree changed during pagination"
    elif .code == "outcome_unknown" and .effect == "none" then "a tree page got no answer (outcome_unknown, effect none)"
    else empty end' <<<"$1" 2>/dev/null
}

# tree_read_listing <parent> <row> <prefix> <outcome>: print one TSV line for each row beneath <parent>, or for each
# root when <parent> is empty. <row> is the jq array of a row's columns. The lines are printed only when every page of
# one try was read. A failure returns 1 after a message that opens with <prefix> and ends with <outcome>.
tree_read_listing() {
  local parent=$1 row=$2 prefix=$3 outcome=$4
  local listing="the listing of ${parent:-the roots}" start=$SECONDS tries=1 cursor= rows= reply page reason
  local -a args=()
  while :; do
    args=(session tree --include-archived --limit 500)
    [[ -z $parent ]] || args+=(--root "$parent")
    [[ -z $cursor ]] || args+=(--cursor "$cursor")
    if ! reply=$(charliebot "${args[@]}" 2>&1); then
      if ! reason=$(tree_read_retry_reason "$reply"); then
        printf '%s\n' "$reply" >&2
        printf '%s: charliebot session tree failed; %s\n' "$prefix" "$outcome" >&2
        return 1
      fi
      if (( tries > 1 && SECONDS - start > TREE_READ_SPAN_SECONDS )); then
        printf '%s: %s, and %s failed on all %d tries; %s\n' "$prefix" "$reason" "$listing" "$tries" "$outcome" >&2
        return 1
      fi
      printf '%s: %s; reading %s again\n' "$prefix" "$reason" "$listing" >&2
      sleep "$TREE_READ_PAUSE_SECONDS" || return 1
      tries=$((tries + 1)) cursor= rows=
      continue
    fi
    # With -n and `input`, an empty reply fails; jq's usual input loop passes it as a page with no rows.
    page=$(jq -rn "input | if (.items | type) == \"array\" then .items[] | $row | @tsv else error(\"no items\") end" \
      <<<"$reply") || {
      printf '%s: the tree page is not the expected JSON; %s\n' "$prefix" "$outcome" >&2
      return 1
    }
    [[ -z $page ]] || rows+=$page$'\n'
    cursor=$(jq -r '.next_cursor // empty' <<<"$reply") || {
      printf '%s: the tree page has no readable next_cursor; %s\n' "$prefix" "$outcome" >&2
      return 1
    }
    [[ -n $cursor ]] || break
  done
  printf '%s' "$rows"
}
