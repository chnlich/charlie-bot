#!/usr/bin/env bash
# Runs inflight-files.sh against fixture repositories: a bare origin, a clone whose worktrees the list reads, a task
# store under CHARLIEBOT_HOME, a gh stub and a charliebot stub for the task tree. The script finds its repository from
# its own location, so each case runs the copy inside the clone's dev/improve/. The clone's origin names GitHub, and a
# url insteadOf rule sends its fetches to the bare origin. Each case builds under one temporary directory, and the
# directory goes on exit.
#
#   dev/improve/inflight-files.test.sh
set -euo pipefail

KIT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
TMP_ROOT=$(mktemp -d)
TMP_ROOT=$(cd -- "$TMP_ROOT" && pwd -P)
trap 'rm -rf -- "$TMP_ROOT"' EXIT
export GIT_CONFIG_GLOBAL=$TMP_ROOT/gitconfig GIT_CONFIG_NOSYSTEM=1
export GIT_AUTHOR_NAME=test GIT_AUTHOR_EMAIL=test@example.invalid
export GIT_COMMITTER_NAME=test GIT_COMMITTER_EMAIL=test@example.invalid
: >"$GIT_CONFIG_GLOBAL"
GITHUB_URL=https://github.com/chnlich/charlie-bot.git
# The fixtures' times are relative to the run, so the window of NO_RECORD_CLAIM_DAYS (7) keeps the same cases in or out.
MERGED_AT=$(date -u -d '3 days ago' +%Y-%m-%dT%H:%M:%SZ)
# The last update of a draft that the window skips, and of one that it keeps.
OLD_UPDATE=$(date -u -d '30 days ago' +%Y-%m-%dT%H:%M:%SZ)
RECENT_UPDATE=$(date -u -d '1 day ago' +%Y-%m-%dT%H:%M:%SZ)
# A commit before the window, one inside it, and one inside it that predates MERGED_AT.
OLD_WORK=$(date -u -d '30 days ago' +%Y-%m-%dT%H:%M:%SZ)
RECENT_WORK=$(date -u -d '1 day ago' +%Y-%m-%dT%H:%M:%SZ)
BEFORE_MERGE=$(date -u -d '4 days ago' +%Y-%m-%dT%H:%M:%SZ)

# The gh stub refuses every GraphQL-backed call with GitHub's rate limit message and answers the REST reads that
# inflight-files.sh makes: the open pull requests, the closed pull requests of one head, and the files of a pull
# request. $GH_STATE names the case's state. The pull requests are the case's open.ndjson and closed.ndjson, served in
# pages as GitHub pages them: per_page at a time, one page without --paginate, and jq applies the call's --jq filter to
# each page, as gh does. A pull request's files are its pr-files/<number>.txt. fail-open, fail-merged and fail-files
# make those reads fail.
mkdir -p -- "$TMP_ROOT/bin"
cat >"$TMP_ROOT/bin/gh" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
state=$GH_STATE
printf '%s\n' "$*" >>"$state/calls.log"
if [[ $1 != api ]]; then
  printf 'GraphQL: API rate limit already exceeded\n' >&2
  exit 1
fi
if [[ "$*" =~ /pulls/([0-9]+)/files ]]; then
  if [[ -e $state/fail-files ]]; then
    printf 'gh: simulated failure\n' >&2
    exit 1
  fi
  if [[ -e $state/pr-files/${BASH_REMATCH[1]}.txt ]]; then
    cat -- "$state/pr-files/${BASH_REMATCH[1]}.txt"
  fi
  exit 0
fi
listed= head= per_page=30 paginate= jqfilter= path= prev=
for arg in "$@"; do
  [[ $prev != --jq ]] || jqfilter=$arg
  case $arg in
    repos/chnlich/charlie-bot/pulls) path=$arg ;;
    state=*) listed=${arg#state=} ;;
    head=*) head=${arg#head=} ;;
    per_page=*) per_page=${arg#per_page=} ;;
    --paginate) paginate=1 ;;
  esac
  prev=$arg
done
case $path:$listed in
  ?*:open) fail=fail-open ;;
  ?*:closed) fail=fail-merged ;;
  *)
    printf 'gh stub: unexpected call: %s\n' "$*" >&2
    exit 2
    ;;
esac
if [[ -e $state/$fail ]]; then
  printf 'gh: simulated failure\n' >&2
  exit 1
fi
[[ -e $state/$listed.ndjson ]] || exit 0
# GitHub ignores a head filter that names no owner.
jq -c -s --arg head "$head" --argjson size "$per_page" \
  'map(select(($head | contains(":") | not) or "chnlich:\(.head.ref)" == $head)) | range(0; length; $size) as $i
   | .[$i:$i + $size]' "$state/$listed.ndjson" >"$state/pages.$$"
if [[ -z $paginate ]]; then
  sed -i 1q "$state/pages.$$"
fi
jq -r "$jqfilter" "$state/pages.$$"
rm -f -- "$state/pages.$$"
EOF
chmod +x "$TMP_ROOT/bin/gh"

# The charliebot stub answers the server's task tree: `session tree` serves the rows of
# $CHARLIEBOT_HOME/tree-rows.ndjson beneath --root, as the server does, and it refuses any other call.
cat >"$TMP_ROOT/bin/charliebot" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
[[ $1 == session && $2 == tree ]] || { printf 'charliebot stub: unexpected call: %s\n' "$*" >&2; exit 2; }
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

# epoch_of <UTC time>: the epoch seconds of one time, for commit dates.
epoch_of() {
  date -u -d "$1" +%s
}

# commit_at <worktree> <UTC time> <message> <path>...: commit the paths with that author and committer time.
commit_at() {
  local dir=$1 when
  when=$(epoch_of "$2")
  local message=$3
  shift 3
  git -C "$dir" add -- "$@"
  GIT_AUTHOR_DATE="@$when +0000" GIT_COMMITTER_DATE="@$when +0000" git -C "$dir" commit -q -m "$message"
}

# write_files <worktree> <path>...: write each path with its own name as content, so each file differs.
write_files() {
  local dir=$1 path
  shift
  for path in "$@"; do
    mkdir -p -- "$dir/$(dirname -- "$path")"
    printf '%s\n' "$path" >"$dir/$path"
  done
}

