#!/usr/bin/env bash
# The kit's screenshot side of an improve round: the command that a round's runner runs under a serve trial. It captures
# one view at each window size, and each capture runs under that size's input profile.
#
#   shoot-side.sh <label> <evidence dir>
#
# The caller sets the view and mock-home variables; the serve trial exports the URL and authorization header:
#   IMPROVE_MOCK_HOME    the shared mock home that the trial was seeded from; `mock-home check` verifies it;
#   SHOT_VIEW            the view path to capture, such as /?session=<id>;
#   IMPROVE_BROWSER      the round's pinned Chrome, which ux-shot.mjs starts;
#   CHARLIEBOT_SERVE_URL and CHARLIEBOT_SERVE_AUTH_HEADER, which the serve trial exports.
#
# Each size writes chat-<label>-<WIDTH>x<HEIGHT>.png into the evidence directory. ux-shot.mjs applies each size's profile
# from ux-input-profile.mjs and checks it on the loaded page before that size's capture. A run whose check fails writes
# no PNG and exits 1. The serve trial puts the mock-home beside the server binary first on the command's PATH; the
# round's PATH supplies `charliebot`.
set -uo pipefail

LABEL=$1
EV=$2
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
: "${IMPROVE_MOCK_HOME:?shoot-side.sh needs IMPROVE_MOCK_HOME, the shared mock home: the round sets it, and the serve launch passes it as --seed-home}"
: "${SHOT_VIEW:?shoot-side.sh needs SHOT_VIEW, the view path to capture}"
: "${CHARLIEBOT_SERVE_URL:?shoot-side.sh needs CHARLIEBOT_SERVE_URL, which the serve trial exports}"
: "${CHARLIEBOT_SERVE_AUTH_HEADER:?shoot-side.sh needs CHARLIEBOT_SERVE_AUTH_HEADER, which the serve trial exports}"

mock-home check "$IMPROVE_MOCK_HOME" "$CHARLIEBOT_SERVE_URL" \
  || { echo "SIDE FAIL: mock-home check on $IMPROVE_MOCK_HOME"; exit 1; }
echo "SIDE mock-home check PASS home=$IMPROVE_MOCK_HOME label=$LABEL"

# Refuse stale window sizes before any capture: the CLI's list and the module's profiles must name the same sizes.
# The round's PATH supplies the charliebot CLI.
CLI_SIZES=$(timeout 30 charliebot screenshots sizes) \
  || { echo "SIDE FAIL: charliebot screenshots sizes"; exit 1; }
PROFILE_SIZES=$(node --input-type=module - "$HERE/ux-input-profile.mjs" <<'JS'
import { pathToFileURL } from 'node:url';

const { WINDOW_SIZES } = await import(pathToFileURL(process.argv[2]));
process.stdout.write(WINDOW_SIZES.map(({ width, height }) => width + 'x' + height).join('\n'));
JS
) || { echo "SIDE FAIL: the input profile's window sizes"; exit 1; }
if [ "$CLI_SIZES" != "$PROFILE_SIZES" ]; then
  printf 'SIDE FAIL: charliebot screenshots sizes differs from the input profile; no capture\n'
  printf 'cli sizes:\n%s\nprofile sizes:\n%s\n' "$CLI_SIZES" "$PROFILE_SIZES"
  exit 1
fi

# The trial's header is `Authorization: Bearer <key>`; ux-shot.mjs takes the bare key.
KEY=${CHARLIEBOT_SERVE_AUTH_HEADER#*Bearer }
KEY=${KEY// /}
export CHARLIEBOT_ACCESS_KEY=$KEY

node "$HERE/ux-shot.mjs" "$CHARLIEBOT_SERVE_URL" "$SHOT_VIEW" "$EV/chat-$LABEL" \
  || { echo "SIDE FAIL: capture of $SHOT_VIEW at each window size"; exit 1; }
echo "SIDE captured every size into $EV"
exit 0
