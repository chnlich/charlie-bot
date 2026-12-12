#!/usr/bin/env bash
# The one way to open a pull request outside a round. Run it on the host that holds the task worktrees, the host that
# launches rounds (dev/improve/remote-launch.sh):
#
#   create-outside-round-fresh.sh --evidence-dir <dir> --body-file <file> pr-create [pr-create arguments...]
#
# The evidence directory is an absolute path on the round host (~/improve/<direction>/evidence/<Round start>/). It
# supplies the screenshots, the review records and the repository. The body file is read here and sent with the claim
# directory, so the round host checks the text that the caller wrote.
#
# The claims are checked against the in-flight list as it stands now, built here as merge-outside-round-fresh.sh builds
# it for a merge (fresh-claims.sh). The evidence's list is the round's record and names the claims the round launched
# with. A claim that closed after the launch still appears on that list, so the pull request never reads it for claims.
#
# The call runs in the direction's clone on the round host, ~/improve/<direction>/charlie-bot, under the kit of this
# checkout's revision, which the runner keeps under ~/improve/runner/bin/<revision>/. A round host with no kit for that
# revision refuses before any GitHub call, and names the revision.
#
# Exit codes: 2 a refusal of the input, or the round host has no kit for the revision, nothing sent; 1 the round host's
# kit could not be checked or the fresh list could not be built, nothing sent; 255 the ssh connection failed during the
# call, and the pull request may have been created, so read the pull requests before a rerun; otherwise the round host's
# github-post-outside-round.sh exit code.
set -euo pipefail

script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
source "$script_dir/fresh-claims.sh"

usage() {
  printf 'usage: create-outside-round-fresh.sh --evidence-dir <dir> --body-file <file> pr-create [arguments...]\n' >&2
  exit 2
}

refuse() {
  printf '%s: %s; nothing was sent.\n' "${0##*/}" "$*" >&2
  exit 2
}

evidence_dir='' body_file=''
args=()
while [[ $# -gt 0 ]]; do
  case $1 in
    --evidence-dir) [[ $# -ge 2 ]] || usage; evidence_dir=$2; shift 2 ;;
    --body-file|-F) [[ $# -ge 2 ]] || usage; body_file=$2; shift 2 ;;
    *) args+=("$1"); shift ;;
  esac
done
[[ -n $evidence_dir && -n $body_file && ${args[0]-} == pr-create ]] || usage
[[ $evidence_dir == /* ]] \
  || refuse "--evidence-dir names the relative path \"$evidence_dir\"; the round host needs an absolute path"
if [[ $evidence_dir =~ /improve/([^/]+)/evidence/[^/]+/?$ ]]; then
  direction=${BASH_REMATCH[1]}
else
  refuse "--evidence-dir must be ~/improve/<direction>/evidence/<Round start>; it names no direction: $evidence_dir"
fi
[[ -n ${IMPROVE_REMOTE_HOST-} ]] || refuse 'IMPROVE_REMOTE_HOST is not set; it names the round host in host config'
[[ -r $body_file ]] || refuse "cannot read the body file $body_file"

# The kit that runs the call is the kit of this checkout's revision. The list below is built from the same tree, so a
# checkout whose dev/improve differs from HEAD refuses, as merge-outside-round-fresh.sh refuses it.
revision=$(git -C "$script_dir/../.." rev-parse --verify --quiet 'HEAD^{commit}') \
  || refuse 'this checkout names no commit, so the kit that runs the call has no revision'
[[ -z $(git -C "$script_dir/../.." status --porcelain -- dev/improve) ]] \
  || refuse "dev/improve differs from HEAD $revision in this checkout, so its kit is not at that revision"

# The round host must hold that kit before anything reads GitHub: the list's builder reads the claims' pull requests.
fresh_claims_check_kit "$IMPROVE_REMOTE_HOST" "$revision" github-post-outside-round.sh || exit $?

# The fresh list, its record and its packs, built now in the checkout that holds the task worktrees. A failed build
# sends nothing: a pull request never falls back to the launch list.
build_dir=$(mktemp -d "${TMPDIR:-/tmp}/create-outside-round-fresh.XXXXXXXX")
trap 'rm -rf -- "$build_dir"' EXIT
fresh_claims_build "$script_dir" "$direction" "$build_dir" \
  || { printf '%s: the fresh in-flight list could not be built; nothing was sent.\n' "${0##*/}" >&2; exit 1; }
cp -- "$body_file" "$build_dir/body.md"

# The round host's side runs as one bash -c with the call's arguments. It keeps the claim directory under the round
# host's outside-round claims, one per call, and runs in the direction's clone. Its kit is the kit of the checkout's
# revision, never the kit that the live link names. The body is the copy in the claim directory, so the call checks and
# sends the text that was shipped.
claim_rel="improve/outside-round/claims/$(date -u +%Y%m%dT%H%M%SZ)-$$"
remote_script=$(cat <<'EOF'
set -euo pipefail
umask 077
claims=$HOME/$1
mkdir -p -- "$claims"
tar -C "$claims" -xf -
kit=$HOME/improve/runner/bin/$3/kit/dev/improve
cd -- "$HOME/improve/$2/charlie-bot"
exec "$kit/github-post-outside-round.sh" "$5" --evidence-dir "$4" --claims-dir "$claims" \
  --body-file "$claims/body.md" "${@:6}" </dev/null
EOF
)
printf -v remote_command '%q ' bash -c "$remote_script" create-outside-round "$claim_rel" "$direction" "$revision" \
  "$evidence_dir" "${args[@]}"

status=0
fresh_claims_send "$IMPROVE_REMOTE_HOST" "$build_dir" "$remote_command" || status=$?
if (( status == 255 )); then
  printf '%s: the ssh call to %s failed; a pull request may exist: read the pull requests before a rerun\n' \
    "${0##*/}" "$IMPROVE_REMOTE_HOST" >&2
fi
exit "$status"
