#!/usr/bin/env bash
# The one way to merge a pull request outside a round. Run it on the round host:
#
#   merge-outside-round.sh --evidence-dir <dir> [--review-record <file>] <PR>
#
# The evidence's skills come from the runner checkout's git content (kit-skills.sh), so no skills directory of a
# revision is kept there. outside-round.sh sets up the call: the round profile home as CHARLIEBOT_HOME, and the live
# revision's tool directory first on PATH.
#
# The evidence directory resolves to an absolute path first: a relative one resolves against the current directory, and
# one that does not resolve is refused by name as a relative path.
#
# Before any call to GitHub, the script checks each item that the merge depends on. A missing item stops it with a
# refusal that names the item: exit 2, nothing merged. Then it fetches the pull request's head into the current clone,
# so the claim check reads that head, and runs the live revision's github-post.sh pr-merge in that setup. That call's
# exit code is the script's own.
#
# Exit codes: 2 a refusal (nothing sent); otherwise pr-merge's exit code (75: no landing-queue turn within the wait,
# nothing merged; 4: sent, but GitHub does not show it merged).
set -euo pipefail

script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
source "$script_dir/outside-round.sh"
source "$script_dir/kit-skills.sh"
source "$script_dir/github-repo.sh"

usage() {
  printf 'usage: merge-outside-round.sh --evidence-dir <dir> [--review-record <file>] <PR>\n' >&2
  exit 2
}

evidence_dir='' review_record='' pr=''
while [[ $# -gt 0 ]]; do
  case $1 in
    --evidence-dir) [[ $# -ge 2 ]] || usage; evidence_dir=$2; shift 2 ;;
    --review-record) [[ $# -ge 2 ]] || usage; review_record=$2; shift 2 ;;
    -*) usage ;;
    *) [[ -z $pr ]] || usage; pr=$1; shift ;;
  esac
done
[[ -n $evidence_dir && -n $pr ]] || usage
outside_round_absolute --evidence-dir "$evidence_dir"
evidence_dir=$resolved_path

outside_round_enter

for fact in inflight-files.txt round-events.ndjson kit-revision repository; do
  [[ -r $evidence_dir/$fact ]] || refuse "the evidence directory lacks $evidence_dir/$fact"
done
evidence_revision=$(<"$evidence_dir/kit-revision")
[[ $evidence_revision =~ ^[0-9a-f]{40}$ ]] \
  || refuse "$evidence_dir/kit-revision holds no full kit revision"
kit_skills_dir "$evidence_revision" > /dev/null \
  || refuse "the runner checkout holds no skills tree for kit revision $evidence_revision"

# The claim check reads the pull request's head from this clone, and a clone without that head refuses the merge as a
# missing object. GitHub keeps the head at refs/pull/<number>/head; gh gives the number for a number or a URL. The head
# goes into refs/improve/pr-heads/, which no other reader moves.
repository=$(round_repository pr-merge "$evidence_dir") || exit 2
pr_number=$(gh pr view "$pr" --repo "$repository" --json number --jq .number) \
  || refuse "cannot read the number of PR $pr from GitHub"
fetch_error=$(git fetch --quiet --no-tags --no-write-fetch-head origin \
  "+refs/pull/$pr_number/head:refs/improve/pr-heads/$pr_number" 2>&1) \
  || refuse "cannot fetch the head of PR $pr_number from origin into $PWD: $(tr '\n' ' ' <<<"$fetch_error")"

args=(pr-merge --evidence-dir "$evidence_dir")
[[ -z $review_record ]] || args+=(--review-record "$review_record")
exec "$live_script" "${args[@]}" "$pr"
