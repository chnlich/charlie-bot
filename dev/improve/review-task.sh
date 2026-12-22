#!/usr/bin/env bash
# Write one review's task file: the review prompt, then the round's settled items when the launch carries them, then the
# lines that name the pull request and its images.
#
#   review-task.sh <task file> <PR number> [<evidence directory> <body file>]
#
# The round runs this for every review it starts, the rerun included, so each review reads the same settled items. The
# prompt is code_review_prompt.md beside this script. The launch directory's settled.md, which remote-launch.sh writes
# from the dispatch note, goes in verbatim; without it the file is the prompt and the pull request's lines alone. The
# EVIDENCE line, when an evidence directory is named, comes before the PR line, which is the file's last line. The body
# file holds the pull request's body; after the EVIDENCE line, one IMAGE line names the path in the evidence directory of
# each image that web_evidence_body_names (web-evidence.sh) prints for it, the images the merge requires the review to
# read.
#
# It reads the prompt, the body file and $IMPROVE_LAUNCH_DIR, and it writes only the task file.
set -euo pipefail

if (( $# != 2 && $# != 4 )); then
  printf 'usage: %s <task file> <PR number> [<evidence directory> <body file>]\n' "$0" >&2
  exit 2
fi
task=$1
pr=$2
evidence=${3-}
body=${4-}
[[ $pr =~ ^[0-9]+$ ]] || {
  printf 'not a pull request number: %s\n' "$pr" >&2
  exit 2
}

script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
settled=${IMPROVE_LAUNCH_DIR:?IMPROVE_LAUNCH_DIR is not set}/settled.md
source "$script_dir/web-evidence.sh"
images=
if [[ -n $body ]]; then
  images=$(web_evidence_body_names "$body")
fi
{
  cat -- "$script_dir/code_review_prompt.md"
  if [[ -e $settled ]]; then
    printf '\n'
    cat -- "$settled"
    printf '\n'
  fi
  if [[ -n $evidence ]]; then
    printf 'EVIDENCE: %s\n' "$evidence"
    while IFS= read -r name; do
      [[ -z $name ]] || printf 'IMAGE: %s/%s\n' "$evidence" "$name"
    done <<<"$images"
  fi
  printf 'PR: %s\n' "$pr"
} >"$task"
