#!/usr/bin/env bash
# The two merge-safety checks of the improve kit against synthetic git repositories, through github-post.sh pr-merge.
#
# The main-movement gate (main-movement.sh) refuses a merge when origin/main holds a commit that the pull request's head
# lacks and that changes a file the pull request changes: exit 77, nothing merged, no merge request. The claim check
# (claim-check.sh) judges a claim that the list marks absent-on-origin-main like any other claim once origin/main has
# the path, and names the stale marker on stderr. The replays of PR 6129 and PR 6147 are in
# merge-safety-replay.test.sh.
#
#   dev/improve/merge-safety.test.sh
set -euo pipefail

source "$(dirname -- "${BASH_SOURCE[0]}")/merge-safety-lib.sh"
merge_safety_init

# case 1: origin/main gains a commit that changes a file the pull request changes. The gate refuses before the landing
# queue, names the commit and the file, and sends no merge request.
case_name='a main commit that changes a PR file after the head base refuses by name, with no merge request'
new_world
pr_head seed.txt 10 "topic edit"
land_on_main seed.txt 1 "main edit"
set_pr "$HEAD_SHA" '[{"filename":"seed.txt"}]'
run_merge
(( got == 77 )) || fail_case "exit $got, want 77"
grep -qF "origin/main commit $MAIN_SHA changes seed.txt, which the pull request changes" "$TMP_ROOT/err" \
  || fail_case "the refusal does not name the commit and the file"
grep -qF 'rebase the pull request onto origin/main and get a new review' "$TMP_ROOT/err" \
  || fail_case "the refusal does not tell the round to rebase and get a new review"
sent_merge && fail_case "a merge request was sent"

# case 2: origin/main gains a commit that changes only other files. The merge proceeds as it did before the gate.
case_name='a main commit that changes only other files proceeds as before'
new_world
pr_head seed.txt 10 "topic edit"
land_on_main other.txt 1 "landed"
set_pr "$HEAD_SHA" '[{"filename":"seed.txt"}]'
run_merge
(( got == 0 )) || fail_case "exit $got, want 0"
sent_merge || fail_case "no merge request was sent"
grep -qxF 'State: MERGED' "$TMP_ROOT/out" || fail_case "the merge is not read back as MERGED"

# case 3: the pull request's head has rebased onto main, so the head contains main's commit. The merge proceeds.
case_name='a head that already contains the commit of main proceeds'
new_world
land_on_main seed.txt 1 "main edit"
git -C "$WORK" fetch -q origin
git -C "$WORK" switch -q -C "$HEAD_BRANCH" origin/main
edit_line "$WORK/seed.txt" 10 "topic edit"
git -C "$WORK" add -- seed.txt
git -C "$WORK" "${GIT_TEST[@]}" commit -q -m "pull request edits seed.txt on main"
HEAD_SHA=$(git -C "$WORK" rev-parse --verify HEAD^{commit})
set_pr "$HEAD_SHA" '[{"filename":"seed.txt"}]'
run_merge
(( got == 0 )) || fail_case "exit $got, want 0"
sent_merge || fail_case "no merge request was sent"

# case 4: a rename counts both of its paths. The pull request renames seed.txt, and main edits the old path, so the gate
# refuses by naming the old path.
case_name='a PR that renames a file names its old path, so a main commit on that path refuses'
new_world
git -C "$WORK" switch -q -C "$HEAD_BRANCH" "$BASE_SHA"
git -C "$WORK" mv seed.txt renamed.txt
edit_line "$WORK/renamed.txt" 10 "topic edit"
git -C "$WORK" add -- renamed.txt
git -C "$WORK" "${GIT_TEST[@]}" commit -q -m "pull request renames seed.txt"
HEAD_SHA=$(git -C "$WORK" rev-parse --verify HEAD^{commit})
land_on_main seed.txt 1 "main edit"
set_pr "$HEAD_SHA" '[{"filename":"renamed.txt","previous_filename":"seed.txt"}]'
run_merge
(( got == 77 )) || fail_case "exit $got, want 77"
grep -qF "origin/main commit $MAIN_SHA changes seed.txt, which the pull request changes" "$TMP_ROOT/err" \
  || fail_case "the refusal does not name the old path"
sent_merge && fail_case "a merge request was sent"

# case 5: the fetch of origin/main fails. The call refuses with the cause named, and sends nothing.
case_name='a failed fetch of origin/main refuses with its cause named'
new_world
pr_head seed.txt 10 "topic edit"
set_pr "$HEAD_SHA" '[{"filename":"seed.txt"}]'
git -C "$WORK" remote set-url origin "$TMP_ROOT/missing.git"
run_merge
(( got == 2 )) || fail_case "exit $got, want 2"
grep -qF 'cannot fetch origin/main for the main-movement check' "$TMP_ROOT/err" \
  || fail_case "the refusal does not name the failed fetch"
