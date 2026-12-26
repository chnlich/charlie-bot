# The five ready actions of a release switch: their invocation, the voice backend record taken before the old server
# stops, and the private key file they read. scripts/switch-server.sh sources this file after the delegation check.
#
# scripts/switch/ready-actions.sh runs the actions side by side against the new server. Each does what a person does
# and reads what that person sees: voice uploads a spoken sample and requires a transcript; the usage page opens in
# headless Chrome; chat types in a session's composer and reads the assistant's answer from the page; a scheduled task
# fires on the next minute and its run ends success with an assistant message; a trigger wakes an idle session and its
# run ends success with an assistant message. The file retries each action once and names a failure with the server's
# own words. It runs alone against a server and a home, so an action can be tried without a switch.
#
# The voice action is skipped, with the reason logged, when the old server offered no voice backend: a host that never
# set voice up must still pass the other four. When the old server offered one, record_voice_offer records it before
# the old server stops, and the new server must offer it and transcribe with it, so a release that drops the host's
# voice backend fails.
#
# A back run runs only the usage page check: voice, chat, cron and wake do not run, because the old release already
# serves, and a model-side failure of the probe turn or the delegation check in a back run is logged and does not fail
# it. The actions' cleanup runs after each verdict and never changes it; its leftovers join the switch's final line.
#
# CHARLIEBOT_SWITCH_READY_ACTIONS replaces the actions file, which a test or a lab points at a stand-in. The actions'
# own bounds are documented in scripts/switch/ready-actions.sh.

# The file that runs the actions, and the voice backend the old server offered. The variable lets a test or a lab run
# a stand-in in its place, as the disk paths do; a switch without it runs the target tree's own file.
READY_ACTIONS="${CHARLIEBOT_SWITCH_READY_ACTIONS:-$SCRIPT_DIR/switch/ready-actions.sh}"
VOICE_BACKEND=""
ACTIONS_KEY_DIR=""

# prepare_actions_key: the private file that carries the access key to the ready actions. The actions read it after
# the stop, and the voice record reads it before the stop.
prepare_actions_key() {
  [ -z "$ACTIONS_KEY_DIR" ] || return 0
  ACTIONS_KEY_DIR="$(mktemp -d)" || return 1
  (umask 077; printf '%s\n' "$KEY" > "$ACTIONS_KEY_DIR/access-key")
}

# record_voice_offer: records the voice backend the old server offers, before the old server stops, and prepares the
# ready actions' key file. A host that never set voice up offers none, and the voice action is then skipped.
record_voice_offer() {
  prepare_actions_key || return 1
  [ "${CHARLIEBOT_SWITCH_BACK_RUN:-0}" != 1 ] || return 0
  VOICE_BACKEND="$("$READY_ACTIONS" --voice-offer --base "http://127.0.0.1:$PORT" \
    --key-file "$ACTIONS_KEY_DIR/access-key")" || return 1
  if [ -n "$VOICE_BACKEND" ]; then
    log "voice: the old server offers $VOICE_BACKEND; the new server must offer it and transcribe with it"
  else
    log "voice: the old server offers no voice backend; the voice action will be skipped"
  fi
}

# ready_actions [--only ACTION]: the actions against the new server, through their own file. The file retries each
# action once and names each failure with the server's own words; its cleanup leftovers join the switch's final line.
ready_actions() {
  local rc args=(--base "http://127.0.0.1:$PORT" --home "$HOME_DIR"
    --key-file "$ACTIONS_KEY_DIR/access-key" --backend "$CHECK_BACKEND"
    --voice-backend "$VOICE_BACKEND" --work "$WORK/actions")
  if [ "${1:-}" = --only ]; then
    args+=(--only "$2")
  fi
  "$READY_ACTIONS" "${args[@]}"
  rc=$?
  if [ -f "$WORK/actions/actions-leftovers" ]; then
    while IFS= read -r line; do
      CLEANUP_LEFT+="${CLEANUP_LEFT:+; }$line"
    done < "$WORK/actions/actions-leftovers"
  fi
  return "$rc"
}
