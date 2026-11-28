#!/usr/bin/env bash
# The one way to merge a pull request outside a round. Run it on the round host:
#
#   merge-outside-round.sh --evidence-dir <dir> [--review-record <file>] <PR>
#
# The evidence's skills come from the runner checkout's git content (kit-skills.sh), so no skills directory of a
# revision is kept there. outside-round.sh sets up the call: the round profile home as CHARLIEBOT_HOME, and the live
# revision's tool directory first on PATH.
#
# Before any call to GitHub, the script checks each item that the merge depends on. A missing item stops it with a
# refusal that names the item: exit 2, nothing merged. Then it runs the live revision's github-post.sh pr-merge in that
# setup. That call's exit code is the script's own.
#
# Exit codes: 2 a refusal (nothing sent); otherwise pr-merge's exit code (75: no landing-queue turn within the wait,
# nothing merged; 4: sent, but GitHub does not show it merged).
set -euo pipefail

script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
source "$script_dir/outside-round.sh"
source "$script_dir/kit-skills.sh"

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

outside_round_enter

for fact in inflight-files.txt round-events.ndjson kit-revision repository; do
  [[ -r $evidence_dir/$fact ]] || refuse "the evidence directory lacks $evidence_dir/$fact"
done
evidence_revision=$(<"$evidence_dir/kit-revision")
[[ $evidence_revision =~ ^[0-9a-f]{40}$ ]] \
  || refuse "$evidence_dir/kit-revision holds no full kit revision"
kit_skills_dir "$evidence_revision" > /dev/null \
  || refuse "the runner checkout holds no skills tree for kit revision $evidence_revision"

args=(pr-merge --evidence-dir "$evidence_dir")
[[ -z $review_record ]] || args+=(--review-record "$review_record")
exec "$live_script" "${args[@]}" "$pr"