sent_merge && fail_case "a merge request was sent"

# case 6: the clone lacks the head commit. The gate refuses with the missing object named, and sends nothing.
case_name='a head that the clone lacks refuses with its cause named'
new_world
set_pr 0123456789abcdef0123456789abcdef01234567 '[{"filename":"seed.txt"}]'
run_merge
(( got == 2 )) || fail_case "exit $got, want 2"
grep -qF 'missing object 0123456789abcdef0123456789abcdef01234567' "$TMP_ROOT/err" \
  || fail_case "the refusal does not name the missing object"
sent_merge && fail_case "a merge request was sent"

# case 7: the claim check on a stale marker. The list marks seed.txt absent-on-origin-main, but origin/main has the
# path. The claimant's local commit conflicts with the PR, so the claim is tested and refuses, and stderr names the
# stale marker.
case_name='a stale absent-on-origin-main marker on a path origin/main has tests the claim, which conflicts'
new_world
claim_commit "$CLAIMANT" seed.txt 5 "claimant edit"
pr_head seed.txt 5 "topic edit"
claim_line seed.txt "$CLAIMANT" absent-on-origin-main,local-only "$CLAIM_TIP"
set_pr "$HEAD_SHA" '[{"filename":"seed.txt"}]'
run_merge
(( got == 2 )) || fail_case "exit $got, want 2"
grep -qF "claimed path seed.txt, claimed by $CLAIMANT: the merge conflicts with its change" "$TMP_ROOT/err" \
  || fail_case "the refusal does not name the conflict with the claimant"
grep -qF "claim marker stale: path seed.txt, claimed by $CLAIMANT" "$TMP_ROOT/err" \
  || fail_case "stderr does not name the stale marker"
sent_merge && fail_case "a merge request was sent"

# case 8: the same stale marker, and a claimant whose local commit merges clean with the PR. The claim passes and stderr
# names both the pass and the stale marker.
case_name='a stale marker whose claim merges clean with the PR passes and names the stale marker'
new_world
claim_commit "$CLAIMANT" seed.txt 1 "claimant edit"
pr_head seed.txt 10 "topic edit"
claim_line seed.txt "$CLAIMANT" absent-on-origin-main,local-only "$CLAIM_TIP"
set_pr "$HEAD_SHA" '[{"filename":"seed.txt"}]'
run_merge
(( got == 0 )) || fail_case "exit $got, want 0"
grep -qF "claim passed: path seed.txt, claimed by $CLAIMANT" "$TMP_ROOT/err" \
  || fail_case "the passed claim is not named"
grep -qF "claim marker stale: path seed.txt, claimed by $CLAIMANT" "$TMP_ROOT/err" \
  || fail_case "stderr does not name the stale marker"
sent_merge || fail_case "no merge request was sent"

# case 9: a fresh absent-on-origin-main marker on a path origin/main lacks. The claim is skipped as before, so no claim
# line appears, and the merge proceeds.
case_name='a fresh absent-on-origin-main marker on a path origin/main lacks skips the claim'
new_world
git -C "$WORK" switch -q -C "$HEAD_BRANCH" "$BASE_SHA"
printf 'new file\n' >"$WORK/change.txt"
edit_line "$WORK/seed.txt" 10 "topic edit"
git -C "$WORK" add -- change.txt seed.txt
git -C "$WORK" "${GIT_TEST[@]}" commit -q -m "pull request adds change.txt"
HEAD_SHA=$(git -C "$WORK" rev-parse --verify HEAD^{commit})
claim_line change.txt "$CLAIMANT" absent-on-origin-main
set_pr "$HEAD_SHA" '[{"filename":"change.txt"},{"filename":"seed.txt"}]'
run_merge
(( got == 0 )) || fail_case "exit $got, want 0"
grep -qF 'claim' "$TMP_ROOT/err" && fail_case "a claim line names the skipped claim"
sent_merge || fail_case "no merge request was sent"

# case 10: a stale marker on uncommitted work. origin/main has the path, and no commit holds the work, so no merge can
# test it: the claim refuses and stderr names the stale marker.
case_name='a stale marker on uncommitted work refuses, because no merge can test that work'
new_world
pr_head seed.txt 10 "topic edit"
claim_line seed.txt "$CLAIMANT" absent-on-origin-main,local-only
set_pr "$HEAD_SHA" '[{"filename":"seed.txt"}]'
run_merge
(( got == 2 )) || fail_case "exit $got, want 2"
grep -qF "claimed path seed.txt, claimed by $CLAIMANT: its work is not on origin" "$TMP_ROOT/err" \
  || fail_case "the refusal does not name the uncommitted claim"
grep -qF "claim marker stale: path seed.txt, claimed by $CLAIMANT" "$TMP_ROOT/err" \
  || fail_case "stderr does not name the stale marker"
