#!/usr/bin/env bash
# The replays of the two merges that the main-movement gate and the stale-marker claim check answer, through
# github-post.sh pr-merge, on the commits of this repository's history:
#   - PR 6129 (base 353d1a1f3, head a24e5d7c0): origin/main gained 557164fc4, which changes the PR's file, so the gate
#     refuses;
#   - PR 6147 (head 4b4120e018): the list marks stored_walk.rs absent-on-origin-main, but origin/main has it, so the
#     claim is merge-tested and passes.
# The commits are fetched from this checkout. A commit that no branch reaches is absent from a CI checkout, which
# checks out one ref with its history, so the full object ids are named here and merge-safety-lib.sh fetches such a
# commit from origin by its id.
#
#   dev/improve/merge-safety-replay.test.sh
set -euo pipefail

source "$(dirname -- "${BASH_SOURCE[0]}")/merge-safety-lib.sh"
merge_safety_init

# Full ids of the replay's commits. 557164fc4 and a24e5d7c0 are only reachable through PR refs, which a CI checkout
# does not fetch; the fetch by id reaches them.
MAIN_COMMIT=557164fc4d4201cbee2f87648e6b33903dd9f667
MAIN_PARENT=7b4295bc8353ebfb09816e0667ffe9b4af0352e9
PR_6129_HEAD=a24e5d7c0bb1979c74dd2b149d40c956806bdbd7
PR_6147_HEAD=4b4120e01864d9fd9afc4bad80bb44d0519e02f3
PR_6147_PARENT=edd26889fe00385baaf40d6c0ca57e618fe109a9

# case 1: replay of PR 6129. origin/main holds 557164fc4 on top of 7b4295bc83; the PR's head lacks both. 557164fc4
# changes the PR's file feishu listener_intake.rs, so the gate refuses and names it. 7b4295bc83 changes no file of the
# PR, so it is not named.
case_name='replay of PR 6129: main commit 557164fc4 changes the PR file and refuses'
replay_world "$(full "$MAIN_COMMIT")" "$(full "$PR_6129_HEAD")"
set_pr "$HEAD_SHA" '[{"filename":"rust/crates/features/feishu/src/listener_intake.rs"}]'
run_merge
(( got == 77 )) || fail_case "exit $got, want 77"
grep -qF "origin/main commit $(full "$MAIN_COMMIT") changes rust/crates/features/feishu/src/listener_intake.rs" \
  "$TMP_ROOT/err" || fail_case "the refusal does not name 557164fc4 and the PR's file"
grep -qF "$(full "$MAIN_PARENT")" "$TMP_ROOT/err" && fail_case "the refusal names 7b4295bc83, which changes no PR file"
sent_merge && fail_case "a merge request was sent"

# case 2: replay of PR 6147. Its head 4b4120e018 changes stored_walk.rs in the hunk at lines 34 to 42, and the list
# marks that path absent-on-origin-main from an older origin/main, though origin/main (the head's parent) has the path.
# The claimant's local commit edits line 1, so it merges clean with the PR: the claim is merge-tested, passes, and
# stderr names the stale marker.
case_name='replay of PR 6147: the stale marker on stored_walk.rs merge-tests the claim'
replay_world "$(full "$PR_6147_PARENT")" "$(full "$PR_6147_HEAD")"
claim_commit "$CLAIMANT" rust/crates/runtime/store/src/stored_walk.rs 1 "claimant edit"
claim_line rust/crates/runtime/store/src/stored_walk.rs "$CLAIMANT" absent-on-origin-main,local-only "$CLAIM_TIP"
set_pr "$HEAD_SHA" '[{"filename":"rust/crates/runtime/store/src/stored_walk.rs"}]'
run_merge
(( got == 0 )) || fail_case "exit $got, want 0"
grep -qF "claim passed: path rust/crates/runtime/store/src/stored_walk.rs, claimed by $CLAIMANT" "$TMP_ROOT/err" \
  || fail_case "the claim on stored_walk.rs is not merge-tested"
grep -qF "claim marker stale: path rust/crates/runtime/store/src/stored_walk.rs" "$TMP_ROOT/err" \
  || fail_case "stderr does not name the stale marker"
sent_merge || fail_case "no merge request was sent"

printf 'PASS merge-safety replay: PR 6129 refuses at main commit 557164fc4, and PR 6147 merge-tests its '
printf 'stored_walk.rs claim\n'