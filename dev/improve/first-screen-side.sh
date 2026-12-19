#!/usr/bin/env bash
# The first-screen side of an improve-ux round: the command that a round's runner runs under a serve trial. It runs the
# first-screen check on one session page at each window size (ux-first-screen.mjs).
#
#   first-screen-side.sh <sender session id> <view path>
#
# The round sets the mock home and the browser; trial-side.sh sets the side output directory, and the serve trial
# exports the URL and authorization header:
#   IMPROVE_SIDE_OUTPUT  the side output directory; the timeline goes into it as first-screen-timeline.json, the file
#                        that first-screen-verdict.mjs and the side record check read;
#   IMPROVE_MOCK_HOME    the shared mock home that the trial was seeded from; `mock-home check` verifies it;
#   IMPROVE_BROWSER      the round's pinned Chrome, which ux-first-screen.mjs starts;
#   CHARLIEBOT_SERVE_URL and CHARLIEBOT_SERVE_AUTH_HEADER, which the serve trial exports.
#
# The check's exit status is the side's: 0 when every size settles with no finding (ux-first-screen-judge.mjs), 1 when a
# size is a finding, 2 when the check could not run. A run without IMPROVE_SIDE_OUTPUT stops with an error naming it.
# The serve trial puts the mock-home beside the server binary first on the command's PATH; the round's PATH supplies
# `charliebot`.
set -uo pipefail

if [[ $# -ne 2 ]]; then
  printf 'usage: first-screen-side.sh <sender session id> <view path>\n' >&2
  exit 2
fi
SENDER=$1
VIEW=$2
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
: "${IMPROVE_SIDE_OUTPUT:?first-screen-side.sh needs IMPROVE_SIDE_OUTPUT, the side output that trial-side.sh sets}"
: "${IMPROVE_MOCK_HOME:?first-screen-side.sh needs IMPROVE_MOCK_HOME, the shared mock home: the round sets it, and the serve launch passes it as --seed-home}"
: "${IMPROVE_BROWSER:?first-screen-side.sh needs IMPROVE_BROWSER, the pinned Chrome of the round}"
: "${CHARLIEBOT_SERVE_URL:?first-screen-side.sh needs CHARLIEBOT_SERVE_URL, which the serve trial exports}"
: "${CHARLIEBOT_SERVE_AUTH_HEADER:?first-screen-side.sh needs CHARLIEBOT_SERVE_AUTH_HEADER, set by the serve trial}"
# The timeline's one place: a fixed name at the top level of the side output. The caller chooses no output path.
OUT=$IMPROVE_SIDE_OUTPUT/first-screen-timeline.json

mock-home check "$IMPROVE_MOCK_HOME" "$CHARLIEBOT_SERVE_URL" \
  || { echo "SIDE FAIL: mock-home check on $IMPROVE_MOCK_HOME"; exit 2; }

# The trial's header is `Authorization: Bearer <key>`; ux-first-screen.mjs takes the bare key.
KEY=${CHARLIEBOT_SERVE_AUTH_HEADER#*Bearer }
KEY=${KEY// /}
export CHARLIEBOT_ACCESS_KEY=$KEY

node "$HERE/ux-first-screen.mjs" "$CHARLIEBOT_SERVE_URL" "$VIEW" "$SENDER" "$OUT"
status=$?
if [[ $status -eq 2 ]]; then
  echo "SIDE FAIL: the first-screen check of $VIEW could not run"
fi
exit "$status"
