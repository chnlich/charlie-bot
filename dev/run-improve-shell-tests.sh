#!/usr/bin/env bash
# Runs the improve kit's shell tests, every dev/improve/*.test.sh, for ci.yml's node-integration-support job. A failing file is named
# and the files after it still run; the exit status is 1 when any file failed.
#
#   dev/run-improve-shell-tests.sh <run selected: true|false> [test dir] [file name...]
#
# The files in SELECTED_ONLY run only when the integration selection names a node test. Every other file always runs, so
# a new file needs no edit here. With file names, only those files of the test dir run (the pre-land run).
set -uo pipefail

SELECTED_ONLY=(
  commit-bin evidence-copy free-floor freshness-check inflight-files inflight-owners launch-parallel live-sample
  live-sessions merge-safety merge-safety-replay merge-turn round-merge trial-synthetic-rewrap
)

selected=${1:?usage: run-improve-shell-tests.sh <true|false> [test dir] [file name...]}
[[ $selected == true || $selected == false ]] || { echo "the first argument is true or false, not $selected" >&2; exit 2; }
dir=${2:-$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/improve" && pwd)}
shopt -s nullglob
files=("$dir"/*.test.sh)
if (( $# > 2 )); then
  files=("${@:3}")
  files=("${files[@]/#/$dir/}")
fi
(( ${#files[@]} > 0 )) || { echo "no *.test.sh file in $dir" >&2; exit 2; }

logs=$(mktemp -d)
trap 'rm -rf -- "$logs"' EXIT

# Each file runs in its own temporary directory and names its own units and cgroups, so the files run side by side, one
# per processor. Each file's output is kept apart and printed as one block, in name order.
run_one() {
  local start=$SECONDS status
  timeout 600 bash "$1"
  status=$?
  echo "=== done: ${1##*/} exit $status in $((SECONDS - start)) s"
  return "$status"
}

limit=$(nproc)
ran=()
pids=()
for file in "${files[@]}"; do
  name=${file##*/}
  if [[ $selected == false && " ${SELECTED_ONLY[*]} " == *" ${name%.test.sh} "* ]]; then
    echo "=== not selected: $name"
    continue
  fi
  while (( $(jobs -rp | wc -l) >= limit )); do
    wait -n
  done
  run_one "$file" >"$logs/$name" 2>&1 &
  ran+=("$name")
  pids+=("$!")
done

failed=()
for i in "${!ran[@]}"; do
  wait "${pids[i]}" || failed+=("${ran[i]}")
  echo "=== run: ${ran[i]}"
  cat -- "$logs/${ran[i]}"
done

if (( ${#failed[@]} > 0 )); then
  echo "failed: ${failed[*]}" >&2
  exit 1
fi
