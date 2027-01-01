# The GitHub reads of scripts/release-follow.sh, paced to its hourly budget. Sourced by it after required-checks.sh and
# ci-run.sh, whose release_rows and ci_build_green these replace, it defines functions and runs nothing on load. The
# follower supplies pause, stop_requested, git, DRY_RUN, POLL_S, WORK, RUNTIME and REPO_SLUG.

gh() {
  if [ "$1 $2" = "run list" ]; then
    reserve_reads 2 || return 1
    timeout -k 5 60 gh "$@" && return 0
    echo "gh run list failed" >&2
    return 1
  fi
  timeout -k 5 60 gh "$@"
}

# The gates read serially in command substitutions. Share the next request time across those subshells.
reserve_reads() {
  local cost=$1 next now delay
  [ "$DRY_RUN" = 0 ] && awk -v poll="$POLL_S" 'BEGIN {exit !(poll >= 60)}' || return 0
  now=$EPOCHSECONDS
  next=0
  if [ -f "$WORK/next-read" ]; then
    read -r next < "$WORK/next-read" || return 1
  fi
  (( next >= now )) || next=$now
  delay=$((next + cost * 13 - now - 20 * 13))
  if (( delay > 0 )); then
    pause "$delay"
    stop_requested && return 1
  fi
  echo "$((next + cost * 13))" > "$WORK/next-read"
}

# Each filter emits one line per item. Request pages separately so every page spends a slot.
release_rows() {
  local page=1 rows
  while :; do
    reserve_reads 1 || return 1
    rows=$(gh api "$1&page=$page" --jq "$3") || return 1
    [ -n "$rows" ] || return 0
    printf '%s\n' "$rows"
    [ "$(wc -l <<< "$rows")" -eq 100 ] || return 0
    ((page++))
  done
}

ci_build_green() {
  local jobs
  jobs=$(release_rows "repos/$1/actions/runs/$2/jobs?per_page=100" --jq \
    '.jobs[] | [.name, .conclusion] | @tsv') || return 1
  if grep -Fxq $'release-build\tsuccess' <<< "$jobs"; then echo true; else echo false; fi
}

# green_commits LIVE: the head commit of each successful ci.yml run of main since LIVE, one per line. A run of a commit
# newer than LIVE starts after LIVE was committed. These are the candidates; release_checks gives each one's verdict.
green_commits() {
  local since
  since=$(TZ=UTC0 git -C "$RUNTIME" log -1 --format=%cd --date=format-local:%Y-%m-%dT%H:%M:%SZ "$1") || return 1
  release_rows "repos/$REPO_SLUG/actions/workflows/ci.yml/runs?branch=main&status=success&created=%3E%3D$since&per_page=100" \
    --jq '.workflow_runs[].head_sha'
}
