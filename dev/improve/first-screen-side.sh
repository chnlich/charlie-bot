#!/usr/bin/env bash
# The first-screen side of an improve-ux round: the command that a round's runner runs under a serve trial. It runs the
# first-screen check on one session page at each window size (ux-first-screen.mjs).
#
#   first-screen-side.sh <sender session id> <view path> <out file>
#
# The caller sets the mock home and the browser; the serve trial exports the URL and authorization header:
#   IMPROVE_MOCK_HOME    the shared mock home that the trial was seeded from; `mock-home check` verifies it;
#   IMPROVE_BROWSER      the round's pinned Chrome, which ux-first-screen.mjs starts;
#   CHARLIEBOT_SERVE_URL and CHARLIEBOT_SERVE_AUTH_HEADER, which the serve trial exports.
#
# The check's exit status is the side's: 0 when every size settles with no finding (ux-first-screen-judge.mjs), 1 when a
# size is a finding, 2 when the check could not run. The timeline goes to <out file>. `mock-home` comes from PATH.
set -uo pipefail

if [[ $# -ne 3 ]]; then
  printf 'usage: first-screen-side.sh <sender session id> <view path> <out file>\n' >&2
  exit 2
fi
SENDER=$1
VIEW=$2
OUT=$3
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
: "${IMPROVE_MOCK_HOME:?first-screen-side.sh needs IMPROVE_MOCK_HOME, the shared mock home: the round sets it, and the serve launch passes it as --seed-home}"
: "${IMPROVE_BROWSER:?first-screen-side.sh needs IMPROVE_BROWSER, the pinned Chrome of the round}"
: "${CHARLIEBOT_SERVE_URL:?first-screen-side.sh needs CHARLIEBOT_SERVE_URL, which the serve trial exports}"
: "${CHARLIEBOT_SERVE_AUTH_HEADER:?first-screen-side.sh needs CHARLIEBOT_SERVE_AUTH_HEADER, set by the serve trial}"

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