# new_case <name>: build the case's origin and clone under $TMP_ROOT/<name>. Sets CASE_NAME, CASE_DIR, CASE_REPO,
# CASE_HOME and CASE_GH. The clone's own copy of the kit's scripts is the origin's main, so the clone runs the script
# it holds.
new_case() {
  local seed origin
  CASE_NAME=$1
  CASE_DIR=$TMP_ROOT/$1
  CASE_REPO=$CASE_DIR/charlie-bot
  CASE_HOME=$CASE_DIR/home
  CASE_GH=$CASE_DIR/gh
  seed=$CASE_DIR/seed
  origin=$CASE_DIR/origin.git
  mkdir -p -- "$CASE_HOME/sessions" "$CASE_GH" "$CASE_DIR/worktrees"
  : >"$CASE_GH/calls.log"
  : >"$CASE_HOME/tree-rows.ndjson"
  git init -q --initial-branch=main "$seed"
  mkdir -p -- "$seed/dev/improve"
  cp -- "$KIT_DIR/inflight-files.sh" "$KIT_DIR/inflight-owners.sh" "$KIT_DIR/github-repo.sh" \
    "$KIT_DIR/github-read.sh" \
    "$KIT_DIR/launch-parallel.sh" "$KIT_DIR/open-tasks.sh" \
    "$KIT_DIR/tree-read.sh" "$KIT_DIR/git-remote.sh" "$seed/dev/improve/"
  commit_at "$seed" 2026-12-09T12:00:00Z "seed main" dev/improve/inflight-files.sh dev/improve/inflight-owners.sh \
    dev/improve/github-repo.sh dev/improve/github-read.sh dev/improve/launch-parallel.sh dev/improve/open-tasks.sh \
    dev/improve/tree-read.sh dev/improve/git-remote.sh
  git clone -q --bare "$seed" "$origin"
  git clone -q "$origin" "$CASE_REPO"
  git -C "$CASE_REPO" remote set-url origin "$GITHUB_URL"
  git -C "$CASE_REPO" config "url.file://$origin.insteadOf" "$GITHUB_URL"
  git -C "$CASE_REPO" checkout -q --detach
}

# add_worktree <name> <branch>: add a worktree of the clone on a new branch from main. Sets WT to its path.
add_worktree() {
  WT=$CASE_DIR/worktrees/$1
  git -C "$CASE_REPO" worktree add -q -b "$2" "$WT" main
}

# tagged_worktree <tag> <branch>: add a worktree named the way the server names one, whose tag is the first 8 characters
# of the id of the run that created it. The session's run must carry that tag (session_with_run).
tagged_worktree() {
  add_worktree "charliebot-task-1796000100-$1" "$2"
}

# closed_pr <branch> <number> <UTC merge time, or nothing for one closed without a merge>: the gh stub lists a closed
# pull request on the branch.
closed_pr() {
  jq -cn --arg head "$1" --argjson number "$2" --arg at "${3-}" \
    '{number: $number, head: {ref: $head}, merged_at: (if $at == "" then null else $at end)}' >>"$CASE_GH/closed.ndjson"
}

# merged_pr <branch> <number> <UTC merge time>: a closed pull request that was merged.
merged_pr() {
  closed_pr "$@"
}

# open_pr <number> <branch> <isDraft: true or false> <UTC last update>: the gh stub lists an open pull request on the
# branch.
open_pr() {
  jq -cn --argjson number "$1" --arg head "$2" --argjson draft "$3" --arg updated "$4" \
    '{number: $number, head: {ref: $head}, draft: $draft, updated_at: $updated}' >>"$CASE_GH/open.ndjson"
}

# pr_files <number> <path>...: the gh stub lists these files for the open pull request with that number.
pr_files() {
  local number=$1
  shift
  mkdir -p -- "$CASE_GH/pr-files"
  printf '%s\n' "$@" >"$CASE_GH/pr-files/$number.txt"
}

# session_with_run <session id> <run id> <worktree> <event type>...: a session whose run, with the id <run id>-run, names
# the worktree, with the task's lifecycle events after its creation. The session is a root row of the task tree, open
# unless its last lifecycle event closes it.
session_with_run() {
  local sid=$1 run=$2 worktree=$3 dir type state=open
  shift 3
  dir=$CASE_HOME/sessions/$sid
  mkdir -p -- "$dir/data/runs/$run-run"
  printf '{"id": "%s"}\n' "$sid" >"$dir/metadata.json"
  printf '{"id": "%s-run", "worktree_path": "%s"}\n' "$run" "$worktree" >"$dir/data/runs/$run-run/metadata.json"
  printf '{"id": "1", "type": "task_created"}\n' >"$dir/data/chat_events.jsonl"
  for type in "$@"; do
    printf '{"id": "2", "type": "%s"}\n' "$type" >>"$dir/data/chat_events.jsonl"
    case $type in
      task_closed) state=closed ;;
      task_reopened | clone_start) state=open ;;
    esac
  done
  printf '{"id": "%s", "parent": "", "task_state": "%s", "child_count": 0, "open_descendant_count": 0}\n' \
    "$sid" "$state" >>"$CASE_HOME/tree-rows.ndjson"
}

# run_list_with <switch value> <run name>: run the case's copy of the script with IMPROVE_LAUNCH_PARALLEL set to the
# value. The run keeps its packs in a directory of its own and its stdout and stderr in files named by its name, and it
# leaves its exit status in RUN_STATUS and its stdout and stderr in RUN_OUT and RUN_ERR.
run_list_with() {
  local local_only=$CASE_DIR/local-only.$2
  mkdir -p -- "$local_only"
  RUN_STATUS=0
  env IMPROVE_LAUNCH_PARALLEL="$1" PATH="$TMP_ROOT/bin:$PATH" GH_STATE="$CASE_GH" CHARLIEBOT_HOME="$CASE_HOME" \
    INFLIGHT_LOCAL_ONLY_DIR="$local_only" \
    "$CASE_REPO/dev/improve/inflight-files.sh" "improve/test/" >"$CASE_DIR/$2.out" 2>"$CASE_DIR/$2.err" || RUN_STATUS=$?
  RUN_OUT=$(<"$CASE_DIR/$2.out")
  RUN_ERR=$(<"$CASE_DIR/$2.err")
}

# run_list: run the case's copy of the script on the parallel path, then on the serial path (IMPROVE_LAUNCH_PARALLEL=0).
# The two runs must agree on the exit status, the stdout and the stderr, byte for byte, so every case checks the parallel
# path against the serial one. The fetch line's time is shed first, because each run fetches at its own second. The
# checks read the result of the two, which is the same.
run_list() {
  local parallel_status
  run_list_with 1 parallel
  parallel_status=$RUN_STATUS
  run_list_with 0 serial
  [[ $RUN_STATUS == "$parallel_status" ]] || fail "the serial run exited $RUN_STATUS, the parallel run $parallel_status"
  cmp -s -- "$CASE_DIR/parallel.out" "$CASE_DIR/serial.out" || fail "the serial run's stdout differs from the parallel run's"
  cmp -s -- <(sed -E 's/^(origin\/main fetched) [^ ]+ /\1 <time> /' "$CASE_DIR/parallel.err") \
    <(sed -E 's/^(origin\/main fetched) [^ ]+ /\1 <time> /' "$CASE_DIR/serial.err") \
    || fail "the serial run's stderr differs from the parallel run's"
}