sent_merge && fail_case "a merge request was sent"

# case 11: a path whose bytes are not ASCII still matches the pull request's own path list, so the gate names the main
# commit that changes it instead of quoting the path past the match.
case_name='a main commit on a path of non-ASCII bytes refuses'
new_world
pr_head café.txt 1 "topic edit"
land_on_main café.txt 1 "main edit"
set_pr "$HEAD_SHA" '[{"filename":"café.txt"}]'
run_merge
(( got == 77 )) || fail_case "exit $got, want 77"
grep -qF "origin/main commit $MAIN_SHA changes café.txt, which the pull request changes" "$TMP_ROOT/err" \
  || fail_case "the refusal does not name the commit and the non-ASCII path"
sent_merge && fail_case "a merge request was sent"

# case 12: a pull request that is already closed refuses by name, before the merge request. GitHub would merge a closed
# pull request, as it merged PR 6820, so the kit's own state read is what refuses it.
case_name='a closed pull request refuses by name before the merge request'
new_world
pr_head seed.txt 10 "topic edit"
set_pr "$HEAD_SHA" '[{"filename":"seed.txt"}]'
printf 'CLOSED\n' >"$GH_STATE/state"
run_merge
(( got == 2 )) || fail_case "exit $got, want 2"
grep -qF 'PR 5 is CLOSED, not open: nothing was merged.' "$TMP_ROOT/err" \
  || fail_case "the refusal does not name the state"
sent_merge && fail_case "a merge request was sent"

# case 13: a pull request that closes while the call waits for the landing queue turn is refused when the turn comes,
# before the merge request. The state is read after the turn, not at the call's start.
case_name='a pull request closed while it waits for the landing queue turn is refused before the merge request'
new_world
pr_head seed.txt 10 "topic edit"
set_pr "$HEAD_SHA" '[{"filename":"seed.txt"}]'
(cd -- "$WORK" && "$POST" pr-merge 5) >"$TMP_ROOT/out" 2>"$TMP_ROOT/err" &
call=$!
waited=0
until grep -qF 'land queue acquire' "$CALLS_LOG" 2>/dev/null; do
  (( (waited += 1) <= 100 )) || fail_case "the call never asked for the landing queue turn"
  sleep 0.1
done
printf 'CLOSED\n' >"$GH_STATE/state"
touch -- "$TURN_FILE"
got=0
wait "$call" || got=$?
(( got == 2 )) || fail_case "exit $got, want 2"
grep -qF 'PR 5 is CLOSED, not open: nothing was merged.' "$TMP_ROOT/err" \
  || fail_case "the refusal does not name the state"
sent_merge && fail_case "a merge request was sent"

# case 14: a committed local-only claim merge-tested from a subdirectory of the clone, its objects absent from the
# clone so only the pack carries them. The claim check runs wherever pr-merge runs, so its pack import must not
# depend on the caller's directory: the claim that merges clean passes, and no .git appears in the subdirectory.
case_name='a committed local-only claim merge-tested from a subdirectory passes and leaves no .git there'
new_world
claim_commit_fresh "$CLAIMANT" seed.txt 1 "claimant edit"
pr_head seed.txt 10 "topic edit"
claim_line seed.txt "$CLAIMANT" local-only "$CLAIM_TIP"
set_pr "$HEAD_SHA" '[{"filename":"seed.txt"}]'
mkdir -p "$WORK/sub"
run_merge "$WORK/sub"
(( got == 0 )) || fail_case "exit $got, want 0"
grep -qF "claim passed: path seed.txt, claimed by $CLAIMANT" "$TMP_ROOT/err" \
  || fail_case "the passed claim is not named"
[[ ! -e $WORK/sub/.git ]] || fail_case "the claim check left a .git in the subdirectory"
sent_merge || fail_case "no merge request was sent"

# case 15: the same subdirectory run with a claimant whose local commit conflicts with the PR on the same line. The
# claim refuses and names the conflict.
case_name='a committed local-only claim that conflicts, merge-tested from a subdirectory, refuses by name'
new_world
claim_commit_fresh "$CLAIMANT" seed.txt 5 "claimant edit"
pr_head seed.txt 5 "topic edit"
claim_line seed.txt "$CLAIMANT" local-only "$CLAIM_TIP"
set_pr "$HEAD_SHA" '[{"filename":"seed.txt"}]'
mkdir -p "$WORK/sub"
run_merge "$WORK/sub"
(( got == 2 )) || fail_case "exit $got, want 2"
grep -qF "claimed path seed.txt, claimed by $CLAIMANT: the merge conflicts with its change" "$TMP_ROOT/err" \
  || fail_case "the refusal does not name the conflict with the claimant"
