#!/usr/bin/env bash
# Holds a push run of ci.yml until one of main's two places is free, for main-place.yml. It exits 0 to let the run's
# jobs start, and cancels its own run when a newer push replaces it while it waits.
#
# The runs that hold a place or ask for one are the unfinished push runs of main. A run starts at its first read while
# fewer than two older ones are unfinished. Once it has waited, any newer unfinished run replaces it. The newest run has
# no newer one, so it is never replaced.
# A failed read, a failed cancel and an hour of waiting each let the run start: a push is never left without checks.
# A waiting run reads the list once in 10 s, and the repository's job token allows 1,000 calls an hour.
set -uo pipefail

readonly PLACES=2 POLL_SECS=10 POLLS=360

for ((poll = 1; poll <= POLLS; poll++)); do
  numbers=$(gh api "repos/$GITHUB_REPOSITORY/actions/workflows/ci.yml/runs?branch=main&event=push&per_page=100" \
    --jq '.workflow_runs[] | select(.status != "completed") | .run_number') || {
    echo "the runs of main could not be read: starting"
    exit 0
  }
  older=0 newer=0
  for number in $numbers; do
    if ((number < GITHUB_RUN_NUMBER)); then
      older=$((older + 1))
    elif ((number > GITHUB_RUN_NUMBER)); then
      newer=$((newer + 1))
    fi
  done
  if ((older < PLACES && (poll == 1 || newer == 0))); then
    echo "older runs unfinished: $older: starting"
    exit 0
  fi
  if ((newer > 0)); then
    echo "a newer push replaces this waiting run: cancelling it"
    gh api --method POST "repos/$GITHUB_REPOSITORY/actions/runs/$GITHUB_RUN_ID/cancel" || exit 0
    # GitHub stops the job while it sleeps.
    sleep 300
    exit 0
  fi
  echo "older runs unfinished: $older: waiting"
  sleep "$POLL_SECS"
done
echo "no place after an hour: starting"