# run_list_standalone: run the case's copy of the script with INFLIGHT_LOCAL_ONLY_DIR unset and TMPDIR set to the case's
# scratch directory, leaving its result as run_list does. LEFTOVER names what the run left in that directory.
run_list_standalone() {
  local scratch=$CASE_DIR/scratch
  mkdir -p -- "$scratch"
  RUN_STATUS=0
  env -u INFLIGHT_LOCAL_ONLY_DIR PATH="$TMP_ROOT/bin:$PATH" GH_STATE="$CASE_GH" CHARLIEBOT_HOME="$CASE_HOME" \
    TMPDIR="$scratch" "$CASE_REPO/dev/improve/inflight-files.sh" "improve/test/" >"$CASE_DIR/out" 2>"$CASE_DIR/err" \
    || RUN_STATUS=$?
  RUN_OUT=$(<"$CASE_DIR/out")
  RUN_ERR=$(<"$CASE_DIR/err")
  LEFTOVER=$(ls -A -- "$scratch")
}

# fail <message>: stop the suite, showing the case's output.
fail() {
  printf 'inflight-files test %s: %s\n--- stdout\n%s\n--- stderr\n%s\n' "$CASE_NAME" "$*" "$RUN_OUT" "$RUN_ERR" >&2
  exit 1
}

# expect_claim <path> <branch>: the list names the path with the branch.
expect_claim() {
  printf '%s\n' "$RUN_OUT" | awk -F'\t' -v p="$1" -v b="$2" '$1 == p && $2 == b { found = 1 } END { exit !found }' \
    || fail "the list does not claim $1 for $2"
}

# expect_no_claim <branch>: the list names no path with the branch.
expect_no_claim() {
  if printf '%s\n' "$RUN_OUT" | awk -F'\t' -v b="$1" '$2 == b { found = 1 } END { exit !found }'; then
    fail "the list claims a path for $1"
  fi
}

# expect_no_path_claim <path> <branch>: the list does not name the path with the branch.
expect_no_path_claim() {
  if printf '%s\n' "$RUN_OUT" |
    awk -F'\t' -v p="$1" -v b="$2" '$1 == p && $2 == b { found = 1 } END { exit !found }'; then
    fail "the list claims $1 for $2"
  fi
}

# expect_files_request <number>: gh read the files of the pull request with that number.
expect_files_request() {
  grep -qF -- "pulls/$1/files" "$CASE_GH/calls.log" || fail "gh did not read the files of PR $1"
}

# expect_no_files_request <number>: gh did not read the files of the pull request with that number.
expect_no_files_request() {
  if grep -qF -- "pulls/$1/files" "$CASE_GH/calls.log"; then
    fail "gh read the files of PR $1"
  fi
}

# expect_notice <text>: stderr holds the text.
expect_notice() {
  grep -qF -- "$1" <<<"$RUN_ERR" || fail "stderr lacks: $1"
}

# expect_no_notice <text>: stderr lacks the text.
expect_no_notice() {
  if grep -qF -- "$1" <<<"$RUN_ERR"; then
    fail "stderr holds: $1"
  fi
}

# A branch with a merged pull request, whose commits all predate the merge, claims no committed path, and the notice
# names the branch, the pull request and the merge time.
new_case merged-before-merge
add_worktree merged charliebot/task-merged
write_files "$WT" merged/old.txt
commit_at "$WT" "$BEFORE_MERGE" "merged: old work" merged/old.txt
merged_pr charliebot/task-merged 6498 "$MERGED_AT"
run_list
[[ $RUN_STATUS == 0 ]] || fail "the list exited $RUN_STATUS"
expect_no_claim charliebot/task-merged
expect_notice "inflight-files: dropped the claim of branch charliebot/task-merged (merged pull request #6498 at $MERGED_AT)"

# The same branch, with one commit made after the merge, keeps its committed claim.
new_case merged-later-commit
add_worktree merged charliebot/task-merged
write_files "$WT" merged/old.txt merged/new.txt
commit_at "$WT" "$OLD_WORK" "merged: old work" merged/old.txt
merged_pr charliebot/task-merged 6498 "$MERGED_AT"
commit_at "$WT" "$RECENT_WORK" "merged: work after the merge" merged/new.txt
run_list
[[ $RUN_STATUS == 0 ]] || fail "the list exited $RUN_STATUS"
expect_claim merged/old.txt charliebot/task-merged
expect_claim merged/new.txt charliebot/task-merged
expect_no_notice "dropped the claim of branch"

# A pull request closed without a merge is no merge: its branch keeps its committed claim.
new_case closed-unmerged
tagged_worktree 1c2d3e4f charliebot/task-unmerged
write_files "$WT" unmerged/old.txt
commit_at "$WT" "$OLD_WORK" "unmerged: old work" unmerged/old.txt
closed_pr charliebot/task-unmerged 6499
session_with_run task-unmerged 1c2d3e4f "$WT"
run_list
[[ $RUN_STATUS == 0 ]] || fail "the list exited $RUN_STATUS"
expect_claim unmerged/old.txt charliebot/task-unmerged
expect_no_notice "dropped the claim of branch"

# The merged list is read past its first page: the one merge after the branch's commit is the 101st closed pull request.
new_case merged-second-page
add_worktree merged charliebot/task-merged
write_files "$WT" merged/old.txt
commit_at "$WT" "$BEFORE_MERGE" "merged: old work" merged/old.txt
for ((i = 0; i < 100; i++)); do
  printf '{"number": %d, "head": {"ref": "charliebot/task-merged"}, "merged_at": null}\n' "$((7000 + i))"
done >"$CASE_GH/closed.ndjson"
merged_pr charliebot/task-merged 6498 "$MERGED_AT"
run_list
[[ $RUN_STATUS == 0 ]] || fail "the list exited $RUN_STATUS"
expect_no_claim charliebot/task-merged
expect_notice "(merged pull request #6498 at $MERGED_AT)"

# A gh error while reading the merged pull requests stops the list, and the error names the branch.
new_case merged-gh-failure
add_worktree merged charliebot/task-merged
write_files "$WT" merged/old.txt
commit_at "$WT" "$BEFORE_MERGE" "merged: old work" merged/old.txt
merged_pr charliebot/task-merged 6498 "$MERGED_AT"
touch "$CASE_GH/fail-merged"
run_list
[[ $RUN_STATUS != 0 ]] || fail "the list exited 0 after a gh failure"
expect_notice "cannot read the merged pull request condition for branch charliebot/task-merged"

# The k57 case as found: a worktree with uncommitted changes, whose task is open and whose run names it, keeps its
# claim on the committed and the uncommitted paths. Its branch is ahead of main and has no pull request.
new_case k57-open-task
tagged_worktree 3a5f7e01 charliebot/task-k57
write_files "$WT" k57/committed.txt
commit_at "$WT" "$OLD_WORK" "k57: committed work" k57/committed.txt
printf 'edited\n' >"$WT/k57/committed.txt"
write_files "$WT" k57/untracked.txt
session_with_run task-k57 3a5f7e01 "$WT"
run_list
[[ $RUN_STATUS == 0 ]] || fail "the list exited $RUN_STATUS"
expect_claim k57/committed.txt charliebot/task-k57
expect_claim k57/untracked.txt charliebot/task-k57

