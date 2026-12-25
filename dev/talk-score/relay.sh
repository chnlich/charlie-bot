#!/usr/bin/env bash
# relay.mjs against a trial server of this commit, on a build host (it starts a server, AGENTS.md "Live
# Verification"):
#   dev/remote-run/run.sh bash dev/talk-score/relay.sh <staged dir> [--runs N]
# <staged dir> is a directory on the build host outside the tree, holding voice.yaml (a whole `voice:` block whose
# talk.trial names the real front and a transcriber, with TRIAL_SESSION as its session), credentials.yaml (the one
# section those two name) and clips/ (make-clips.mjs). The runs are done with the transcriber and then without it; the
# results and the server's logs are left in <staged dir>.
set -euo pipefail
ROOT=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd)
BIN="$ROOT/rust/target/release"

if [[ ${1:-} == --inner ]]; then
  STAGE=$2
  shift 2
  session=$(jq -r '.sessions[0].id' "$IMPROVE_MOCK_HOME/manifest.json")
  cat "$STAGE/credentials.yaml" >> "$CHARLIEBOT_HOME/credentials.yaml"
  sed "s/TRIAL_SESSION/$session/" "$STAGE/voice.yaml" >> "$CHARLIEBOT_HOME/config.yaml"
  export TALK_RELAY_SESSION=$session
  node "$ROOT/dev/talk-score/relay.mjs" --out "$STAGE/out/relay-on" "$@"
  sed -i '/^ *transcriber:/d' "$CHARLIEBOT_HOME/config.yaml"
  node "$ROOT/dev/talk-score/relay.mjs" --out "$STAGE/out/relay-off" "$@"
  exit 0
fi

STAGE=$(cd -- "$1" && pwd)
shift
mkdir -p "$ROOT/dev/talk-score/clips"
cp "$STAGE"/clips/*.pcm "$ROOT/dev/talk-score/clips/"
(cd "$ROOT/rust" && cargo build --release --locked -p charliebot-server -p charliebot-cli -p charliebot-mock-home)
SCRATCH=$(mktemp -d "${TMPDIR:-/tmp}/talk-relay.XXXXXX")
# The server's logs stay beside the results.
trap 'rm -rf -- "$STAGE/logs"; cp -r "$SCRATCH/live-home/logs" "$STAGE/logs"; rm -rf -- "$SCRATCH"' EXIT
mkdir -p "$SCRATCH/live-home"
# The trial reads a stand-in model endpoint from this home; nothing calls it.
cat > "$SCRATCH/live-home/config.yaml" <<'YAML'
backends:
  options:
    - id: talk-relay-stub
      label: Talk relay stub
      type: charlie-code
      model: talk/stub
      api_base: http://127.0.0.1:9/v1
YAML
printf '%s\n' '{"option": {"id": "talk-relay-stub", "model": "talk/stub", "api_base": "http://127.0.0.1:9/v1"}}' \
  > "$SCRATCH/live-home/probe-answer.json"
"$BIN/mock-home" generate "$SCRATCH/mock-home" --sessions 24 --seed 1 --shape view --language english
# trial.sh requires a charlie-code on PATH. The trial runs no agent, so a stub that fails serves.
mkdir -p "$SCRATCH/bin"
printf '#!/bin/sh\nexit 1\n' > "$SCRATCH/bin/charlie-code"
chmod +x "$SCRATCH/bin/charlie-code"
PATH="$SCRATCH/bin:$PATH" CHARLIEBOT_HOME="$SCRATCH/live-home" CHARLIEBOT_TRIAL_PROBE_ANSWER="$SCRATCH/live-home/probe-answer.json" \
  systemd-run --user --scope -p MemoryMax=16G -p MemorySwapMax=0 --unit="talk-relay-$$" \
  "$ROOT/scripts/release/trial.sh" --serve --in-caller-scope --seed-home "$SCRATCH/mock-home" \
  "$(git -C "$ROOT" rev-parse HEAD)" "$BIN/charliebot-server" -- "$ROOT/dev/talk-score/relay.sh" --inner "$STAGE" "$@"
