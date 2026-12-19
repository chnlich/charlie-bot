#!/usr/bin/env bash
# The conditional freshness check of dev/improve/freshness-check.sh (check_freshness_rebase_needed in
# main-movement.sh) against synthetic git repositories: one bare origin, the case's clone on the pull request's
# branch, and a second clone that lands commits on main. Each case checks the exit status, the cause stderr
# names, and that no refs/improve/ ref remains after the call.
#
#   dev/improve/freshness-check.test.sh
set -euo pipefail

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
CHECK=$SCRIPT_DIR/freshness-check.sh

TMP_ROOT=$(mktemp -d)
trap 'rm -rf -- "$TMP_ROOT"' EXIT

export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1
GIT_TEST=(-c user.name=test -c user.email=test@example.invalid)

ORIGIN=$TMP_ROOT/origin.git
WORK=$TMP_ROOT/work
OTHER=$TMP_ROOT/other
PR_BRANCH=improve/test/topic

case_name=
got=0

# fail_case <reason>: names the failing case and its output, then exits 1.
fail_case() {
  printf 'FAIL %s: %s\n' "$case_name" "$*" >&2
  local file
  for file in "$TMP_ROOT/out" "$TMP_ROOT/err"; do
    if [[ -e $file ]]; then
      printf -- '--- %s\n' "$file" >&2
      cat -- "$file" >&2
    fi
  done
  exit 1
}

# new_world: a fresh origin and clone. origin/main holds seed.txt as ten numbered lines, other.txt and café.txt as
# five numbered lines; the clone sits on that base, BASE_SHA.
new_world() {
  rm -rf -- "$ORIGIN" "$WORK" "$OTHER"
  git init -q --bare -b main "$ORIGIN"
  git init -q -b main "$WORK"
  git -C "$WORK" remote add origin "$ORIGIN"
  local number
  : >"$WORK/seed.txt"
  for number in 1 2 3 4 5 6 7 8 9 10; do
    printf 'seed %s\n' "$number" >>"$WORK/seed.txt"
  done
  printf 'other\n' >"$WORK/other.txt"
  : >"$WORK/café.txt"
  for number in 1 2 3 4 5; do
    printf 'accented %s\n' "$number" >>"$WORK/café.txt"
  done
  git -C "$WORK" add -- seed.txt other.txt café.txt
  git -C "$WORK" "${GIT_TEST[@]}" commit -q -m base
  git -C "$WORK" push -q origin main
  BASE_SHA=$(git -C "$WORK" rev-parse --verify HEAD^{commit})
}

# pr_head <path> <line> <text>: commits one edit on the pull request's branch, cut from BASE_SHA, and sets HEAD_SHA.
pr_head() {
  git -C "$WORK" switch -q -C "$PR_BRANCH" "$BASE_SHA"
  sed -i "$2s/.*/$3/" "$WORK/$1"
  git -C "$WORK" add -- "$1"
  git -C "$WORK" "${GIT_TEST[@]}" commit -q -m "pull request edits $1"
  HEAD_SHA=$(git -C "$WORK" rev-parse --verify HEAD^{commit})
}

# main_edit <path> <line> <text>: lands an edit of <path> on origin/main from another clone, as another pull
# request does, so the case's clone keeps its own origin/main until the check fetches it. Sets MAIN_SHA.
main_edit() {
  rm -rf -- "$OTHER"
  git clone -q -b main "$ORIGIN" "$OTHER"
  sed -i "$2s/.*/$3/" "$OTHER/$1"
  git -C "$OTHER" add -- "$1"
  git -C "$OTHER" "${GIT_TEST[@]}" commit -q -m "main edits $1"
  git -C "$OTHER" push -q origin main
  MAIN_SHA=$(git -C "$OTHER" rev-parse --verify HEAD^{commit})
}

# main_add <path> <content>: lands a new file on origin/main from another clone. Sets MAIN_SHA.
main_add() {
  rm -rf -- "$OTHER"
  git clone -q -b main "$ORIGIN" "$OTHER"
  mkdir -p -- "$OTHER/$(dirname -- "$1")"
  printf '%s\n' "$2" >"$OTHER/$1"
  git -C "$OTHER" add -- "$1"
  git -C "$OTHER" "${GIT_TEST[@]}" commit -q -m "main adds $1"
  git -C "$OTHER" push -q origin main
  MAIN_SHA=$(git -C "$OTHER" rev-parse --verify HEAD^{commit})
}

