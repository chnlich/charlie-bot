#!/usr/bin/env bash
# The one way for a line to merge a pull request outside a round. Run it on the host that holds the task worktrees, the
# host that launches rounds (dev/improve/remote-launch.sh):
#
#   merge-outside-round-fresh.sh --evidence-dir <dir> [--review-record <file>] <PR>
#
# The evidence directory and the review record are absolute paths on the round host. The evidence directory has the
# form ~/improve/<direction>/evidence/<Round start>/, and the direction names the in-flight list's prefix,
# improve/<direction>/, as a round's launch does.
#
# The merge runs the kit of this checkout's revision (HEAD), the release that builds the list below. A checkout whose
# dev/improve differs from HEAD refuses, as remote-launch.sh refuses it, because its list would come from other code
# than the kit that checks it.
#
# The merge checks its claims against the in-flight list as it stands now, so the list is built here, where the task
# worktrees are:
#   1. dev/improve/inflight-files.sh, the kit beside this script, builds the list and its local-only packs in a scratch
#      directory. A failed build stops the merge with the builder's error, and nothing is sent.
#   2. The scratch directory also gets inflight-files.record, which names the list's sha256 and build time, and
#      repository, this checkout's GitHub repository, as a round launch writes it.
#   3. One ssh call, in the form remote-launch.sh uses, to the round host that IMPROVE_REMOTE_HOST names, unpacks the
#      directory under ~/improve/outside-round/claims/<id>/ there and runs the kit of the checkout's revision,
#      ~/improve/runner/bin/<revision>/kit/dev/improve/merge-outside-round.sh, with the directory as --claims-dir,
#      in the direction's clone ~/improve/<direction>/charlie-bot. The call's output and exit code are this script's.
#      The round host keeps the directory: its record names the list that the merge checked. The round host never
#      reads the runner's live link for this merge, and this entry never moves it.
#
# Before the list is built, one ssh call checks that the round host holds the kit of the revision. A round host
# without it refuses before any GitHub call, and names the revision. A round launch at that revision installs its kit
# (remote-launch.sh), so the merge waits for that launch; the launch fetches the revision from origin, so a revision
# that origin lacks waits for its push as well.
#
# Exit codes: 2 a refusal of the input, or the round host has no kit for the revision, nothing sent or merged; 1 the
# round host's kit could not be checked or the fresh list could not be built, nothing merged; 255 the ssh connection
# failed during the merge, and the merge may have been sent, so read the pull request's state; otherwise the round
# host's merge-outside-round.sh exit code (its refusals are 2, and pr-merge's codes are listed there).
set -euo pipefail

script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
source "$script_dir/github-repo.sh"

# The ssh form of the round launch (remote-launch.sh): no tty, no prompt, and a bounded connect.
readonly SSH=(ssh -T -o BatchMode=yes -o ConnectTimeout=10)

usage() {
  printf 'usage: merge-outside-round-fresh.sh --evidence-dir <dir> [--review-record <file>] <PR>\n' >&2
  exit 2
}

