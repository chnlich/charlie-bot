# The launcher heartbeat: how a round's remote side learns that its launcher is still there. remote-launch.sh sources it
# on the launcher, where heartbeat_keep runs ssh through the SSH array. remote-runner.sh sources it on the host, where
# the round's wrapper runs watch_launcher.
#
# The launcher keeps one ssh connection to the host open while it lives. The connection's remote command is
#   bash -c 'cat >/dev/null' improve-heartbeat <launch id> <direction>
# and its standard input is a fifo whose only writer is the launcher's descriptor 3. The launcher ends that writer by
# ending, by any route: a session cancel, a kill or a crash. The connection then sees end of input, and the heartbeat
# process ends on the host. watch_launcher stops the round's scope once the heartbeat has stayed absent for
# HEARTBEAT_GRACE_SECONDS.
#
# A connection that drops while the launcher lives does not end the round: heartbeat_keep connects again every
# HEARTBEAT_RETRY_SECONDS. Only a launcher that stays gone, or a partition longer than the grace, stops a round.
# Every child that the launcher starts while it holds descriptor 3 must close it (3>&-), unless the child ends
# within a bounded time: a child that lives on holds the writer, and the heartbeat then outlives the launcher.

# Bounds in seconds. The host's watch reads the grace and poll bounds; the launcher reads the retry bound.
readonly HEARTBEAT_RETRY_SECONDS=${IMPROVE_HEARTBEAT_RETRY_SECONDS:-5}
readonly HEARTBEAT_POLL_SECONDS=${IMPROVE_HEARTBEAT_POLL_SECONDS:-10}
readonly HEARTBEAT_GRACE_SECONDS=${IMPROVE_HEARTBEAT_GRACE_SECONDS:-300}
for bound in "$HEARTBEAT_RETRY_SECONDS" "$HEARTBEAT_POLL_SECONDS" "$HEARTBEAT_GRACE_SECONDS"; do
  [[ $bound =~ ^[0-9]+$ ]] || {
    printf 'the heartbeat bounds are whole numbers of seconds: got %s\n' "$bound" >&2
    exit 1
  }
done

# heartbeat_keep <host> <command>: the launcher's loop, run in the background with descriptor 3 closed, as the launcher
# starts it. It opens the fifo through the launcher's own descriptor, so an open after the launcher has ended fails at
# once instead of waiting for a writer. The loop ends when the launcher no longer holds descriptor 3.
heartbeat_keep() {
  local status
  while [[ -e /proc/$$/fd/3 ]]; do
    status=0
    "${SSH[@]}" "$1" "$2" </proc/$$/fd/3 3>&- || status=$?
    [[ -e /proc/$$/fd/3 ]] || return 0
    printf 'the heartbeat to %s ended (ssh exit %s): connecting again in %s s\n' \
      "$1" "$status" "$HEARTBEAT_RETRY_SECONDS" >&2
    sleep "$HEARTBEAT_RETRY_SECONDS" >/dev/null 2>&1 3>&-
  done
}

# heartbeat_pids <launch id> <direction>: prints the pid of each heartbeat connection of this launch that runs on this
# host. The heartbeat's command line holds `improve-heartbeat <launch id> <direction>` as consecutive arguments.
heartbeat_pids() {
  local proc pid argument index
  local -a arguments
  for proc in /proc/[0-9]*/cmdline; do
    [[ -r $proc ]] || continue
    arguments=()
    while IFS= read -r -d '' argument; do
      arguments+=("$argument")
    done 2>/dev/null <"$proc" || continue
    for (( index = 0; index + 2 < ${#arguments[@]}; index++ )); do
      if [[ ${arguments[index]} == improve-heartbeat && ${arguments[index + 1]} == "$1" \
        && ${arguments[index + 2]} == "$2" ]]; then
        pid=${proc#/proc/}
        printf '%s\n' "${pid%/cmdline}"
        break
      fi
    done
  done
}

# heartbeat_live <launch id> <direction>: whether a heartbeat connection of this launch is open on this host.
heartbeat_live() {
  [[ -n $(heartbeat_pids "$1" "$2") ]]
}

# watch_launcher <launch id> <direction> <pid of the scope's systemd-run>: stops the round's scope once the launch's
# heartbeat has stayed absent for HEARTBEAT_GRACE_SECONDS. The watch runs in the round's wrapper, outside the scope, and
# it stops only while that systemd-run lives, so it never stops a scope that another launch started. Stopping the scope
# ends every process in it; the wrapper's cleanup then removes the round's cgroup and serve units.
watch_launcher() {
  local since=$SECONDS
  # The poll's sleep writes nowhere: a sleep that outlives this watch would otherwise hold the wrapper's output open.
  while sleep "$HEARTBEAT_POLL_SECONDS" >/dev/null 2>&1 && kill -0 "$3" 2>/dev/null; do
    if heartbeat_live "$1" "$2"; then
      since=$SECONDS
    elif (( SECONDS - since >= HEARTBEAT_GRACE_SECONDS )); then
      printf 'the launcher of launch %s is gone: its heartbeat stayed absent for %s s, so the round stops\n' \
        "$1" "$HEARTBEAT_GRACE_SECONDS" >&2
      systemctl --user stop "improve-$2.scope" && return 0
      printf 'cannot stop the round scope improve-%s.scope; trying again\n' "$2" >&2
    fi
  done
}
