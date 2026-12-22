# The live sessions record: the sessions that the live server knows, read when a round launches. A web page PR's session
# View lines are checked against it.
#
# The launcher (remote-launch.sh) writes the record on the agent-box side, the one host that reaches the live server. It
# walks the server's task tree, including archived rows, with `charliebot session tree` and keeps each session the walk
# lists. The walk lists the sessions that `GET /api/sessions/<id>` answers 2xx for, the route that
# `charliebot screenshots resolve` and `charliebot land` read, so both judge "known" alike. The walk
# makes one tree call per page of the roots and one per parent with children, and no call per session. The runner keeps
# a copy in the round's evidence directory with the other merge facts, and pr-create and pr-merge read it. No round path
# reaches the live server.
#
# The two sets match because of the store's invariant that every stored session is reachable from a root. A session is
# created or re-parented only under a task that exists (rust/crates/runtime/store/src/task_tree.rs, reparent_blockers
# and the create path), and a permanent delete refuses a task that has children (task_tree.rs, delete_permanently). The
# detail route reads the metadata the tree indexes (rust/crates/runtime/store/src/store.rs, get_session;
# rust/crates/runtime/session-api/src/detail.rs, session_detail). One case the record cannot see: a session whose detail
# route answers a server error is listed, and `charliebot land` refuses its View line.
#
# The record is TSV. Its first line is `read_at<TAB><UTC time>`; each further line is `<session id><TAB><name>`, the
# name escaped as `@tsv` writes it.
#
# This file defines functions for the scripts that source it, and runs nothing.
source "$(dirname "${BASH_SOURCE[0]}")/launch-parallel.sh"

# The server's answer when a continuation page's task tree changed after its first page. The server raises it in
# rust/crates/runtime/session-api/src/tree.rs, and routes.rs answers it as HTTP 409 with `detail.message`
# (rust/crates/runtime/services/src/task_errors.rs). The CLI prints it on stderr as `error.message`
# (rust/crates/infra/cli-common/src/client.rs and rust/crates/app/cli/src/main.rs).
LIVE_SESSIONS_REPAGINATE='task tree changed during pagination; refresh and re-paginate'
# The return status of live_sessions_walk for that answer. Any other walk failure returns 1.
LIVE_SESSIONS_CONFLICT=3
# The walks allowed in all, the first one included, so four restarts at most. A walk's tree calls take 10 to 16 s on the
# agent box, so five walks cost at most about 80 s there. Each restart walks the tree again from the roots.
LIVE_SESSIONS_MAX_WALKS=5

