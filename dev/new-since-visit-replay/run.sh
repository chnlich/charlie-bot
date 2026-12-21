#!/usr/bin/env bash
# Replays the recorded session opens through the "new since your last visit" marker.
#
#   dev/new-since-visit-replay/run.sh --home <charliebot home> --opens <opens_join.json> [--out <dir>] [--only <sid>]...
#
# The Rust bin (crates/app/server/src/bin/new-since-replay.rs) rebuilds each open's bootstrap window by
# truncating the session's event logs at the open's timestamp inside a scratch home and calling the store's
# own build_bootstrap_payload; replay.mjs then runs the page's real Chat.NewSince.spec and Chat.ForYou.items
# over the result. Outputs land in <out>/opens.jsonl, replay_results.jsonl and replay_report.md.
#
# The binary is built on an x86_64 build host through dev/remote-run (the build hosts' architectures differ, and the
# replay reads the recorded logs on this host), then copied here: NEW_SINCE_REPLAY_BIN names the copy. See README.
set -euo pipefail

HERE=$(cd "$(dirname "$0")" && pwd)
REPO=$(cd "$HERE/../.." && pwd)
OUT=${OUT:-/tmp/new-since-visit-replay}
BIN=${NEW_SINCE_REPLAY_BIN:-}
ARGS=()

while [[ $# -gt 0 ]]; do
  case "$1" in
    --home|--opens|--only|--max-open-mb) ARGS+=("$1" "$2"); shift 2 ;;
    --out) OUT=$2; shift 2 ;;
    *) echo "unknown argument $1" >&2; exit 2 ;;
  esac
done
[[ ${#ARGS[@]} -ge 4 ]] || { sed -n '2,12p' "$0"; exit 2; }

[[ -n $BIN ]] || { echo "NEW_SINCE_REPLAY_BIN must name the x86_64 new-since-replay binary (see README)" >&2; exit 2; }
[[ -x $BIN ]] || { echo "NEW_SINCE_REPLAY_BIN is not an executable: $BIN" >&2; exit 2; }

"$BIN" --out "$OUT" "${ARGS[@]}"
node "$HERE/replay.mjs" "$OUT/opens.jsonl" "$REPO" "$OUT"
