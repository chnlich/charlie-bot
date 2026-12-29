# The disk gate and the prewarm run beside the preflight's checks. A switch that ends early stops them.
GATE_PID=""
PREWARM_PID=""
PREWARM_OUT=""
# The longest the repeated passes (after a cut read group or a disk wait) may take together, and what is left of it.
PREWARM_REPEAT_S=300
PREWARM_REPEAT_LEFT=""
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

# prewarm_checkpoints [again]: waits for the prewarm before the old server stops, and starts it when nothing has. Exit 3
# says that a read group was cut at its time bound, so its files may still be cold: the prewarm runs again while the old
# server still serves, until no group is cut. With `again` the first pass here is already a repeated one.
# PREWARM_REPEAT_S bounds the time of all repeated passes of the switch, and a switch that uses it up refuses. A back run
# never repeats. Any other timeout or failure changes only the boot's time.
prewarm_checkpoints() {
  local out rc again=${1:-} left start
  while :; do
    left=""
    if [ -n "$again" ]; then
      [ -n "$PREWARM_REPEAT_LEFT" ] || PREWARM_REPEAT_LEFT=$PREWARM_REPEAT_S
      left=$PREWARM_REPEAT_LEFT
      if [ "$left" -le 0 ]; then
        # The follower reads a disk refusal only beside this `stayed busy` line.
        log "the root disk stayed busy for ${PREWARM_REPEAT_S}s of repeated prewarm passes"
        fail "disk check failed before the stop"
      fi
    fi
    start=$SECONDS
    prewarm_start "$left"
    rc=0
    wait "$PREWARM_PID" || rc=$?
    [ -z "$again" ] || PREWARM_REPEAT_LEFT=$((PREWARM_REPEAT_LEFT - (SECONDS - start)))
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
        # Only the total bound refuses the stop. A shorter pass timeout still lets it proceed.
        if [ -z "$again" ] || (( PREWARM_REPEAT_LEFT > 0 )); then
          log "prewarm checkpoints: no finish within ${PREWARM_WAIT_S}s; the switch goes on"
          return
        fi
        # The next turn refuses.
        again=1
        continue
        ;;
      *)
        log "prewarm checkpoints: exit $rc, the switch goes on: $out"
        return
        ;;
    esac
    again=1
    log "prewarm checkpoints: a read group was cut; reading again while the old server serves"
  done
}

# read_again_after_waits: the files of the last read pass leave the page cache during a disk wait, so after one the read
# groups run again and a new last sample follows them, until a sample passes without waiting. The waits keep their
# shared bound. A back run never waits, so it never reads again.
read_again_after_waits() {
  while [ "$DISK_WAITED" = 1 ]; do
    refuse_at_disk_bound
    log "the stop waited for the root disk; reading again while the old server serves"
    prewarm_checkpoints again
    DISK_WAITED=0
    wait_for_quiet_disk before-stop || fail "disk check failed before the stop"
  done
}

start_background_checks() {
  # The prewarm and the disk gate need no other check's result, so they start here and run beside the checks below.
  # The gate's verdict is read before `preflight passed`.
  prewarm_start
  if [ "${CHARLIEBOT_SWITCH_BACK_RUN:-0}" != 1 ]; then
    start_disk_bound
    # Exit 3: the gate passed after it had waited.
    (wait_for_quiet_disk || exit 1; [ "$DISK_WAITED" = 0 ] || exit 3) &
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
  local rc=0
  if [ -n "$GATE_PID" ]; then
    wait "$GATE_PID" || rc=$?
    case "$rc" in
      0) ;;
      3) DISK_WAITED=1 ;;
      *)
        fail "the root disk read stayed above ${DISK_QUIET_MB} MB/s within ${DISK_WAIT_S}s;" \
          "the heaviest readers are the lines above"
        ;;
    esac
    GATE_PID=""
  fi
}
