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
set -euo pipefail

script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
source "$script_dir/outside-round.sh"

[[ $# -ge 1 ]] || { printf 'usage: github-post-outside-round.sh <verb> [arguments...]\n' >&2; exit 2; }
[[ $1 != pr-merge ]] \
  || refuse "pr-merge runs through merge-outside-round-fresh.sh, which checks the merge's claims and evidence first"

# Each --evidence-dir names a directory. A relative one resolves here, against the current directory, so the live script
# reads the directory the caller meant.
args=()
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
    *)
      args+=("$1")
      shift
      ;;
  esac
done

outside_round_enter
exec "$live_script" "${args[@]}"
