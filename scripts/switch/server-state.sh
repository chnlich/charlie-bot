#!/usr/bin/env bash
# The server's state for a readback whose version request got no answer: scripts/switch-server.sh sources this file, and
# the read runs this same file as a command, so `timeout` can bound it.
#
#   server-state.sh PORT PANE_PID
#
# It prints the processes that listen on PORT with their parents up to PANE_PID, each listener's threads, and the TCP
# sockets on PORT with their queues, all from /proc and ss, with no root. It prints command names, never argument
# lists. A read that fails leaves one line that says so.
#
# The state is read while the request is still open, SERVER_STATE_AFTER_S into the readback: a server that sees curl
# hang up closes the connection, so after curl ends the failed request's sockets can be gone. A readback that fails
# before that time is read when it fails. The sourced functions use the switch's WORK, PORT, PANE_PID, API_STATUS and
# log.

# 3 s short of the request's 15 s limit, so the read and its 2 s bound end while the request is open.
SERVER_STATE_AFTER_S=12

# server_state_process PID: one line for PID.
server_state_process() {
  local stat comm="" wchan="" state ppid pgrp tpgid
  { IFS= read -r stat < "/proc/$1/stat"; } 2> /dev/null || {
    echo "process pid=$1: cannot read /proc/$1/stat"
    return 1
  }
  read -r state ppid pgrp _ _ tpgid _ <<< "${stat##*) }"
  { IFS= read -r comm < "/proc/$1/comm"; } 2> /dev/null
  { read -r wchan < "/proc/$1/wchan"; } 2> /dev/null
  echo "process pid=$1 state=$state pgrp=$pgrp tpgid=$tpgid wchan=${wchan:-unreadable} comm=$comm"
  PARENT_PID=$ppid
}

# server_state_threads PID: one line for each thread of PID.
server_state_threads() {
  local task stat wchan
  for task in "/proc/$1/task"/*; do
    { IFS= read -r stat < "$task/stat"; } 2> /dev/null || {
      echo "thread tid=${task##*/}: cannot read $task/stat"
      continue
    }
    stat=${stat##*) }
    wchan=""
    { read -r wchan < "$task/wchan"; } 2> /dev/null
    echo "thread tid=${task##*/} state=${stat%% *} wchan=${wchan:-unreadable}"
  done
}

# server_state_read PORT PANE_PID: the sockets first, since they are what the request's end changes.
server_state_read() {
  local port=$1 pane_pid=$2 out rc=0 state recv send local_end peer listeners="" pid
  out="$(ss -Htan "( sport = :$port or dport = :$port )" 2>&1)" || rc=$?
  if [ "$rc" -ne 0 ]; then
    echo "sockets: ss exited $rc: ${out%%$'\n'*}"
  else
    while read -r state recv send local_end peer _; do
      [ -z "$state" ] || echo "socket $state recv-q=$recv send-q=$send local=$local_end peer=$peer"
    done <<< "$out"
  fi
  rc=0
  out="$(ss -Hltnp "sport = :$port" 2>&1)" || rc=$?
  if [ "$rc" -ne 0 ]; then
    echo "processes: ss exited $rc: ${out%%$'\n'*}"
    return 0
  fi
  while [[ $out =~ pid=([0-9]+) ]]; do
    pid=${BASH_REMATCH[1]}
    out=${out#*"${BASH_REMATCH[0]}"}
    [[ " $listeners " == *" $pid "* ]] || listeners+=" $pid"
  done
  [ -n "$listeners" ] || echo "processes: none listens on port $port"
  for pid in $listeners; do
    server_state_process "$pid" || continue
    server_state_threads "$pid"
    while [ "$pid" != "$pane_pid" ] && [ "$PARENT_PID" -gt 1 ]; do
      pid=$PARENT_PID
      server_state_process "$pid" || break
    done
  done
}

# server_state_bounded FILE: the read into FILE, cut at 2 s.
server_state_bounded() {
  local rc=0
  timeout -s KILL 2 bash "${BASH_SOURCE[0]}" "$PORT" "$PANE_PID" > "$1" 2> /dev/null || rc=$?
  case "$rc" in
    0) ;;
    124 | 137) echo "the read did not finish within 2s" >> "$1" ;;
    *) echo "the read failed: exit $rc" >> "$1" ;;
  esac
}

# server_state_watch: starts the timer whose expiry reads the state. server_state_report or server_state_discard ends it.
# The timer is a `read`, not a `sleep`: a child process would hold the release lock's descriptor. A line on the timer's
# FIFO ends it, never a signal: a signalled subshell can run the switch's EXIT trap, which removes $WORK. The FIFO is
# opened before the fork, so a line written before the watcher reads is kept.
server_state_watch() {
  local timer="$WORK/server-state.timer"
  rm -f "$WORK/server-state"
  [ -p "$timer" ] || mkfifo "$timer" 2> /dev/null
  exec {SERVER_STATE_TIMER}<> "$timer"
  (
    read -r -t "$SERVER_STATE_AFTER_S" -u "$SERVER_STATE_TIMER"
    [ "$?" -gt 128 ] || exit # not a timeout: server_state_report reads when the request has ended
    server_state_bounded "$WORK/server-state"
  ) > /dev/null 2>&1 &
  SERVER_STATE_WATCHER=$!
}

# server_state_discard: ends the timer. A read under way finishes first, within its bound.
server_state_discard() {
  echo >&"$SERVER_STATE_TIMER"
  wait "$SERVER_STATE_WATCHER" 2> /dev/null
  exec {SERVER_STATE_TIMER}>&-
  return 0
}

# server_state_report: after a failed version poll, logs the state when the last request got no HTTP answer.
server_state_report() {
  server_state_discard
  [ "$API_STATUS" = 000 ] || return 0
  local when="${SERVER_STATE_AFTER_S}s into the readback" line
  if [ ! -e "$WORK/server-state" ]; then
    when="after the request ended"
    server_state_bounded "$WORK/server-state"
  fi
  log "readback: server state read $when:"
  while IFS= read -r line; do
    log "readback state: $line"
  done < "$WORK/server-state"
}

if [ "${BASH_SOURCE[0]}" = "$0" ]; then
  server_state_read "$@"
fi
