#!/usr/bin/env bash
# The listener holder of a switch: a process that listens on the server's port from right before the old server's stop
# until the launcher takes its socket, so a connection made in between waits for the new server instead of being
# refused. `charliebot switch-helper hold-listener` states what the process does. scripts/switch-server.sh starts and
# ends it, and scripts/start-server.sh takes the socket through the path holder_socket names. Sourcing this file
# defines functions only.
#
# The switch goes on without a holder when the holder cannot listen: an old server without SO_REUSEPORT is the case that
# the first switch to a release with a holder meets.

# The longest a connection waits for a server that does not come: the holder exits after it.
HOLDER_WAIT_S="${CHARLIEBOT_SWITCH_HOLDER_WAIT_S:-90}"
HOLDER_PID=""

# holder_socket HOME: the Unix socket the holder of HOME serves.
holder_socket() { printf '%s/state/listener_handoff.sock' "$1"; }

holder_settled() { [ -s "$WORK/holder.log" ]; }

# holder_start: starts the holder for the target config's address. It reads HOME_DIR, TARGET_HOME and WORK.
holder_start() {
  [ -z "$HOLDER_PID" ] || return 0
  helper_binary
  : > "$WORK/holder.log"
  "$HELPER_BIN" switch-helper hold-listener "$TARGET_HOME" "$(holder_socket "$HOME_DIR")" "$HOLDER_WAIT_S" \
    > "$WORK/holder.log" 2>&1 &
  HOLDER_PID=$!
  if poll 5 holder_settled && grep -q '^holding ' "$WORK/holder.log"; then
    log "listener handoff: a holder keeps port $PORT open while the server restarts, for up to ${HOLDER_WAIT_S}s"
  else
    log "listener handoff: not used, the new server binds the port itself: $(tr '\n' ' ' < "$WORK/holder.log")"
    holder_end
  fi
}

# holder_taken: after server_ready, logs which way the new server got the port, and ends the holder.
holder_taken() {
  [ -n "$HOLDER_PID" ] || return 0
  if grep -q '^handed over' "$WORK/holder.log"; then
    log "listener handoff: the new server serves the socket the holder kept open"
  else
    log "listener handoff: the new server did not take the holder's socket; it bound the port itself"
  fi
  holder_end
}

# holder_end: stops the holder, so no socket that no server will serve keeps a client waiting.
holder_end() {
  [ -n "$HOLDER_PID" ] || return 0
  kill "$HOLDER_PID" 2> /dev/null
  wait "$HOLDER_PID" 2> /dev/null
  HOLDER_PID=""
  rm -f "$(holder_socket "$HOME_DIR")"
}

# After handoff the booting server alone holds the queue. Stop it before rollback, whose own
# preflight can fail. A back run has no further rollback at all.
holder_stop_unready() {
  local LISTENER OLD_IMPL
  [ -n "$HOLDER_PID" ] && grep -q '^handed over' "$WORK/holder.log" || return 0
  LISTENER="$(listener_pids)"
  [ -n "$LISTENER" ] && [[ "$LISTENER" != *$'\n'* ]] || return 0
  OLD_IMPL="$(impl_of_pid "$LISTENER")"
  [ "$OLD_IMPL" = "$WANT" ] || return 0
  log "stopping the unready server that took the held socket"
  stop_old || die "the unready server did not stop"
}
