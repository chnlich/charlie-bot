#!/usr/bin/env bash
# The one way to run a github-post.sh post outside a round. Run it on the round host:
#
#   github-post-outside-round.sh <verb> [arguments...]
#
# The verbs are github-post.sh's pr-create, pr-comment, pr-close, pr-edit and push. outside-round.sh sets up the call:
# the round profile home as CHARLIEBOT_HOME, so the leak check reads the round's pattern file, and the live revision's
# tool directory first on PATH, so gh and charliebot are the live revision's. Then the live revision's github-post.sh
# runs with the arguments, and its exit code is the script's own.
#
# A merge does not go through this entry. pr-merge runs through merge-outside-round-fresh.sh, which checks the merge's
# evidence before it calls github-post.sh, so this entry refuses it.
#
# A pr-create does not go through the live revision either. It checks its claims against the claim directory that
# create-outside-round-fresh.sh built at call time and named with --claims-dir. This entry refuses a pr-create without
# one: the round's launch list would stand in for the claims that are live now. The directory's record is checked here,
# and the call runs the kit of its own revision, as a merge does.
set -euo pipefail

script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
source "$script_dir/outside-round.sh"
source "$script_dir/fresh-claims.sh"

[[ $# -ge 1 ]] || { printf 'usage: github-post-outside-round.sh <verb> [arguments...]\n' >&2; exit 2; }
verb=$1
[[ $verb != pr-merge ]] \
  || refuse "pr-merge runs through merge-outside-round-fresh.sh, which checks the merge's claims and evidence first"

# Each --evidence-dir and --claims-dir names a directory. A relative one resolves here, against the current directory,
# so the live script reads the directory the caller meant.
args=()
claims_dir=
while [[ $# -gt 0 ]]; do
  case $1 in
    --evidence-dir)
      [[ $# -ge 2 ]] || refuse "--evidence-dir names no directory"
      outside_round_absolute --evidence-dir "$2"
      args+=(--evidence-dir "$resolved_path")
      shift 2
      ;;
    --evidence-dir=*)
      outside_round_absolute --evidence-dir "${1#--evidence-dir=}"
      args+=("--evidence-dir=$resolved_path")
      shift
      ;;
    --claims-dir)
      [[ $# -ge 2 ]] || refuse "--claims-dir names no directory"
      outside_round_absolute --claims-dir "$2"
      claims_dir=$resolved_path
      args+=(--claims-dir "$claims_dir")
      shift 2
      ;;
    --claims-dir=*)
      outside_round_absolute --claims-dir "${1#--claims-dir=}"
      claims_dir=$resolved_path
      args+=("--claims-dir=$claims_dir")
      shift
      ;;
    *)
      args+=("$1")
      shift
      ;;
  esac
done

if [[ $verb == pr-create ]]; then
  [[ -n $claims_dir ]] \
    || refuse "pr-create checks its claims against a list built at call time, so it needs --claims-dir;" \
      "run it through dev/improve/create-outside-round-fresh.sh"
  fresh_claims_verify "$claims_dir" || exit 2
  outside_round_own_revision "$script_dir"
  outside_round_enter_revision "$own_revision"
else
  [[ -z $claims_dir ]] || refuse "$verb takes no --claims-dir: only pr-create checks claims against one"
  outside_round_enter
fi
exec "$live_script" "${args[@]}"