# An open task keeps the uncommitted paths of a worktree whose branch merged: the merge drops only the committed paths.
new_case merged-open-task
tagged_worktree 4b6e8f12 charliebot/task-merged
write_files "$WT" merged/old.txt
commit_at "$WT" "$OLD_WORK" "merged: old work" merged/old.txt
merged_pr charliebot/task-merged 6498 "$MERGED_AT"
write_files "$WT" merged/dirty.txt
session_with_run task-merged 4b6e8f12 "$WT"
run_list
[[ $RUN_STATUS == 0 ]] || fail "the list exited $RUN_STATUS"
expect_claim merged/dirty.txt charliebot/task-merged
if printf '%s\n' "$RUN_OUT" | awk -F'\t' '$1 == "merged/old.txt" { found = 1 } END { exit !found }'; then
  fail "the merged branch still claims its committed path"
fi
expect_notice "inflight-files: dropped the claim of branch charliebot/task-merged (merged pull request #6498 at $MERGED_AT)"

# A closed task with no process and no open pull request claims no path, committed or uncommitted.
new_case closed-task
tagged_worktree 5c7f9023 charliebot/task-closed
write_files "$WT" closed/committed.txt
commit_at "$WT" "$OLD_WORK" "closed: committed work" closed/committed.txt
write_files "$WT" closed/untracked.txt
session_with_run task-closed 5c7f9023 "$WT" task_closed
run_list
[[ $RUN_STATUS == 0 ]] || fail "the list exited $RUN_STATUS"
expect_no_claim charliebot/task-closed

# An open pull request on a merged head keeps the branch's committed claim: the merge rule does not apply to it.
new_case merged-open-pr
add_worktree merged charliebot/task-merged
write_files "$WT" merged/old.txt
commit_at "$WT" "$OLD_WORK" "merged: old work" merged/old.txt
merged_pr charliebot/task-merged 6498 "$MERGED_AT"
open_pr 6501 charliebot/task-merged false "$RECENT_UPDATE"
run_list
[[ $RUN_STATUS == 0 ]] || fail "the list exited $RUN_STATUS"
expect_claim merged/old.txt charliebot/task-merged
expect_no_notice "dropped the claim of branch"

# The executed form with no INFLIGHT_LOCAL_ONLY_DIR exits 0 and prints a local-only claim with its commit. The run keeps
# the commit's pack in a directory of its own, which is removed when the run exits.
new_case standalone-local-only
tagged_worktree 6d80a134 charliebot/task-standalone
write_files "$WT" standalone/committed.txt
commit_at "$WT" "$OLD_WORK" "standalone: committed work" standalone/committed.txt
session_with_run task-standalone 6d80a134 "$WT"
run_list_standalone
[[ $RUN_STATUS == 0 ]] || fail "the standalone list exited $RUN_STATUS"
expect_claim standalone/committed.txt charliebot/task-standalone
printf '%s\n' "$RUN_OUT" \
  | awk -F'\t' '$1 == "standalone/committed.txt" && $3 ~ /local-only$/ && NF == 4 && $4 ~ /^[0-9a-f]{40}$/ {
      found = 1 } END { exit !found }' \
  || fail "the claim carries no local-only field and commit"
[[ -z $LEFTOVER ]] || fail "the standalone run left $LEFTOVER in its temporary directory"

# A local-only commit's pack stays in INFLIGHT_LOCAL_ONLY_DIR under the commit's name, with no temporary file beside it,
# and the run writes no failure line to stderr.
new_case local-only-pack-kept
tagged_worktree 7e91b2c4 charliebot/task-kept
write_files "$WT" kept/committed.txt
commit_at "$WT" "$OLD_WORK" "kept: committed work" kept/committed.txt
session_with_run task-kept 7e91b2c4 "$WT"
run_list
[[ $RUN_STATUS == 0 ]] || fail "the list exited $RUN_STATUS"
kept_tip=$(printf '%s\n' "$RUN_OUT" \
  | awk -F'\t' '$1 == "kept/committed.txt" && $3 ~ /local-only$/ && NF == 4 { print $4 }')
[[ $kept_tip =~ ^[0-9a-f]{40}$ ]] || fail "the claim carries no local-only commit"
[[ -s $CASE_DIR/local-only.parallel/$kept_tip.pack ]] || fail "no pack of commit $kept_tip was kept"
[[ -z $(ls -A -- "$CASE_DIR/local-only.parallel" | grep -v "^$kept_tip\.pack\$") ]] \
  || fail "the pack directory holds more than the pack: $(ls -A -- "$CASE_DIR/local-only.parallel")"
if grep -qE '^(mv|rm): |^cannot ' <<<"$RUN_ERR"; then
  fail "the list wrote a failure to stderr: $RUN_ERR"
fi

# A draft last updated before the window claims no file, makes no files request, and its notice names it.
new_case old-draft-skipped
open_pr 5566 charliebot/task-old-draft true "$OLD_UPDATE"
pr_files 5566 old/draft.txt
run_list
[[ $RUN_STATUS == 0 ]] || fail "the list exited $RUN_STATUS"
expect_no_claim charliebot/task-old-draft
expect_no_files_request 5566
skipped_notice="inflight-files: skipped draft pull request #5566 on branch charliebot/task-old-draft"
expect_notice "$skipped_notice (last updated $OLD_UPDATE)"

# A ready pull request claims its files at any age, and no notice names it as skipped.
new_case old-ready-claims
open_pr 5570 charliebot/task-old-ready false "$OLD_UPDATE"
pr_files 5570 old/ready.txt
run_list
[[ $RUN_STATUS == 0 ]] || fail "the list exited $RUN_STATUS"
expect_claim old/ready.txt charliebot/task-old-ready
expect_files_request 5570
expect_no_notice "skipped draft"

# A draft last updated within the window claims its files.
new_case recent-draft-claims
open_pr 6027 charliebot/task-recent-draft true "$RECENT_UPDATE"
pr_files 6027 recent/draft.txt
run_list
[[ $RUN_STATUS == 0 ]] || fail "the list exited $RUN_STATUS"
expect_claim recent/draft.txt charliebot/task-recent-draft
expect_files_request 6027
expect_no_notice "skipped draft"

# An old draft whose branch an open task's worktree holds: the worktree's committed path is claimed, and the draft's
# file is not.
new_case old-draft-open-task
tagged_worktree 7e91b245 charliebot/task-open-draft
write_files "$WT" open/committed.txt
commit_at "$WT" "$OLD_WORK" "open: committed work" open/committed.txt
session_with_run task-open-draft 7e91b245 "$WT"
open_pr 6441 charliebot/task-open-draft true "$OLD_UPDATE"
pr_files 6441 open/draft.txt
run_list
[[ $RUN_STATUS == 0 ]] || fail "the list exited $RUN_STATUS"
expect_claim open/committed.txt charliebot/task-open-draft
expect_no_path_claim open/draft.txt charliebot/task-open-draft
expect_no_files_request 6441