# live_sessions_walk <array>: fill the named array with `<session id><TAB><name>` for each session the tree lists, in
# walk order. Each call starts from the roots with empty state: the array, the queue of parents, the seen rows and the
# cursor. It returns LIVE_SESSIONS_CONFLICT for the re-paginate answer, and 1 for any other failure after naming it.
live_sessions_walk() {
  if launch_parallel_on; then parallel_live_sessions_walk "$1"; return; fi
  local -n found=$1
  local parent cursor reply rows children id name
  local -a queue=("") args=()
  local -A seen=()
  found=()
  while (( ${#queue[@]} > 0 )); do
    parent=${queue[0]}
    queue=("${queue[@]:1}")
    cursor=
    while :; do
      args=(session tree --include-archived --limit 500)
      [[ -z $parent ]] || args+=(--root "$parent")
      [[ -z $cursor ]] || args+=(--cursor "$cursor")
      if ! reply=$(charliebot "${args[@]}" 2>&1); then
        if [[ $(jq -r '.error.message? // empty' <<<"$reply") == "$LIVE_SESSIONS_REPAGINATE" ]]; then
          return "$LIVE_SESSIONS_CONFLICT"
        fi
        printf '%s\n' "$reply" >&2
        printf 'live sessions: charliebot session tree failed; no record was written\n' >&2
        return 1
      fi
      rows=$(jq -r '.items[] | [(.child_count | tostring), .id, .name] | @tsv' <<<"$reply") || {
        printf 'live sessions: the tree page is not the expected JSON; no record was written\n' >&2
        return 1
      }
      while IFS=$'\t' read -r children id name; do
        [[ -n $id && -z ${seen[$id]+x} ]] || continue
        seen[$id]=1
        found+=("$id"$'\t'"$name")
        if (( children > 0 )); then queue+=("$id"); fi
      done <<<"$rows"
      cursor=$(jq -r '.next_cursor // empty' <<<"$reply") || {
        printf 'live sessions: the tree page has no readable next_cursor; no record was written\n' >&2
        return 1
      }
      [[ -n $cursor ]] || break
    done
  done
}

# live_sessions_record <file>: write the record of sessions the live server knows to <file>. The tree is walked from its
# roots, including archived rows, a page of 500 at a time, and each row with children is walked in turn. When the server
# answers the re-paginate conflict, the walk starts again from the roots, up to LIVE_SESSIONS_MAX_WALKS walks in all.
# On a failure the function names it and writes no file. On return, live_sessions_walks holds the walks made, the failed
# one included, which the launch's stamp records (launch-live-record.sh).
live_sessions_record() {
  local out=$1 read_at attempt=0 walk_status=0 content line
  local -a walked=()
  while :; do
    attempt=$((attempt + 1))
    live_sessions_walks=$attempt
    read_at=$(date -u +%Y-%m-%dT%H:%M:%SZ) || return 1
    walk_status=0
    live_sessions_walk walked || walk_status=$?
    if (( walk_status == 0 )); then break; fi
    if (( walk_status != LIVE_SESSIONS_CONFLICT )); then return 1; fi
    if (( attempt == LIVE_SESSIONS_MAX_WALKS )); then
      printf 'live sessions: charliebot session tree answered "%s" on each of %s walks; no record was written\n' \
        "$LIVE_SESSIONS_REPAGINATE" "$attempt" >&2
      return 1
    fi
    printf 'live sessions: the task tree changed during walk %s of %s; restarting from the roots\n' \
      "$attempt" "$LIVE_SESSIONS_MAX_WALKS" >&2
  done
  content="read_at"$'\t'"$read_at"$'\n'
  for line in "${walked[@]}"; do
    content+="$line"$'\n'
  done
  printf '%s' "$content" > "$out" || return 1
}

# live_session_view_lines <body file>: print each View line of a PR body, with its leading and trailing space shed, in
# the order the body names them. The landing's parser sheds the same space, so an indented line is checked here too.
# Each line goes to the shared resolver, which owns the form of the value and parses the session it names — a `/?`
# query's percent-encoded `session` parameter or a `/sessions/<id>/events` path — so no line is left out here.
live_session_view_lines() {
  sed -n -E -e '/^[[:space:]]*View( \(not-found\))?:/p' -- "$1" \
    | sed -E 's/^[[:space:]]+//; s/[[:space:]]+$//'
}

# live_sessions_web_change <changed paths file> <base rev> <head rev> [confirm]: exit 0 and print `web` when a changed path
# alters a CharlieBot web page that needs its View line judged, and exit 0 with no output when none does. A protected path
# with no web page change is no web page change here: its screenshot step is the merge's, not the View line's. The check
# is `charliebot screenshots check` without --dir, and its output and its message share one stream here: a refusal that
# names the web page change, or exit 3 with the web page line, prints `web`; a logging-only confirmation (confirm 1) exempts
# the change, so it prints nothing. Any other failure exits 2 with the check's message.
live_sessions_web_change() {
  local changed=$1 base=$2 head=$3 confirm=${4-0} out status=0
  local -a confirm_args=()
  (( confirm == 0 )) || confirm_args=(--confirm-logging-only-web-change)
  out=$(charliebot screenshots check --base "$base" --head "$head" "${confirm_args[@]}" < "$changed" 2>&1) || status=$?
  if (( status == 0 )); then
    return 0
  fi
  if (( status == 3 )) && ! grep -q '^web page change: ' <<< "$out"; then
    return 0
  fi
  if (( status == 3 )) || [[ $out == *"alter a web page"* ]]; then
    printf 'web\n'
    return 0
  fi
  printf 'cannot tell whether the changed paths alter a web page: %s\n' "$out" >&2
  return 2
}

# live_sessions_check <body file> <record file> <changed paths file> <base rev> <head rev> [confirm]: exit 0 when the PR
# may go on. A PR without a View line passes, and so does a PR whose changed paths alter no web page. Each View line of
# a web page PR is judged by `charliebot screenshots resolve --record`, the check the landing shares: it refuses a value
# that is not the path and query starting with `/`; an unmarked session line needs a session the record lists, and a
# line with the not-found marker needs one it does not list. A session line stops when the record is missing. A refusal
# names the line, the session and the record's read time. The callers print the outcome of the refusal.
live_sessions_check() {
  local body=$1 record=$2 changed=$3 base=$4 head=$5 confirm=${6-0} web line judged
  local -a lines
  mapfile -t lines < <(live_session_view_lines "$body")
  (( ${#lines[@]} > 0 )) || return 0
  web=$(live_sessions_web_change "$changed" "$base" "$head" "$confirm") || return 2
  [[ -n $web ]] || return 0
  for line in "${lines[@]}"; do
    if ! judged=$(charliebot screenshots resolve --record "$record" "$line" 2>&1); then
      if [[ ! -r $record && $judged == *'cannot read the live sessions record'* ]]; then
        printf 'the PR changes a web page and its View line names a session, but the round has no live sessions record' \
          >&2
        printf ' (%s).\n' "$record" >&2
      else
        printf 'the PR changes a web page and its View line is refused: %s\n' "$judged" >&2
      fi
      return 1
    fi
  done
}