# run_check [arguments]: the case's freshness-check.sh call in the case's clone. The status goes to got, and the
# output and stderr to $TMP_ROOT/out and $TMP_ROOT/err. The call moves no ref, including origin/main, and writes no
# FETCH_HEAD, and no refs/improve/ ref may remain after the call, whatever its status.
run_check() {
  local status=0 remaining refs_before refs_after fetch_head_before fetch_head_after
  refs_before=$(git -C "$WORK" for-each-ref --format='%(refname) %(objectname)')
  fetch_head_before=$(cat -- "$WORK/.git/FETCH_HEAD" 2>/dev/null || true)
  (cd -- "$WORK" && "$CHECK" "$@") >"$TMP_ROOT/out" 2>"$TMP_ROOT/err" || status=$?
  got=$status
  remaining=$(git -C "$WORK" for-each-ref --format='%(refname)' refs/improve/)
  if [[ -n $remaining ]]; then
    fail_case "a refs/improve/ ref remains after exit $got: $remaining"
  fi
  refs_after=$(git -C "$WORK" for-each-ref --format='%(refname) %(objectname)')
  if [[ $refs_after != "$refs_before" ]]; then
    fail_case "the call moved a ref after exit $got; before: $refs_before; after: $refs_after"
  fi
  fetch_head_after=$(cat -- "$WORK/.git/FETCH_HEAD" 2>/dev/null || true)
  if [[ $fetch_head_after != "$fetch_head_before" ]]; then
    fail_case "the call wrote FETCH_HEAD after exit $got"
  fi
}

# case 1: the head already contains the fetched origin/main, so no rebase is needed.
case_name='a head that already contains origin/main skips the rebase'
new_world
main_add unrelated.txt 'unrelated change'
git -C "$WORK" fetch -q origin
git -C "$WORK" switch -q -C "$PR_BRANCH" origin/main
sed -i '10s/.*/topic edit/' "$WORK/seed.txt"
git -C "$WORK" add -- seed.txt
git -C "$WORK" "${GIT_TEST[@]}" commit -q -m "pull request edits seed.txt on main"
HEAD_SHA=$(git -C "$WORK" rev-parse --verify HEAD^{commit})
run_check "$HEAD_SHA"
(( got == 0 )) || fail_case "exit $got, want 0"
grep -qF 'the rebase is skipped' "$TMP_ROOT/err" || fail_case "stderr does not name the skip"

# case 2: origin/main gains a commit that changes only a file the pull request does not change, and the merge dry
# run is clean. The check runs with no argument, so the default head revision is HEAD of the pull request's branch.
case_name='main commits on unrelated paths with a clean merge skip the rebase'
new_world
pr_head seed.txt 10 'topic edit'
main_edit other.txt 1 'landed'
run_check
(( got == 0 )) || fail_case "exit $got, want 0"
grep -qF 'the rebase is skipped' "$TMP_ROOT/err" || fail_case "stderr does not name the skip"

# case 3: origin/main changes a file the pull request changes on another line, so the merge is clean but the path
# intersects. The refusal names the main commit and the path.
case_name='a main commit on a path the pull request changes requires the rebase'
new_world
pr_head seed.txt 10 'topic edit'
main_edit seed.txt 1 'main edit'
run_check "$HEAD_SHA"
(( got == 1 )) || fail_case "exit $got, want 1"
grep -qF "origin/main commit $MAIN_SHA changes seed.txt, which the pull request changes" "$TMP_ROOT/err" \
  || fail_case "stderr does not name the commit and the path"

# case 4: origin/main adds Cargo.toml at the root, a shared build path.
case_name='a main commit on Cargo.toml requires the rebase'
new_world
pr_head seed.txt 10 'topic edit'
main_add Cargo.toml '[workspace]'
run_check "$HEAD_SHA"
(( got == 1 )) || fail_case "exit $got, want 1"
grep -qF 'changes Cargo.toml (cargo manifest or lock), a shared build or test path' "$TMP_ROOT/err" \
  || fail_case "stderr does not name the path and its shared class"

# case 5: origin/main adds Cargo.lock below the root, a shared build path at any depth.
case_name='a main commit on a nested Cargo.lock requires the rebase'
new_world
pr_head seed.txt 10 'topic edit'
main_add pkg/sub/Cargo.lock 'version = 4'
run_check "$HEAD_SHA"
(( got == 1 )) || fail_case "exit $got, want 1"
grep -qF 'changes pkg/sub/Cargo.lock (cargo manifest or lock), a shared build or test path' "$TMP_ROOT/err" \
  || fail_case "stderr does not name the path and its shared class"

# case 6: origin/main adds a file under .github/, a shared workflow path.
case_name='a main commit under .github requires the rebase'
new_world
pr_head seed.txt 10 'topic edit'
main_add .github/workflows/ci.yml 'name: ci'
run_check "$HEAD_SHA"
(( got == 1 )) || fail_case "exit $got, want 1"
grep -qF 'changes .github/workflows/ci.yml (GitHub workflow path), a shared build or test path' "$TMP_ROOT/err" \
  || fail_case "stderr does not name the path and its shared class"

