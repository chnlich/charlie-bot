#!/usr/bin/env bash
# The landing-queue turn of a pull request merge, for github-post.sh pr-merge. Sourced: the file defines functions and
# constants only.
#
# Inside a round, pr-merge runs as a holder job. The call starts `github-post.sh pr-merge --merge-hold-dir <dir>`
# through round-job.sh, which moves it into the round cgroup, so the job outlives the call. The holder runs the whole
# merge: the checks, the wait for the landing queue's turn with its entry kept alive, the merge pinned to the reviewed
# head, the readback and the release. The call waits at most MERGE_TURN_WAIT_SECS for the holder's result and relays
# it. A call that finds its holder still alive attaches to it; a call that finds none starts one.
#
# The holder keeps the queue entry, so a pull request keeps its place from its first call until the merge, a head move,
# a main-movement refusal or the holder's bound. A head move ends the wait: the holder releases the entry and nothing
# merges. A foreground call that the main-movement gate refuses ends a live holder the same way (merge_turn_stop).
#
# Outside a round no cgroup outlives the caller, so the call waits in the foreground itself (merge_turn_acquire is the
# wait in both places).
#
# A call's exit code inside a round: the holder's own code, relayed; MERGE_TURN_WAITING_EXIT when the holder still waits
# at the call's bound, so the caller reruns the same pr-merge.

# The foreground wait in seconds: a round's call waits this long for its holder's result, and a call outside a round
# bounds its landing-queue wait with it. A round's tool call ends at 900 s, so the default stays below that.
MERGE_TURN_WAIT_SECS=${MERGE_TURN_WAIT_SECS:-780}
# The bound of a holder's landing-queue wait: the queue's own wake bound, four hours. A test shortens it, as it
# shortens the two waits above.
MERGE_TURN_HOLD_BOUND_SECS=${MERGE_TURN_HOLD_BOUND_SECS:-14400}
# The seconds between two reads of the pull request's head while a merge waits for the turn.
MERGE_TURN_WATCH_SECS=${MERGE_TURN_WATCH_SECS:-30}
# The exit code of a call whose holder still waits at the call's bound: nothing merged, and the entry stays queued.
MERGE_TURN_WAITING_EXIT=76

# The head that the watch read when it ended a wait for a head move; set by merge_turn_acquire. Empty unless a non-empty
# head differs from the reviewed head.
merge_turn_moved_head=
# The last line that the queue's own wait printed when it ended with an error; set by merge_turn_acquire.
merge_turn_queue_error=

# merge_turn_bound: the landing-queue wait's bound for this call. A holder job waits for the turn up to the hold bound;
# any other call, which is one outside a round, waits in the foreground up to MERGE_TURN_WAIT_SECS.
merge_turn_bound() {
  if [[ -n ${merge_hold_dir-} ]]; then
    printf '%s\n' "$MERGE_TURN_HOLD_BOUND_SECS"
  else
    printf '%s\n' "$MERGE_TURN_WAIT_SECS"
  fi
}

# merge_turn_dir <pr>: the holder directory of PR <pr> in this round. It sits in the round's scope TMPDIR, which the write
# boundary allows and which every call of the round shares; the launch directory is outside the boundary's writes.
merge_turn_dir() {
  printf '%s/merge-turn/%s/%s\n' "${TMPDIR:?the round's scope TMPDIR holds a merge's holder directory}" \
    "$(basename -- "$IMPROVE_LAUNCH_DIR")" "$1"
}

# merge_turn_live <dir>: whether the holder of <dir> is running and has not written its result.
merge_turn_live() {
  [[ -f $1/pid && ! -e $1/done ]] && kill -0 "$(<"$1/pid")" 2>/dev/null
}

# merge_turn_discard <dir>: removes a holder directory whose result the call has relayed, then the empty directories
# above it, which the other pull requests' holders of the launch share. A holder that still waits keeps its directory:
# a rerun of the same pr-merge attaches to it, and a call that a signal cuts leaves it to the holder, which writes its
# own result into it as it ends.
merge_turn_discard() {
  local dir=$1 launch_dir
  rm -rf -- "$dir"
  launch_dir=$(dirname -- "$dir")
  # rmdir removes a directory only when it is empty, so a launch with another pull request's holder stays.
  rmdir -- "$launch_dir" "$(dirname -- "$launch_dir")" 2>/dev/null || true
}