# The same open task, whose head also has a merged pull request after its commit: the skipped draft does not let that
# merge drop the committed path that the open task keeps.
new_case old-draft-open-task-merged-head
tagged_worktree 7e91b245 charliebot/task-open-draft
write_files "$WT" open/committed.txt
commit_at "$WT" "$OLD_WORK" "open: committed work" open/committed.txt
merged_pr charliebot/task-open-draft 6400 "$MERGED_AT"
session_with_run task-open-draft 7e91b245 "$WT"
open_pr 6441 charliebot/task-open-draft true "$OLD_UPDATE"
run_list
[[ $RUN_STATUS == 0 ]] || fail "the list exited $RUN_STATUS"
expect_claim open/committed.txt charliebot/task-open-draft
expect_no_notice "dropped the claim of branch"

# A failed read of the open pull requests stops the list with its message.
new_case open-list-failure
touch "$CASE_GH/fail-open"
run_list
[[ $RUN_STATUS != 0 ]] || fail "the list exited 0 after a gh failure"
expect_notice "cannot read the open pull request condition"

# A failed read of one open pull request's files is a failed parallel worker: the list stops with that pull request's
# message and a non-zero status, and the other pull request's claim is not printed past the failure.
new_case open-files-failure
open_pr 41 charliebot/task-files-a false "$RECENT_WORK"
open_pr 42 charliebot/task-files-b false "$RECENT_WORK"
pr_files 41 files/a.txt
pr_files 42 files/b.txt
touch "$CASE_GH/fail-files"
run_list
[[ $RUN_STATUS != 0 ]] || fail "the list exited 0 after a gh failure on the files of a pull request"
expect_notice "cannot read the open pull request condition for PR 41"
[[ $RUN_OUT != *files/b.txt* ]] || fail "the list printed a claim after the failed pull request: $RUN_OUT"

# A task worktree's tag names its creating run, so the owner is the one run record that the tag names. Twenty thousand
# foreign run records stay unread, one of them broken, and every candidate resolves from its tagged run: the list opens
# exactly the three tagged run records of the open tasks, and none of the two closed tasks' records or the foreign ones.
new_case tagged-owners-short-path
foreign=$CASE_HOME/sessions/foreign/data/runs
dirs=()
for ((i = 0; i < 20000; i++)); do
  printf -v name '9%07d' "$i"
  dirs+=("$foreign/$name")
done
for ((i = 0; i < 20000; i += 2000)); do
  mkdir -p -- "${dirs[@]:i:2000}"
done
for ((i = 0; i < 20000; i++)); do
  printf '{"id": "9%07d", "worktree_path": "/elsewhere/%d"}\n' "$i" "$i" >"${dirs[i]}/metadata.json"
done
printf '{"id": "broken"' >"${dirs[0]}/metadata.json"
tags=(1a2b3c4d 2b3c4d5e 3c4d5e6f 4d5e6f70 5e6f7081)
for n in 0 1 2 3 4; do
  tag=${tags[n]}
  branch=charliebot/task-$((1796000001 + n))-$tag
  add_worktree "${branch//\//-}" "$branch"
  write_files "$WT" "t$n/committed.txt"
  commit_at "$WT" "$OLD_WORK" "t$n: committed work" "t$n/committed.txt"
  if (( n % 2 )); then
    session_with_run "task-$n" "$tag" "$WT" task_closed
  else
    session_with_run "task-$n" "$tag" "$WT"
  fi
done
command -v strace >/dev/null || {
  printf 'inflight-files test %s: strace is required to count the run records read\n' "$CASE_NAME" >&2
  exit 1
}
RUN_STATUS=0
mkdir -p -- "$CASE_DIR/local-only"
env PATH="$TMP_ROOT/bin:$PATH" GH_STATE="$CASE_GH" CHARLIEBOT_HOME="$CASE_HOME" \
  INFLIGHT_LOCAL_ONLY_DIR="$CASE_DIR/local-only" \
  strace -f -e trace=openat -o "$CASE_DIR/strace.log" "$CASE_REPO/dev/improve/inflight-files.sh" "improve/test/" \
  >"$CASE_DIR/out" 2>"$CASE_DIR/err" || RUN_STATUS=$?
RUN_OUT=$(<"$CASE_DIR/out")
RUN_ERR=$(<"$CASE_DIR/err")
[[ $RUN_STATUS == 0 ]] || fail "the list exited $RUN_STATUS"
reads=$(grep -cE 'openat\(.*/data/runs/[^/"]+/metadata\.json"' "$CASE_DIR/strace.log" || true)
(( reads == 3 )) || fail "the list read $reads run records, not the three that the open tasks' tags name"
expect_claim t0/committed.txt charliebot/task-1796000001-1a2b3c4d
expect_claim t2/committed.txt charliebot/task-1796000003-3c4d5e6f
expect_claim t4/committed.txt charliebot/task-1796000005-5e6f7081
expect_no_claim charliebot/task-1796000002-2b3c4d5e
expect_no_claim charliebot/task-1796000004-4d5e6f70
expect_no_notice "dropped the claim of worktree"

# A worktree whose name carries no tag is named by no task, even when an open task's run record names it: the list opens
# no run record for it. Its old commit ahead of origin/main claims nothing, and stderr names it with its newest time.
new_case unresolved-old-commit
add_worktree plainwt charliebot/task-plain
write_files "$WT" plain/committed.txt
commit_at "$WT" "$OLD_WORK" "plain: committed work" plain/committed.txt
session_with_run task-plain 0d1e2f3a "$WT"
run_list
[[ $RUN_STATUS == 0 ]] || fail "the list exited $RUN_STATUS"
expect_no_claim charliebot/task-plain
expect_notice "inflight-files: dropped the claim of worktree $WT (branch charliebot/task-plain;"
expect_notice "newest time: $OLD_WORK"

# The same unresolved worktree with a commit inside the window claims its committed path.
new_case unresolved-new-commit
add_worktree plainwt charliebot/task-plain
write_files "$WT" plain/committed.txt
commit_at "$WT" "$RECENT_WORK" "plain: committed work" plain/committed.txt
run_list
[[ $RUN_STATUS == 0 ]] || fail "the list exited $RUN_STATUS"
expect_claim plain/committed.txt charliebot/task-plain
expect_no_notice "dropped the claim of worktree"

