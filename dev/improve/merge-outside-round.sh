#!/usr/bin/env bash
# The one way to merge a pull request outside a round. Run it on the round host, from the runner's kit of the revision
# that merges, ~/improve/runner/bin/<revision>/kit/dev/improve/merge-outside-round.sh:
#
#   merge-outside-round.sh --claims-dir <dir> --evidence-dir <dir> [--review-record <file>] <PR>
#
# The kit names its revision by that place, and the revision's tools run the call: the charliebot, gh and github-post.sh
# come from the same bin, never from the runner's live link. merge-outside-round-fresh.sh runs the kit of the checkout's
# revision, so a merge after a release switch runs the released kit before any round launches. A script run from any
# other directory refuses by name.
#
# The claim directory is the in-flight list that the caller built at merge time (merge-outside-round-fresh.sh, on the
# host with the task worktrees): inflight-files.txt, its repository fact, the local-only packs, and
# inflight-files.record, which names the list's sha256 and build time. This script refuses a claim directory whose
# record does not name the list's sha256, and it prints the record after the merge. The evidence directory's launch
# list stays the round's record: no claim check reads it.
#
# The evidence's skills come from the runner checkout's git content (kit-skills.sh), so no skills directory of a
# revision is kept there. outside-round.sh sets up the call: the round profile home as CHARLIEBOT_HOME, and this kit's
# revision's tool directory first on PATH.
#
# The evidence directory resolves to an absolute path first: a relative one resolves against the current directory, and
# one that does not resolve is refused by name as a relative path.
#
# Before any call to GitHub, the script checks each item that the merge depends on. A missing item stops it with a
# refusal that names the item: exit 2, nothing merged. The queue entry's push is one such item. A round's clone pushes
# over SSH (git@<host>:<owner>/<repo>.git) with the identity key that ssh -G names for the host. This call does the
# same: it checks that such a key is readable, and it sets the clone's SSH push URL in the call's git environment, so
# no config file or credential changes. Then it fetches the pull request's head into the current clone, so the claim
# check reads that head, and runs the live revision's github-post.sh pr-merge in that setup. That call's exit code is
# the script's own.
#
# Exit codes: 2 a refusal (nothing sent); otherwise pr-merge's exit code (0 merged; 1 nothing merged, GitHub refused the
# merge or the head moved; 75: no landing-queue turn within the wait and no merge sent; 4: GitHub does not confirm a
# merge at the reviewed head; 77: origin/main holds a commit that the reviewed head lacks and that changes a file the
# pull request changes, so nothing merged and the pull request needs a rebase and a new review). pr-merge reports its
# GitHub readback after a merge attempt or queue bound (landing.md, Step 7).
set -euo pipefail

script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
source "$script_dir/outside-round.sh"
source "$script_dir/kit-skills.sh"
source "$script_dir/github-repo.sh"

usage() {
  printf 'usage: merge-outside-round.sh --claims-dir <dir> --evidence-dir <dir> [--review-record <file>] <PR>\n' >&2
  exit 2
}