# merge_turn_stop <pr>: ends the live holder of PR <pr>, if one runs, and removes its holder directory. The holder's
# exit releases its queue entry (github-post.sh's exit trap), so the call waits for the holder to end, up to
# MERGE_TURN_STOP_SECS. A holder still alive at the bound is named, and the call goes on: its entry then expires with
# its heartbeat, which the queue bounds.
MERGE_TURN_STOP_SECS=${MERGE_TURN_STOP_SECS:-120}
merge_turn_stop() {
  local pr=$1 dir pid start=$SECONDS
  dir=$(merge_turn_dir "$pr")
  if merge_turn_live "$dir"; then
    pid=$(<"$dir/pid")
    kill -TERM "$pid" 2>/dev/null || true
    until [[ -e $dir/done ]] || ! kill -0 "$pid" 2>/dev/null; do
      if (( SECONDS - start >= MERGE_TURN_STOP_SECS )); then
        printf 'PR %s: its merge job (pid %s) did not end within %s s; its queue entry expires with its heartbeat.\n' \
          "$pr" "$pid" "$MERGE_TURN_STOP_SECS" >&2
        break
      fi
      sleep 1
    done
  fi
  if [[ -d $dir ]]; then
    merge_turn_discard "$dir"
  fi
}

# merge_turn_foreground <pr> <script> <pr-merge arguments...>: attaches the call to the live holder of PR <pr>, or starts
# a holder, then waits for its result. The holder's result is the call's exit code and output. The function exits.
merge_turn_foreground() {
  local pr=$1 script=$2 dir launcher
  shift 2
  dir=$(merge_turn_dir "$pr")
  # The launcher moves the job into the round cgroup. MERGE_TURN_JOB_LAUNCHER names another launcher for a test host
  # whose user cannot write a cgroup; round-job.test.sh covers the move.
  launcher=${MERGE_TURN_JOB_LAUNCHER:-$(dirname -- "$script")/round-job.sh}
  if ! merge_turn_live "$dir"; then
    rm -rf -- "$dir"
    mkdir -p -- "$dir"
    # The launcher keeps the pid of the job across its exec, so $! is the holder's pid.
    "$launcher" "$script" pr-merge --merge-hold-dir "$dir" "$@" </dev/null >"$dir/out" 2>"$dir/err" &
    printf '%s\n' "$!" >"$dir/pid"
  fi
  # The holder runs in a session of its own (round-job.sh), so a cut tool call's signal does not reach it. This call
  # exits through its own traps, so its exit trap removes its temp directory, and the holder keeps its entry until one
  # of the conditions in the header ends it.
  trap 'exit 130' INT
  trap 'exit 143' TERM
  merge_turn_wait "$pr" "$dir"
}

# merge_turn_wait <pr> <dir>: waits for the holder's result for MERGE_TURN_WAIT_SECS, then relays its output, discards
# the holder directory and exits with its code. A holder that ends without a result is an error; a holder that still
# waits at the bound exits with MERGE_TURN_WAITING_EXIT.
merge_turn_wait() {
  local pr=$1 dir=$2 start=$SECONDS status
  until [[ -e $dir/done ]]; do
    if ! merge_turn_live "$dir" && [[ ! -e $dir/done ]]; then
      printf 'PR %s: its merge job ended without a result; nothing was merged.\n' "$pr" >&2
      cat -- "$dir/err" >&2
      exit 2
    fi
    if (( SECONDS - start >= MERGE_TURN_WAIT_SECS )); then
      printf 'PR %s: the merge still waits for the landing queue turn in its job, and its entry stays queued; nothing was merged yet. Rerun this pr-merge to keep waiting.\n' \
        "$pr" >&2
      exit "$MERGE_TURN_WAITING_EXIT"
    fi
    sleep 1
  done
  cat -- "$dir/out"
  cat -- "$dir/err" >&2
  read -r status <"$dir/status"
  merge_turn_discard "$dir"
  exit "$status"
}

# merge_turn_readback <pr> <repo>: read the pull request state after the merge step or queue bound.
merge_turn_readback() {
  gh pr view "$1" --repo "$2" --json number,state,headRefOid,mergeCommit \
    --jq '[.number, .state, .headRefOid, (.mergeCommit.oid // "")] | @tsv'
}

