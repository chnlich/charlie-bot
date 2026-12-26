#!/usr/bin/env bash
# CHARLIEBOT_ACCESS_KEY=<key> scripts/live-capture.sh PORT OUTPUT_DIRECTORY
# Check the new release before the switch completes. Each page and viewport gets one retry.
set -euo pipefail
unset CHARLIEBOT_RUN_TOKEN
: "${CHARLIEBOT_ACCESS_KEY:?missing access key}"
deadline=$((EPOCHSECONDS + 300))
repo=${CHARLIEBOT_REPO_ROOT:-$(cd "$(dirname "$0")/.." && pwd)}
file=$(jq -rn --arg path "$repo/prompts/explain_template.html" '$path | split("/") | map(@uri) | join("/")')
base="http://127.0.0.1:${1:?missing port}"
out=${2:?missing output directory}
shot="$(dirname "$0")/live-shot.mjs"
export LIVE_SHOT_FAIL_ON_PAGE_ERROR=1

# The active session list is newest first. A home with no open session has no session page to check.
session=$(curl -fsS --max-time 20 -H @<(printf 'Authorization: Bearer %s\n' "$CHARLIEBOT_ACCESS_KEY") \
  "$base/api/sessions/" | jq -er 'arrays | (.[0].id // "") | strings | @uri') || {
  echo "live pages: /api/sessions/ did not supply a session list" >&2
  exit 1
}
pages=(/ /token-usage /voice-recordings /host-auth /home /diff "/absolute_filepath$file")
if [[ -n $session ]]; then
  pages+=("/?session=$session")
else
  echo "live pages: no open session, so no session page to check"
fi

capture() {
  local page=$1 size=$2 name=${1#/} attempt start detail rc
  [[ $name != \?session=* ]] || name=session
  [[ $name != absolute_filepath/* ]] || name=explain
  for attempt in 1 2; do
    start=$(date +%s%3N)
    rc=0
    detail=$(node "$shot" "$base" "$page" "${size%x*}" "${size#*x}" \
      "$out/${name:-index}-$size.png" 2>&1) || rc=$?
    if (( rc == 0 )); then
      echo "live pages: $page $size attempt $attempt passed in $(($(date +%s%3N) - start)) ms"
      return 0
    fi
    echo "live pages: $page $size attempt $attempt failed: ${detail:-exit $rc}" >&2
  done
  return 1
}

export -f capture
export base out shot
remaining=$((deadline - EPOCHSECONDS))
rc=124
if (( remaining > 0 )); then
  rc=0
  for page in "${pages[@]}"; do
    for size in 1920x955 859x826 411x830; do
      printf '%s\0%s\0' "$page" "$size"
    done
  done | timeout -k 2 "$remaining" xargs -0 -n 2 -P 4 bash -c 'capture "$@"' bash || rc=$?
fi
if (( rc == 124 || rc == 137 )); then
  read -r one five fifteen _ < /proc/loadavg
  echo "live pages: timed out after 5 minutes, host load average $one $five $fifteen" >&2
fi
exit "$rc"