[[ ! -e $WORK/sub/.git ]] || fail_case "the claim check left a .git in the subdirectory"
sent_merge && fail_case "a merge request was sent"

# case 16: a claim whose work origin carries, read from the claimant branch on origin, conflicts with the PR on the
# same line. merge-tree prints the conflicted paths relative to the caller's directory, so the claim check must run
# it at the clone's top: the claim refuses and names the conflict.
case_name='an origin claim that conflicts, merge-tested from a subdirectory, refuses by name'
new_world
git -C "$WORK" switch -q -C "$CLAIMANT" "$BASE_SHA"
edit_line "$WORK/seed.txt" 5 "claimant edit"
git -C "$WORK" add -- seed.txt
git -C "$WORK" "${GIT_TEST[@]}" commit -q -m "claimant edits seed.txt"
git -C "$WORK" push -q origin "$CLAIMANT"
pr_head seed.txt 5 "topic edit"
claim_line seed.txt "$CLAIMANT"
set_pr "$HEAD_SHA" '[{"filename":"seed.txt"}]'
mkdir -p "$WORK/sub"
run_merge "$WORK/sub"
(( got == 2 )) || fail_case "exit $got, want 2"
grep -qF "claimed path seed.txt, claimed by $CLAIMANT: the merge conflicts with its change" "$TMP_ROOT/err" \
  || fail_case "the refusal does not name the conflict with the claimant"
sent_merge && fail_case "a merge request was sent"

# case 17: a committed local-only claim whose merge with origin/main already conflicts on seed.txt in one region,
# while the round's merge adds a second region. The claimant edits lines 5 and 10 before main lands its own edit of
# line 5; the round, based on that main, edits line 10. The claim refuses and names the added region.
case_name='a local-only claim whose round merge adds a second conflict region refuses from a subdirectory'
new_world
claim_commit_fresh "$CLAIMANT" seed.txt 5 "claimant five" 10 "claimant ten"
land_on_main seed.txt 5 "main five"
git -C "$WORK" fetch -q origin
git -C "$WORK" switch -q -C "$HEAD_BRANCH" origin/main
edit_line "$WORK/seed.txt" 10 "topic ten"
git -C "$WORK" add -- seed.txt
git -C "$WORK" "${GIT_TEST[@]}" commit -q -m "pull request edits seed.txt"
HEAD_SHA=$(git -C "$WORK" rev-parse --verify HEAD^{commit})
claim_line seed.txt "$CLAIMANT" local-only "$CLAIM_TIP"
set_pr "$HEAD_SHA" '[{"filename":"seed.txt"}]'
mkdir -p "$WORK/sub"
run_merge "$WORK/sub"
(( got == 2 )) || fail_case "exit $got, want 2"
grep -qF "claimed path seed.txt, claimed by $CLAIMANT: the merge conflicts with its change in a region" \
  "$TMP_ROOT/err" || fail_case "the refusal does not name the added region"
[[ ! -e $WORK/sub/.git ]] || fail_case "the claim check left a .git in the subdirectory"
sent_merge && fail_case "a merge request was sent"

# case 18: the same claim, and the round edits seed.txt outside the claimant's conflict regions, so the round's
# merge has no region that origin/main's merge lacks. The claim passes, named stale against origin/main.
case_name='a local-only claim whose round merge adds no conflict region passes as stale from a subdirectory'
new_world
claim_commit_fresh "$CLAIMANT" seed.txt 5 "claimant five" 10 "claimant ten"
land_on_main seed.txt 5 "main five"
git -C "$WORK" fetch -q origin
git -C "$WORK" switch -q -C "$HEAD_BRANCH" origin/main
edit_line "$WORK/seed.txt" 1 "topic one"
git -C "$WORK" add -- seed.txt
git -C "$WORK" "${GIT_TEST[@]}" commit -q -m "pull request edits seed.txt"
HEAD_SHA=$(git -C "$WORK" rev-parse --verify HEAD^{commit})
claim_line seed.txt "$CLAIMANT" local-only "$CLAIM_TIP"
set_pr "$HEAD_SHA" '[{"filename":"seed.txt"}]'
mkdir -p "$WORK/sub"
run_merge "$WORK/sub"
(( got == 0 )) || fail_case "exit $got, want 0"
grep -qF "claim passed: path seed.txt, claimed by $CLAIMANT: stale against origin/main" "$TMP_ROOT/err" \
  || fail_case "the pass does not name the claim stale against origin/main"
[[ ! -e $WORK/sub/.git ]] || fail_case "the claim check left a .git in the subdirectory"
sent_merge || fail_case "no merge request was sent"

printf 'PASS merge-safety: the main-movement gate with its rename, fetch and head refusals, '
printf 'the stale-marker claim check, the open-state refusal before the merge request, and the claim check '
printf 'from a subdirectory of the clone\n'