# The unresolved worktree with an old commit claims both its committed path and a new untracked path.
new_case unresolved-new-untracked
add_worktree plainwt charliebot/task-plain
write_files "$WT" plain/committed.txt
commit_at "$WT" "$OLD_WORK" "plain: committed work" plain/committed.txt
write_files "$WT" plain/untracked.txt
run_list
[[ $RUN_STATUS == 0 ]] || fail "the list exited $RUN_STATUS"
expect_claim plain/committed.txt charliebot/task-plain
expect_claim plain/untracked.txt charliebot/task-plain
expect_no_notice "dropped the claim of worktree"

# A tagged run record that is invalid stops the list with its message.
new_case tagged-invalid-record
add_worktree charliebot-task-1796000009-6f708192 charliebot/task-1796000009-6f708192
write_files "$WT" bad/committed.txt
commit_at "$WT" "$OLD_WORK" "bad: committed work" bad/committed.txt
session_with_run task-bad 6f708192 "$WT"
printf '{"id": "6f708192-run"' >"$CASE_HOME/sessions/task-bad/data/runs/6f708192-run/metadata.json"
run_list
[[ $RUN_STATUS != 0 ]] || fail "the list exited 0 after an invalid run record"
expect_notice "a run or task record is unreadable or invalid"

# A tagged worktree on a sessions directory with no session is no refusal. No open task's run names it, so it is
# closed: its recent commit claims nothing, and no notice names it. This is the accepted exception to the 7-day claim:
# a run that ended between the worktree add and the worktree_path write leaves no record, and no run can resume such a
# worktree.
new_case tagged-empty-sessions
tagged_worktree 8f902c34 charliebot/task-empty
write_files "$WT" empty/committed.txt
commit_at "$WT" "$RECENT_WORK" "empty: committed work" empty/committed.txt
run_list
[[ $RUN_STATUS == 0 ]] || fail "the list exited $RUN_STATUS on a sessions directory with no session"
expect_no_claim charliebot/task-empty
expect_no_notice "dropped the claim of worktree"

# A tagged worktree that no open task's run names is closed, so its recent commit claims nothing, and the untagged
# worktree beside it keeps its no_task notice. The tagged worktree's run sits in a closed task, which the owner lookup
# does not open.
new_case tagged-no-open-run
tagged_worktree 0b1c2d3e charliebot/task-closed-run
TAGGED=$WT
write_files "$WT" closed-run/committed.txt
commit_at "$WT" "$RECENT_WORK" "closed-run: committed work" closed-run/committed.txt
session_with_run task-closed-run 0b1c2d3e "$WT" task_closed
add_worktree plainwt charliebot/task-plain
PLAIN=$WT
write_files "$WT" plain/committed.txt
commit_at "$WT" "$OLD_WORK" "plain: committed work" plain/committed.txt
run_list
[[ $RUN_STATUS == 0 ]] || fail "the list exited $RUN_STATUS"
expect_no_claim charliebot/task-closed-run
expect_no_claim charliebot/task-plain
expect_no_notice "dropped the claim of worktree $TAGGED"
expect_notice "inflight-files: dropped the claim of worktree $PLAIN (branch charliebot/task-plain;"

# The owner walk splits the open tasks' session directories into parallel chunks. An open task whose run sits among
# twelve other open sessions keeps the claim of its old committed path, which no other rule keeps.
new_case tagged-across-chunks
tagged_worktree 9a013d45 charliebot/task-chunks
write_files "$WT" chunks/committed.txt
commit_at "$WT" "$OLD_WORK" "chunks: committed work" chunks/committed.txt
for n in 1 2 3 4 5 6 7 8 9 10 11 12; do
  session_with_run "task-filler-$n" "0000000$n" "$CASE_DIR/worktrees/elsewhere-$n"
done
session_with_run task-chunks 9a013d45 "$WT"
run_list
[[ $RUN_STATUS == 0 ]] || fail "the list exited $RUN_STATUS"
expect_claim chunks/committed.txt charliebot/task-chunks

# k137: a registered worktree whose directory exists but whose .git entry is absent has no git-defined uncommitted
# state. The scan skips its dirty-path read with a notice naming the worktree, the branch and the reason, exits 0,
# and the branch's committed claim still prints.
new_case k137-missing-git-entry
tagged_worktree a1b2c3d4 charliebot/task-k137-stale
write_files "$WT" k137/committed.txt
commit_at "$WT" "$OLD_WORK" "k137: committed work" k137/committed.txt
session_with_run task-k137 a1b2c3d4 "$WT"
rm -f -- "$WT/.git"
run_list
[[ $RUN_STATUS == 0 ]] || fail "the list exited $RUN_STATUS"
expect_claim k137/committed.txt charliebot/task-k137-stale
expect_notice "inflight-files: skipped the dirty-path scan of worktree $WT (branch charliebot/task-k137-stale): its .git entry is absent"

# The same stale registration with ordinary files in its directory: they are not a dirty checkout, so the list names
# no path for them and still exits 0.
new_case k137-ordinary-files
tagged_worktree b2c3d4e5 charliebot/task-k137-files
write_files "$WT" k137-files/ordinary.txt k137-files/other.txt
session_with_run task-k137-files b2c3d4e5 "$WT"
rm -f -- "$WT/.git"
run_list
[[ $RUN_STATUS == 0 ]] || fail "the list exited $RUN_STATUS"
[[ -z $RUN_OUT ]] || fail "the list claims ordinary files of a worktree with no .git entry: $RUN_OUT"
expect_notice "inflight-files: skipped the dirty-path scan of worktree $WT (branch charliebot/task-k137-files): its .git entry is absent"

# A .git entry that exists but points nowhere is not the absent case: the dirty read still fails closed, and the
# failure names the worktree.
new_case k137-malformed-git-entry
tagged_worktree c3d4e5f6 charliebot/task-k137-bad
write_files "$WT" k137-bad/committed.txt
commit_at "$WT" "$OLD_WORK" "k137-bad: committed work" k137-bad/committed.txt
session_with_run task-k137-bad c3d4e5f6 "$WT"
printf 'gitdir: /nonexistent\n' >"$WT/.git"
run_list
[[ $RUN_STATUS != 0 ]] || fail "the list exited 0 after a malformed .git entry"
expect_notice "cannot read the changed paths of worktree $WT"

# A worktree directory removed after its registration does not stop the list: the dirty read's directory guard
# already skips it, and the branch's committed claim still prints.
new_case k137-removed-directory
tagged_worktree d4e5f6a7 charliebot/task-k137-gone
write_files "$WT" k137-gone/committed.txt
commit_at "$WT" "$OLD_WORK" "k137-gone: committed work" k137-gone/committed.txt
session_with_run task-k137-gone d4e5f6a7 "$WT"
rm -rf -- "$WT"
run_list
[[ $RUN_STATUS == 0 ]] || fail "the list exited $RUN_STATUS"
expect_claim k137-gone/committed.txt charliebot/task-k137-gone