# push_identity <host>: refuse by name unless the SSH client would find a readable identity key for <host>. ssh -G
# prints each identity file it tries with its ~ unexpanded, so the path expands against HOME here. A round's push takes
# the same key: its environment holds no token and no credential helper.
push_identity() {
  local host=$1 ssh_config key value identity
  ssh_config=$(ssh -G "$host") \
    || refuse "cannot read the SSH client's configuration for $host, so the queue's push has no identity"
  while read -r key value; do
    [[ $key == identityfile ]] || continue
    identity=${value/#\~/$HOME}
    if [[ -r $identity ]]; then
      return 0
    fi
  done <<<"$ssh_config"
  refuse "no SSH identity for $host is readable (ssh -G names no identity file that exists), so the queue's push" \
    "cannot authenticate"
}

# set_push_url <host> <owner/repo>: point this call's git pushes at the SSH URL of the clone's origin, as a round's
# clone does. git reads GIT_CONFIG_COUNT, GIT_CONFIG_KEY_<n> and GIT_CONFIG_VALUE_<n> in every process this call starts, so
# the landing queue's push, made by the charliebot binary, takes the URL. A caller's own entries keep their place: the
# new entry takes the next index.
set_push_url() {
  local host=$1 path=$2 count
  count=${GIT_CONFIG_COUNT:-0}
  export GIT_CONFIG_COUNT=$((count + 1))
  export "GIT_CONFIG_KEY_$count=remote.origin.pushurl"
  export "GIT_CONFIG_VALUE_$count=git@$host:$path.git"
}

evidence_dir='' claims_dir='' review_record='' pr=''
while [[ $# -gt 0 ]]; do
  case $1 in
    --evidence-dir) [[ $# -ge 2 ]] || usage; evidence_dir=$2; shift 2 ;;
    --claims-dir) [[ $# -ge 2 ]] || usage; claims_dir=$2; shift 2 ;;
    --review-record) [[ $# -ge 2 ]] || usage; review_record=$2; shift 2 ;;
    -*) usage ;;
    *) [[ -z $pr ]] || usage; pr=$1; shift ;;
  esac
done
[[ -n $evidence_dir && -n $claims_dir && -n $pr ]] || usage
outside_round_absolute --evidence-dir "$evidence_dir"
evidence_dir=$resolved_path
outside_round_absolute --claims-dir "$claims_dir"
claims_dir=$resolved_path

outside_round_own_revision "$script_dir"
outside_round_enter_revision "$own_revision"

for fact in inflight-files.txt round-events.ndjson kit-revision repository; do
  [[ -r $evidence_dir/$fact ]] || refuse "the evidence directory lacks $evidence_dir/$fact"
done
evidence_revision=$(<"$evidence_dir/kit-revision")
[[ $evidence_revision =~ ^[0-9a-f]{40}$ ]] \
  || refuse "$evidence_dir/kit-revision holds no full kit revision"
kit_skills_dir "$evidence_revision" > /dev/null \
  || refuse "the runner checkout holds no skills tree for kit revision $evidence_revision"

# The claim directory is the list the merge checks. Its record must name the list's sha256, so the record the merge
# prints is the list it checked.
for fact in inflight-files.txt inflight-files.record repository; do
  [[ -r $claims_dir/$fact ]] || refuse "the claim directory lacks $claims_dir/$fact"
done
recorded_sha=$(sed -n 's/^sha256 //p' "$claims_dir/inflight-files.record")
recorded_built=$(sed -n 's/^built //p' "$claims_dir/inflight-files.record")
checked_sha=$(sha256sum -- "$claims_dir/inflight-files.txt" | cut -d' ' -f1)
[[ -n $recorded_sha && $recorded_sha == "$checked_sha" && -n $recorded_built ]] \
  || refuse "$claims_dir/inflight-files.record does not name the sha256 and build time of the claim list"

# The queue entry's push goes to the clone's origin over SSH, as a round's push does. The origin names the GitHub
# repository that the push reaches; the origin URL is not printed, because it may carry a credential.
origin=$(git config --get remote.origin.url) \
  || refuse "the current directory has no clone whose origin is set, so the queue's push has no SSH URL"
parse_github_origin "$origin" \
  || refuse "the clone's origin names no GitHub repository, so the queue's push has no SSH URL"
push_identity "$gh_hostname"
set_push_url "$gh_hostname" "$gh_repository_path"

# The claim check reads the pull request's head from this clone, and a clone without that head refuses the merge as a
# missing object. GitHub keeps the head at refs/pull/<number>/head; gh gives the number for a number or a URL. The head
# goes into refs/improve/pr-heads/, which no other reader moves.
repository=$(round_repository pr-merge "$evidence_dir") || exit 2
pr_number=$(gh pr view "$pr" --repo "$repository" --json number --jq .number) \
  || refuse "cannot read the number of PR $pr from GitHub"
fetch_error=$(git fetch --quiet --no-tags --no-write-fetch-head origin \
  "+refs/pull/$pr_number/head:refs/improve/pr-heads/$pr_number" 2>&1) \
  || refuse "cannot fetch the head of PR $pr_number from origin into $PWD: $(tr '\n' ' ' <<<"$fetch_error")"

args=(pr-merge --evidence-dir "$evidence_dir" --claims-dir "$claims_dir")
[[ -z $review_record ]] || args+=(--review-record "$review_record")
status=0
"$live_script" "${args[@]}" "$pr" || status=$?
# The record follows pr-merge's readback, so the merge's output names the list it checked, whatever the merge's result.
printf 'claim list checked: %s (sha256 %s, built %s)\n' \
  "$claims_dir/inflight-files.txt" "$checked_sha" "$recorded_built"
printf 'kit revision: %s\n' "$own_revision"
exit "$status"
