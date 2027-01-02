# The session files, brought to what the state database committed before a switch moves the clone and `current`.
# scripts/switch-server.sh sources this file and calls owed_state_copies from switch_move, after the serving
# server stops and before anything else moves. state_copy_failed and served_restart are its failure path, and
# state_copy_note names the copies that could not be written for the switch's last line. Sourcing defines
# functions only.
#
# `charliebot state copy` of the release `current` names does the writing: it exits 0 when the files agree with the
# database or every session is repaired, and 1 with one line for each session it could not repair. With no database, or one whose
# user_version is below 2, it changes nothing. The step runs only when `current` and the target name different
# releases — a start of the same release owes nothing — and only from a serving release whose `charliebot` has the
# command: a release that lacks it predates the database-decides change, so with it the files decide and the step
# is skipped. The switch log gets one line with the result and the time.

# state_copy_supported BIN: the release's `charliebot` has `state copy`. A binary that lacks it answers the unknown
# name with the usage exit 2, as probe_verb reads the switch-helper verbs.
state_copy_supported() {
  local bin=$1
  [ -x "$bin" ] || return 1
  "$bin" state copy --help < /dev/null > /dev/null 2>&1
  [ "$?" -ne 2 ]
}

# state_copy_report: the file a failed `state copy` leaves for the switch's last line, beside the switch log as the
# runs file sits beside it. Both runs of a switch derive it from the same log path, so the forward switch reads the
# names a switch back's own copy failure wrote.
state_copy_report() {
  [ -n "${LOG:-}" ] || return 1
  printf '%s.state-copy\n' "${LOG%.log}"
}

# owed_state_copies: runs `state copy` of the release that served. It reads CURRENT, TARGET_RELEASE, WORK, LOG and
# HOME_DIR, and returns 1 after leaving the command's output for state_copy_note when a copy could not be written.
owed_state_copies() {
  local rel bin out rc started ended report
  rel="$(basename "$(readlink "$CURRENT" 2> /dev/null)")"
  if [ -z "$rel" ] || [ "$rel" = "$TARGET_RELEASE" ]; then
    log "state copy: skipped, current names ${rel:-no release} and the target is $TARGET_RELEASE"
    return 0
  fi
  bin="$CURRENT/charliebot"
  if ! state_copy_supported "$bin"; then
    log "state copy: skipped, $rel has no state copy command; the files decide"
    return 0
  fi
  out="$WORK/state-copy.out"
  started="$(check_clock)"
  CHARLIEBOT_HOME="$HOME_DIR" "$bin" state copy > "$out" 2>&1
  rc=$?
  ended="$(check_clock)"
  if [ "$rc" -eq 0 ]; then
    log "state copy: $(tail -n 1 "$out") in $(( (ended - started) / 1000000 ))s"
    return 0
  fi
  if report="$(state_copy_report)"; then
    cp "$out" "$report"
  fi
  cat "$out"
  return 1
}

# state_copy_failed: `state copy` of the release that served failed, so the target does not start. A forward
# switch answers with the switch back, whose own run starts that release again; a back run has no switch back, so
# it starts the release here and exits nonzero, which the forward switch reads as the new release keeping the port.
state_copy_failed() {
  if [ "${CHARLIEBOT_SWITCH_BACK_RUN:-0}" = 1 ]; then
    served_restart || back_failed "state copy failed and the release that served did not start again"
    log "state copy failed; $OLD_IMPL serves port $PORT again"
    exit 1
  fi
  die "state copy failed"
}

# served_restart: start again the release `current` names — the release this run stopped before its `state copy`
# failed. The clone and `current` have not moved, so the launch serves that release. Only a back run calls it. After a
# forward switch with --config, that release served on the config the forward switch has since taken out, so it goes
# back in first (CHARLIEBOT_SWITCH_SERVED_CONFIG, scripts/switch/back-run.sh).
served_restart() {
  local rel
  rel="$(basename "$(readlink "$CURRENT" 2> /dev/null)")"
  [ -n "$rel" ] || return 1
  if [ -n "${CHARLIEBOT_SWITCH_SERVED_CONFIG:-}" ]; then
    helper config-replace "$CHARLIEBOT_SWITCH_SERVED_CONFIG" "$HOME_DIR" || return 1
  fi
  start_in_pane || return 1
  if ! wait_ready; then
    holder_stop_unready
    return 1
  fi
  holder_taken
  serving "rust $rel"
}

# state_copy_note: the copies a failed `state copy` could not write, for the switch's last line; nothing when no
# copy failed. The report sits beside the log, so a forward switch reads the names a switch back's copy failure
# wrote in the back run's own process.
state_copy_note() {
  local report text
  report="$(state_copy_report)" || return 0
  [ -f "$report" ] || return 0
  text="$(awk '{ printf "%s%s", (NR > 1 ? "; " : ""), $0 }' "$report")"
  printf '; state copy failed: %s' "$text"
}