# A registered path replaced by a regular file is no directory, so it has no dirty state: the list skips its dirty read
# as it does for a removed directory, and the branch's committed claim still prints, alone.
new_case k137-path-is-a-file
tagged_worktree 4a5b6c7d charliebot/task-k137-file
write_files "$WT" k137-file/committed.txt
commit_at "$WT" "$OLD_WORK" "k137-file: committed work" k137-file/committed.txt
session_with_run task-k137-file 4a5b6c7d "$WT"
rm -rf -- "$WT"
printf 'not a checkout\n' >"$WT"
run_list
[[ $RUN_STATUS == 0 ]] || fail "the list exited $RUN_STATUS"
expect_claim k137-file/committed.txt charliebot/task-k137-file
[[ $(grep -c . <<<"$RUN_OUT") == 1 ]] || fail "the list names more than the committed claim: $RUN_OUT"

# The dirty-mtime read of the no-record rule skips the same way: a stale worktree that no task names keeps no claim
# from the ordinary files in its directory, its old commit alone decides the window, and stderr names both notices.
new_case k137-no-record-mtime
add_worktree plainwt charliebot/task-k137-plain
write_files "$WT" k137-plain/committed.txt
commit_at "$WT" "$OLD_WORK" "k137-plain: committed work" k137-plain/committed.txt
write_files "$WT" k137-plain/ordinary.txt
rm -f -- "$WT/.git"
run_list
[[ $RUN_STATUS == 0 ]] || fail "the list exited $RUN_STATUS"
expect_no_claim charliebot/task-k137-plain
expect_notice "inflight-files: skipped the dirty-path scan of worktree $WT (branch charliebot/task-k137-plain): its .git entry is absent"
expect_notice "inflight-files: dropped the claim of worktree $WT (branch charliebot/task-k137-plain;"

# A registered worktree with no .git entry, inside another git repository: git would read that enclosing repository,
# so its dirty file and the worktree's ordinary files would be claimed for the branch. The scan skips the dirty read
# instead, and the list prints nothing.
new_case k137-enclosing-repository
git init -q --initial-branch=main "$CASE_DIR/worktrees"
write_files "$CASE_DIR/worktrees" enclosing.txt
commit_at "$CASE_DIR/worktrees" "$OLD_WORK" "enclosing repository" enclosing.txt
printf 'changed\n' >"$CASE_DIR/worktrees/enclosing.txt"
tagged_worktree e5f6a7b8 charliebot/task-k137-enclosing
write_files "$WT" k137-enclosing/ordinary.txt
session_with_run task-k137-enclosing e5f6a7b8 "$WT"
rm -f -- "$WT/.git"
run_list
[[ $RUN_STATUS == 0 ]] || fail "the list exited $RUN_STATUS"
[[ -z $RUN_OUT ]] || fail "the list claims paths of an enclosing repository or ordinary files: $RUN_OUT"
expect_notice "inflight-files: skipped the dirty-path scan of worktree $WT (branch charliebot/task-k137-enclosing): its .git entry is absent"

# A worktree directory that cannot be searched, or one below such a directory, has an unreadable .git entry, not an
# absent one: git fails on it, so the list fails closed as it does for any other unreadable checkout. The modes go back
# before the checks, so the suite's cleanup can remove the directories. Root searches every directory, so the cases run
# only for a user that is not root.
if (( EUID != 0 )); then
  new_case k137-unsearchable-directory
  tagged_worktree f6a7b8c9 charliebot/task-k137-locked
  write_files "$WT" k137-locked/committed.txt
  commit_at "$WT" "$OLD_WORK" "k137-locked: committed work" k137-locked/committed.txt
  session_with_run task-k137-locked f6a7b8c9 "$WT"
  chmod 000 -- "$WT"
  run_list
  chmod 755 -- "$WT"
  [[ $RUN_STATUS != 0 ]] || fail "the list exited 0 with a worktree directory that cannot be searched"
  expect_notice "cannot read the changed paths of worktree $WT"

  # A worktree below a directory that cannot be searched looks missing to the shell, but its absence is not proven, so
  # the list fails closed rather than skipping its dirty read as an absent checkout.
  new_case k137-unsearchable-parent
  mkdir -p -- "$CASE_DIR/locked"
  WT=$CASE_DIR/locked/charliebot-task-1796000100-0a1b2c3d
  git -C "$CASE_REPO" worktree add -q -b charliebot/task-k137-parent "$WT" main
  write_files "$WT" k137-parent/committed.txt
  commit_at "$WT" "$OLD_WORK" "k137-parent: committed work" k137-parent/committed.txt
  session_with_run task-k137-parent 0a1b2c3d "$WT"
  chmod 000 -- "$CASE_DIR/locked"
  run_list
  chmod 755 -- "$CASE_DIR/locked"
  [[ $RUN_STATUS != 0 ]] || fail "the list exited 0 with a worktree below a directory that cannot be searched"
  expect_notice "cannot read the changed paths of worktree $WT"
  expect_no_notice "its directory is absent"
else
  printf 'inflight-files test: the k137 unsearchable cases are not run as root, which searches every directory\n' >&2
fi

# The direct cases run the functions the script defines when it is sourced. print_claim prints one claim per path, and
# parallel_print_claims prints the same claims for the same paths from one cat-file. Both forms keep the order of the
# paths, flag the path that main lacks on its own line, and refuse an unreadable repository with the same message.
direct_repo=$TMP_ROOT/direct
git init -q --initial-branch=main "$direct_repo"
write_files "$direct_repo" kept.txt other.txt
commit_at "$direct_repo" "$OLD_WORK" "direct: seed" kept.txt other.txt
# print_direct_claims <serial|parallel> <root>: print the claims of the paths kept, gone, other, gone, kept.
print_direct_claims() {
  bash -c '
    set -euo pipefail
    source "$1"
    main_ref=main
    if [[ $3 == serial ]]; then
      for path in kept.txt gone.txt other.txt gone.txt kept.txt; do
        print_claim "$2" "$path" charliebot/task-direct no
      done
    else
      printf "%s\n" kept.txt gone.txt other.txt gone.txt kept.txt | parallel_print_claims "$2" charliebot/task-direct no
    fi
  ' _ "$KIT_DIR/inflight-files.sh" "$2" "$1"
}
serial_claims=$(print_direct_claims serial "$direct_repo") || fail "print_claim exited $?"
parallel_claims=$(print_direct_claims parallel "$direct_repo") || fail "parallel_print_claims exited $?"
[[ $serial_claims == "$parallel_claims" ]] || fail "the two forms print different claims: $parallel_claims"
want=$(printf '%s\t%s\n' kept.txt charliebot/task-direct \
  gone.txt "charliebot/task-direct	absent-on-origin-main" \
  other.txt charliebot/task-direct \
  gone.txt "charliebot/task-direct	absent-on-origin-main" \
  kept.txt charliebot/task-direct)
[[ $serial_claims == "$want" ]] || fail "print_claim lines are not the paths in order: $serial_claims"