refuse() {
  printf '%s: %s; nothing was merged.\n' "${0##*/}" "$*" >&2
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
[[ $evidence_dir == /* ]] \
  || refuse "--evidence-dir names the relative path \"$evidence_dir\"; the round host needs an absolute path"
[[ -z $review_record || $review_record == /* ]] \
  || refuse "--review-record names the relative path \"$review_record\"; the round host needs an absolute path"
if [[ $evidence_dir =~ /improve/([^/]+)/evidence/[^/]+/?$ ]]; then
  direction=${BASH_REMATCH[1]}
else
  refuse "--evidence-dir must be ~/improve/<direction>/evidence/<Round start>; it names no direction: $evidence_dir"
fi
[[ -n ${IMPROVE_REMOTE_HOST-} ]] || refuse 'IMPROVE_REMOTE_HOST is not set; it names the round host in host config'

# The kit that runs the merge is the kit of this checkout's revision. The list below is built from the same tree, so a
# checkout whose dev/improve differs from HEAD refuses, as remote-launch.sh refuses it.
revision=$(git -C "$script_dir/../.." rev-parse --verify --quiet 'HEAD^{commit}') \
  || refuse 'this checkout names no commit, so the kit that runs the merge has no revision'
[[ -z $(git -C "$script_dir/../.." status --porcelain -- dev/improve) ]] \
  || refuse "dev/improve differs from HEAD $revision in this checkout, so its kit is not at that revision"

# The round host must hold that kit before anything reads GitHub: the list's builder reads the claims' pull requests.
set +e
kit_path="\$HOME/improve/runner/bin/$revision/kit/dev/improve/merge-outside-round.sh"
"${SSH[@]}" -n "$IMPROVE_REMOTE_HOST" "test -x \"$kit_path\""
kit_status=$?
set -e
case $kit_status in
  0) ;;
  1) refuse "the round host has no kit for revision $revision (its merge-outside-round.sh is missing);" \
    "a round launch at that revision installs it, and the launch fetches the revision from origin, so push it first" ;;
  *) printf '%s: cannot check the kit of revision %s on %s (ssh status %s); nothing was merged.\n' \
    "${0##*/}" "$revision" "$IMPROVE_REMOTE_HOST" "$kit_status" >&2
    exit 1 ;;
esac

# The fresh list and its packs, built by the kit beside this script, in the checkout that holds the task worktrees.
build_dir=$(mktemp -d "${TMPDIR:-/tmp}/merge-outside-round-fresh.XXXXXXXX")
trap 'rm -rf -- "$build_dir"' EXIT
mkdir -- "$build_dir/local-only"
if ! INFLIGHT_LOCAL_ONLY_DIR="$build_dir/local-only" "$script_dir/inflight-files.sh" "improve/$direction/" \
  > "$build_dir/inflight-files.txt"; then
  printf '%s: the fresh in-flight list could not be built; nothing was merged.\n' "${0##*/}" >&2
  exit 1
fi
printf 'sha256 %s\nbuilt %s\n' "$(sha256sum -- "$build_dir/inflight-files.txt" | cut -d' ' -f1)" \
  "$(date -u +%Y-%m-%dT%H:%M:%SZ)" > "$build_dir/inflight-files.record"

# The repository fact is this checkout's origin, parsed as remote-launch.sh parses it for a launch.
configured_origin=$(git -C "$script_dir/../.." config --get remote.origin.url) \
  || refuse 'this checkout has no configured origin, so the claim directory names no repository'
parse_github_origin "$configured_origin" \
  || refuse "this checkout's origin names no GitHub repository, so the claim directory names no repository"
printf '%s\n' "$gh_repository" > "$build_dir/repository"

# The round host's side runs as one bash -c with the call's arguments. It runs in the direction's clone on the round host,
# ~/improve/<direction>/charlie-bot, as a round's merge does. It runs the kit of the checkout's revision, which the
# runner keeps under bin/<revision>/, and never the kit that the live link names. The claim directory stays under the
# round host's outside-round claims, one per call.
claim_rel="improve/outside-round/claims/$(date -u +%Y%m%dT%H%M%SZ)-$$"
remote_script=$(cat <<'EOF'
set -euo pipefail
umask 077
claims=$HOME/$1
mkdir -p -- "$claims"
tar -C "$claims" -xf -
kit=$HOME/improve/runner/bin/$6/kit/dev/improve
review=()
[[ -z $5 ]] || review=(--review-record "$5")
cd -- "$HOME/improve/$2/charlie-bot"
exec "$kit/merge-outside-round.sh" --claims-dir "$claims" --evidence-dir "$3" "${review[@]}" "$4" </dev/null
EOF
)
printf -v remote_command '%q ' bash -c "$remote_script" merge-outside-round \
  "$claim_rel" "$direction" "$evidence_dir" "$pr" "$review_record" "$revision"

set +e
tar -C "$build_dir" -cf - . | "${SSH[@]}" "$IMPROVE_REMOTE_HOST" "$remote_command"
status=${PIPESTATUS[1]}
set -e
if (( status == 255 )); then
  printf '%s: the ssh call to %s failed; the merge may have been sent: read the pull request state before a rerun\n' \
    "${0##*/}" "$IMPROVE_REMOTE_HOST" >&2
fi
exit "$status"
