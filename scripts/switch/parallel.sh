# The disk gate and the prewarm run beside the preflight's checks. A switch that ends early stops them.
GATE_PID=""
PREWARM_PID=""
PREWARM_OUT=""
# The longest the repeated passes after a cut read group may take together.
PREWARM_REPEAT_S=300
stop_background() {
  [ -z "$GATE_PID" ] || kill "$GATE_PID" 2> /dev/null
  if [ -n "$PREWARM_PID" ]; then
    kill "$PREWARM_PID" 2> /dev/null
    rm -f "$PREWARM_OUT"
  fi
  GATE_PID=""
  PREWARM_PID=""
}

# prewarm_start: while the old server still serves, the target builds the live home's missing fact checkpoints and reads
# what the new server reads before its first session list, so the new boot finds it in the page cache. The preflight
# starts it, so it runs beside the checks. A back run only builds the checkpoints. LIMIT_S shortens the pass's bound.
prewarm_start() {
  [ -z "$PREWARM_PID" ] || return 0
  local -a timer=(timeout "$PREWARM_WAIT_S")
  # A zero pass timeout disables only that timer. Keep the helper in the outer timer's process group.
  if [ -n "${1:-}" ]; then
    timer=(timeout "$1" timeout --foreground "$PREWARM_WAIT_S")
  fi
  helper_binary
  PREWARM_OUT="$(mktemp /dev/shm/charliebot-switch-prewarm.XXXXXXXX)" || die "cannot make a file for the prewarm's output"
  "${timer[@]}" "$HELPER_BIN" switch-helper prewarm-checkpoints "$HOME_DIR" > "$PREWARM_OUT" 2>&1 &
  PREWARM_PID=$!
}

# prewarm_checkpoints: waits for the prewarm before the old server stops, and starts it when nothing has. Exit 3 says
# that a read group was cut at its time bound, so its files may still be cold: the prewarm runs again while the old
# server still serves, until no group is cut. PREWARM_REPEAT_S bounds the repeated passes, and a group still cut then
# refuses the switch. A back run never repeats. Any other timeout or failure changes only the boot's time.
prewarm_checkpoints() {
  local out rc left="" repeat_end=""
  while :; do
    prewarm_start "$left"
    rc=0
    wait "$PREWARM_PID" || rc=$?
    out="$(<"$PREWARM_OUT")"
    rm -f "$PREWARM_OUT"
    PREWARM_PID=""
    case "$rc" in
      0)
        log "prewarm checkpoints: $out"
        return
        ;;
      3)
        log "prewarm checkpoints: $out"
        [ "${CHARLIEBOT_SWITCH_BACK_RUN:-0}" != 1 ] || return 0
        ;;
      124)
        # Only the total deadline refuses the stop. A shorter pass timeout still lets it proceed.
        if [ -z "$repeat_end" ] || (( SECONDS < repeat_end )); then
          log "prewarm checkpoints: no finish within ${PREWARM_WAIT_S}s; the switch goes on"
          return
        fi
        ;;
      *)
        log "prewarm checkpoints: exit $rc, the switch goes on: $out"
        return
        ;;
    esac
    [ -n "$repeat_end" ] || repeat_end=$((SECONDS + PREWARM_REPEAT_S))
    left=$((repeat_end - SECONDS))
    if [ "$left" -le 0 ]; then
      # The follower reads a disk refusal only beside this `stayed busy` line.
      log "the root disk stayed busy for ${PREWARM_REPEAT_S}s of repeated prewarm passes; a read group is still cut"
      fail "disk check failed before the stop"
    fi
    log "prewarm checkpoints: a read group was cut; reading again while the old server serves"
  done
}

start_background_checks() {
  # The prewarm and the disk gate need no other check's result, so they start here and run beside the checks below.
  # The gate's verdict is read before `preflight passed`.
  prewarm_start
  if [ "${CHARLIEBOT_SWITCH_BACK_RUN:-0}" != 1 ]; then
    start_disk_bound
    wait_for_quiet_disk &
    GATE_PID=$!
  fi
}

check_release_configs() {
  # Each release checks its own config and source tree before the old server stops. The two checks run side by side.
  # A back run's old release is the one it stops only to fail over, so the serving release's check of the home is the
  # forward switch's check, not the back run's: the forward switch restored the backup this run reads.
  local checks target_pid old_pid="" target_rc=0 old_rc=0 refusal
  checks="$(mktemp -d /dev/shm/charliebot-switch-checks.XXXXXXXX)" || fail "cannot make a temporary directory for the config checks"
  helper config-check "$REPO_ROOT" "$TARGET_SHA" "$TARGET_HOME" "$RELEASE_DIR/charliebot-server" \
    > "$checks/target" &
  target_pid=$!
  if [ "${CHARLIEBOT_SWITCH_BACK_RUN:-0}" != 1 ]; then
    helper config-check "$REPO_ROOT" "$OLD_SHA" "$HOME_DIR" "$RELEASES_DIR/$PREV_CURRENT/charliebot-server" \
      > "$checks/old" &
    old_pid=$!
  fi
  wait "$target_pid" || target_rc=$?
  [ -z "$old_pid" ] || wait "$old_pid" || old_rc=$?
  if [ "$target_rc" -ne 0 ]; then
    refusal="$(<"$checks/target")"
    rm -rf "$checks"
    fail "--check-config of $TARGET_SHA rejects the home $HOME_DIR: ${refusal//$'\n'/; }"
  fi
  log "config check: rust $TARGET_SHA accepts $HOME_DIR"
  if [ -n "$old_pid" ]; then
    if [ "$old_rc" -ne 0 ]; then
      refusal="$(<"$checks/old")"
      rm -rf "$checks"
      fail "$OLD_IMPL --check-config of $OLD_SHA rejects the home $HOME_DIR: ${refusal//$'\n'/; }"
    fi
    log "config check: $OLD_IMPL accepts $HOME_DIR at $OLD_SHA"
  fi
  rm -rf "$checks"
}

wait_for_disk_gate() {
  if [ -n "$GATE_PID" ]; then
    wait "$GATE_PID" \
      || fail "the root disk read stayed above ${DISK_QUIET_MB} MB/s within ${DISK_WAIT_S}s;" \
        "the heaviest readers are the lines above"
    GATE_PID=""
  fi
}