# An unreadable repository stops both forms with the same stderr: git's own message, then the refusal.
bad_repo=$TMP_ROOT/no-such-repo
serial_refusal=0
serial_err=$(bash -c '
  set -euo pipefail
  source "$1"
  main_ref=main
  print_claim "$2" kept.txt charliebot/task-direct no
' _ "$KIT_DIR/inflight-files.sh" "$bad_repo" 2>&1) || serial_refusal=$?
parallel_refusal=0
parallel_err=$(bash -c '
  set -euo pipefail
  source "$1"
  main_ref=main
  printf "%s\n" kept.txt | parallel_print_claims "$2" charliebot/task-direct no
' _ "$KIT_DIR/inflight-files.sh" "$bad_repo" 2>&1) || parallel_refusal=$?
(( serial_refusal != 0 && parallel_refusal != 0 )) || fail "a form read an unreadable repository"
[[ $serial_err == "$parallel_err" ]] || fail "the refusals differ: $serial_err / $parallel_err"

# A commit with no patch id keeps its claim, and a commit that lands on the branch between the reads of the list is in
# none of them. The git stub answers the reads of a branch of one commit, TIP, and of LATE, a commit that lands after
# the patch-id read. Mode no-id gives TIP no patch id. Mode race gives TIP one, and LATE none. A read that names
# the branch by name sees the branch's head, LATE included; a read that names the sha branch_local_only resolved sees
# TIP only.
# Both forms print TIP's path with the branch, and no read leaves the list with an error.
CASE_NAME=direct-without-patch-id
direct_stub_err=$TMP_ROOT/stub-err
direct_stub_out=$(bash -c '
  set -euo pipefail
  source "$1"
  STUB_TIP=tipsha STUB_LATE=latesha STUB_BRANCH=charliebot/task-stub
  git() {
    if [[ $1 == -C ]]; then
      shift 2
    fi
    case $1 in
      diff)
        printf "committed.txt\n"
        ;;
      patch-id)
        cat >/dev/null
        if [[ $STUB_MODE == race ]]; then
          printf "idtip %s\n" "$STUB_TIP"
        fi
        ;;
      log)
        [[ " $* " == *" --name-only "* ]] || return 0
        [[ " $* " == *" --no-merges "* ]] || printf "name-only read without --no-merges\n" >&2
        printf "\001%s\n\ncommitted.txt\n" "$STUB_TIP"
        if [[ $STUB_MODE == race && ${@: -1} == *"..$STUB_BRANCH" ]]; then
          printf "\001%s\n\nlate.txt\n" "$STUB_LATE"
        fi
        ;;
      *)
        printf "git stub: unexpected call: %s\n" "$*" >&2
        return 2
        ;;
    esac
  }
  branch_local_only() {
    branch_tip=$STUB_TIP
    branch_is_local_only=no
  }
  print_claim() {
    printf "%s\t%s\n" "$2" "$3"
  }
  parallel_print_claims() {
    local path
    while IFS= read -r path; do
      [[ -n $path ]] || continue
      printf "%s\t%s\n" "$path" "$2"
    done
  }
  for STUB_MODE in no-id race; do
    printf "%s serial\n" "$STUB_MODE"
    list_committed_paths /repo main "$STUB_BRANCH"
    printf "%s parallel\n" "$STUB_MODE"
    parallel_list_committed_paths /repo main "$STUB_BRANCH"
  done
' _ "$KIT_DIR/inflight-files.sh" 2>"$direct_stub_err") \
  || fail "the lists stopped with an error: $(cat -- "$direct_stub_err")"
[[ ! -s $direct_stub_err ]] || fail "a read broke the list's rules: $(cat -- "$direct_stub_err")"
direct_stub_want=$(printf "%s\n" "no-id serial" $'committed.txt\tcharliebot/task-stub' "no-id parallel" \
  $'committed.txt\tcharliebot/task-stub' "race serial" $'committed.txt\tcharliebot/task-stub' "race parallel" \
  $'committed.txt\tcharliebot/task-stub')
[[ $direct_stub_out == "$direct_stub_want" ]] || fail "the lists print: $direct_stub_out"

# worktree_process_state answers yes for a target that is the worktree or a path inside it, and no for a sibling whose
# name only starts with the worktree's name. The readlink stand-in names two process directories.
direct_state=$(bash -c '
  set -euo pipefail
  source "$1"
  readlink() { printf "%s\n" /tmp/wt-a/x /tmp/wt-ab; }
  worktree_process_state /tmp/wt-a
  worktree_process_state /tmp/wt-ab
  worktree_process_state /tmp/wt-abc
  worktree_process_state /tmp/wt
' _ "$KIT_DIR/inflight-files.sh") || fail "worktree_process_state exited $?"
[[ $direct_state == $'yes\nyes\nno\nno' ]] || fail "worktree_process_state answers: $direct_state"

# The reads of an ssh origin. The ssh stand-in answers as $SSH_MODE says: `timeout-once` times out on its first call and
# then serves the bare origin, `timeout` always times out, and `refused` refuses the login. It logs one line per call.
mkdir -p -- "$TMP_ROOT/ssh-bin"
cat >"$TMP_ROOT/ssh-bin/ssh" <<'EOF'
#!/usr/bin/env bash
printf 'call\n' >>"$SSH_STATE/calls"
if [[ $SSH_MODE == refused ]]; then
  printf 'git@github.com: Permission denied (publickey).\n' >&2
  exit 255
fi
if [[ $SSH_MODE == timeout || $(wc -l <"$SSH_STATE/calls") == 1 ]]; then
  printf 'ssh: connect to host github.com port 22: Connection timed out\n' >&2
  exit 255
fi
exec git upload-pack "$SSH_ORIGIN"
EOF
chmod +x "$TMP_ROOT/ssh-bin/ssh"

# ssh_case <mode>: run the list of a fixture whose origin is reached through the ssh stand-in.
ssh_case() {
  new_case "ssh-$1"
  git -C "$CASE_REPO" remote set-url origin git@github.com:chnlich/charlie-bot.git
  SSH_MODE=$1 SSH_STATE=$CASE_DIR SSH_ORIGIN=$CASE_DIR/origin.git PATH="$TMP_ROOT/ssh-bin:$PATH" run_list_standalone
  SSH_CALLS=$(wc -l <"$CASE_DIR/calls")
}

ssh_case timeout-once
[[ $RUN_STATUS == 0 ]] || fail "the list exited $RUN_STATUS"
ssh_case timeout
[[ $RUN_STATUS != 0 && $SSH_CALLS == 3 ]] || fail "exit $RUN_STATUS after $SSH_CALLS ssh calls"
expect_notice 'last git error: ssh: connect to host github.com port 22: Connection timed out'
ssh_case refused
[[ $RUN_STATUS != 0 && $SSH_CALLS == 1 ]] || fail "exit $RUN_STATUS after $SSH_CALLS ssh calls"

printf 'inflight-files tests passed\n'