# merge_turn_report <number> <reviewed head> <state> <GitHub head> <merge commit>: print the state readback.
merge_turn_report() {
  local number=$1 reviewed_head=$2 state=$3 github_head=$4 merge_commit=$5
  printf 'PR %s\nReviewed head: %s\nGitHub head: %s\n' "$number" "$reviewed_head" "$github_head"
  if [[ -n $merge_commit ]]; then
    printf 'Merge commit: %s\n' "$merge_commit"
  fi
  printf 'State: %s\n' "$state"
}

# merge_turn_finish <exit status>: a holder writes its result after its release, so a waiting call reads the release's
# outcome with the result. A call that is not a holder writes nothing.
merge_turn_finish() {
  [[ -n ${merge_hold_dir-} ]] || return 0
  printf '%s\n' "$1" >"$merge_hold_dir/status"
  : >"$merge_hold_dir/done"
}

# merge_turn_acquire <pr> <owner> <reviewed head> <repo> <bound>: waits for the checks of the reviewed head, then for
# the landing queue's turn, for <owner> on <pr>. While it waits, the pull request's head is read every
# MERGE_TURN_WATCH_SECS. A read that fails or reads empty prints a line and the next poll reads again: a wait that
# ended on it would drop the queue entry and its place. Returns the queue's exit status: 0 when the turn is held, 75
# when the bound is reached. It returns 1 with merge_turn_moved_head set when a non-empty head differs from the
# reviewed head. A queue that fails with exit 1 returns 1 with merge_turn_moved_head empty and its last error line in
# merge_turn_queue_error. The queue's stderr is replayed when the wait ends. The caller releases the entry on every
# return but 75.
merge_turn_acquire() {
  local pr=$1 owner=$2 head=$3 repo=$4 bound=$5 child now end= status=0 child_err
  child_err=$(mktemp "${tmp_dir:?tmp_dir is set by github-post.sh}/queue-stderr.XXXXXX")
  charliebot land queue acquire --pr "$pr" --owner "$owner" --bound "$bound" 2>"$child_err" &
  child=$!
  while sleep "$MERGE_TURN_WATCH_SECS" && kill -0 "$child" 2>/dev/null; do
    now=$(gh pr view "$pr" --repo "$repo" --json headRefOid --jq .headRefOid) || now=
    if [[ -z $now ]]; then
      printf 'Cannot read the head of PR %s while it waits for the landing queue turn; the wait goes on.\n' "$pr" >&2
      continue
    fi
    if [[ $now != "$head" ]]; then
      merge_turn_moved_head=$now
      end=1
      break
    fi
  done
  if [[ -n $end ]]; then
    kill -TERM "$child" 2>/dev/null || true
    wait "$child" || true
  else
    wait "$child" || status=$?
    end=$status
  fi
  cat -- "$child_err" >&2
  merge_turn_queue_error=$(tail -n 1 -- "$child_err")
  rm -f -- "$child_err"
  return "$end"
}

# merge_turn_refuse <pr> <reviewed head> <repo> <reason>: reads and reports GitHub's state after the wait. It exits 0
# when GitHub already merged the reviewed head, 1 when nothing merged, or 4 when the readback does not confirm it.
merge_turn_refuse() {
  local pr=$1 head=$2 repo=$3 reason=$4 readback number state now_head merge_commit
  readback=$(merge_turn_readback "$pr" "$repo") || {
    printf 'PR %s: the readback after the refusal failed; the merge state is not confirmed.\n' "$pr" >&2
    exit 4
  }
  IFS=$'\t' read -r number state now_head merge_commit <<< "$readback"
  merge_turn_report "$number" "$head" "$state" "$now_head" "$merge_commit"
  if [[ $state == MERGED ]]; then
    if [[ $now_head == "$head" && -n $merge_commit ]]; then
      exit 0
    fi
    printf 'PR %s: GitHub reads MERGED at head %s with merge commit %s; the reviewed-head merge is not confirmed.\n' \
      "$pr" "$now_head" "${merge_commit:-none}" >&2
    exit 4
  fi
  printf 'PR %s: %s; the readback reads %s at head %s; nothing was merged.\n' \
    "$pr" "$reason" "$state" "$now_head" >&2
  exit 1
}