# case 7: origin/main adds a file under dev/improve/, a shared kit path.
case_name='a main commit under dev/improve requires the rebase'
new_world
pr_head seed.txt 10 'topic edit'
main_add dev/improve/freshness-check.sh '#!/usr/bin/env bash'
run_check "$HEAD_SHA"
(( got == 1 )) || fail_case "exit $got, want 1"
grep -qF 'changes dev/improve/freshness-check.sh (improve kit path), a shared build or test path' "$TMP_ROOT/err" \
  || fail_case "stderr does not name the path and its shared class"

# case 8: each component name of the test-data class on a main path requires the rebase.
for component in fixture fixtures testdata test-data snapshot snapshots; do
  case_name="a main commit on a $component path requires the rebase"
  new_world
  pr_head seed.txt 10 'topic edit'
  main_add "web/tests/$component/example.json" '{}'
  run_check "$HEAD_SHA"
  (( got == 1 )) || fail_case "exit $got, want 1"
  grep -qF "changes web/tests/$component/example.json (test data path), a shared build or test path" "$TMP_ROOT/err" \
    || fail_case "stderr does not name the path and its shared class"
done

# case 9: origin/main and the head edit the same line of seed.txt differently, so the merge dry run conflicts. The
# refusal names the main commit and each conflict.
case_name='conflicting edits on main and the head require the rebase'
new_world
pr_head seed.txt 10 'topic edit'
main_edit seed.txt 10 'main edit'
run_check "$HEAD_SHA"
(( got == 1 )) || fail_case "exit $got, want 1"
grep -qF "origin/main $MAIN_SHA and the head $HEAD_SHA conflict on seed.txt" "$TMP_ROOT/err" \
  || fail_case "stderr does not name the conflict"

# case 10: the fetch of origin/main fails. The check cannot decide, exits 2, and names the cause.
case_name='a failed fetch of origin/main cannot decide'
new_world
pr_head seed.txt 10 'topic edit'
git -C "$WORK" remote set-url origin "$TMP_ROOT/missing.git"
run_check "$HEAD_SHA"
(( got == 2 )) || fail_case "exit $got, want 2"
grep -qF 'cannot fetch origin/main for the freshness check' "$TMP_ROOT/err" \
  || fail_case "stderr does not name the failed fetch"

# case 11: the head object is not in the clone. The check cannot decide, exits 2, and names the missing object.
case_name='a head object the clone lacks cannot decide'
new_world
run_check 0123456789abcdef0123456789abcdef01234567
(( got == 2 )) || fail_case "exit $got, want 2"
grep -qF 'missing object 0123456789abcdef0123456789abcdef01234567' "$TMP_ROOT/err" \
  || fail_case "stderr does not name the missing object"

# case 12: a path of non-ASCII bytes still matches literally across the pull request's path list and main's, so the
# check names it instead of quoting it past the match.
case_name='a main commit on a non-ASCII path the pull request changes requires the rebase'
new_world
pr_head café.txt 1 'topic edit'
main_edit café.txt 5 'main edit'
run_check "$HEAD_SHA"
(( got == 1 )) || fail_case "exit $got, want 1"
grep -qF 'café.txt, which the pull request changes' "$TMP_ROOT/err" \
  || fail_case "stderr does not name the non-ASCII path"

# case 13: .github/ and dev/improve/ are root paths, so a same-named directory deeper in the tree is no shared
# path. The unrelated commit merges cleanly and the check skips the rebase.
case_name='a main commit under a nested .github directory is no shared path'
new_world
pr_head seed.txt 10 'topic edit'
main_add vendor/.github/workflows/ci.yml 'name: vendored'
run_check "$HEAD_SHA"
(( got == 0 )) || fail_case "exit $got, want 0"
grep -qF 'the rebase is skipped' "$TMP_ROOT/err" || fail_case "stderr does not name the skip"

# case 14: a call with two revisions is a usage error, which exits 2 like every other undecided check.
case_name='a call with two revisions is a usage error'
new_world
pr_head seed.txt 10 'topic edit'
run_check "$HEAD_SHA" HEAD
(( got == 2 )) || fail_case "exit $got, want 2"
grep -qF 'usage:' "$TMP_ROOT/err" || fail_case "stderr does not name the usage"

printf 'PASS freshness-check: ancestor and clean skips, path intersection, every shared-path class, merge '
printf 'conflict, fetch and missing-head refusals, usage error, ref cleanup, and the non-ASCII path\n'
