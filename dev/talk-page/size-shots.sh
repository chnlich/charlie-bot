#!/usr/bin/env bash
# Runs the talk page's browser check at each window size of dev/window-sizes.json, so the landing's screenshots of the
# home card and of each talk state exist at every size. Each size writes its screenshots and results into <out-dir>.
#
# Usage: CHARLIEBOT_TEST_CHROME_BIN=<chrome> TALK_ACCESS_KEY=<the server home's access key> \
#   dev/talk-page/size-shots.sh <server-base-url> <out-dir>
set -euo pipefail

here=$(cd -- "$(dirname -- "$0")" && pwd)
base=${1:?usage: size-shots.sh <server-base-url> <out-dir>}
out=${2:?usage: size-shots.sh <server-base-url> <out-dir>}

sizes=$(node -e '
const sizes = JSON.parse(require("fs").readFileSync(process.argv[1], "utf8"));
for (const s of sizes) console.log(`${s.width}x${s.height} ${s.touch ? 1 : 0}`);
' "$here/../window-sizes.json")

while read -r size touch; do
  TALK_CHECK_SIZE="$size" TALK_CHECK_TOUCH="$touch" node "$here/browser-check.mjs" "$base" "$out"
done <<< "$sizes"
