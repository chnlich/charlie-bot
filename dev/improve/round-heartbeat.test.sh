#!/usr/bin/env bash
# The launcher heartbeat of a round (round-heartbeat.sh) against real processes. A launcher stand-in holds the heartbeat
# over an ssh stand-in that runs the heartbeat's command on this host, as sshd does. A round stand-in runs in its own
# process group, as a round runs in its scope, and a systemctl stand-in ends the scope by killing that group, as systemd
# does. The round's watch runs in a wrapper stand-in outside the group. Each case ends the launcher in one way and
# checks that the round's group empties within the bound. The dropped-connection case checks that a live launcher keeps
# its round.
#
#   dev/improve/round-heartbeat.test.sh
set -euo pipefail

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
export MODULE=$SCRIPT_DIR/round-heartbeat.sh
export IMPROVE_HEARTBEAT_RETRY_SECONDS=1 IMPROVE_HEARTBEAT_POLL_SECONDS=1 IMPROVE_HEARTBEAT_GRACE_SECONDS=4
export LAUNCH=20261213T220740Z-1336529-29261 DIRECTION=code_style HOST=host3
# The longest a round may outlive its launcher: the grace, one poll, and slack for the stop and the process table.
BOUND=12

TMP_ROOT=$(mktemp -d)
LAUNCHER_PID= WRAPPER_PID= ROUND_PGID= BEFORE_PIDS=
# kill_case: ends every process the current case started. A case whose launcher already ended has nothing left to end.
kill_case() {
  [[ -n $LAUNCHER_PID ]] && kill -KILL -- "-$LAUNCHER_PID" 2>/dev/null || true
  [[ -n $WRAPPER_PID ]] && kill -KILL "$WRAPPER_PID" 2>/dev/null || true
  [[ -n $ROUND_PGID ]] && kill -KILL -- "-$ROUND_PGID" 2>/dev/null || true
}
cleanup() {
  kill_case
  rm -rf -- "$TMP_ROOT"
}
trap cleanup EXIT

mkdir -- "$TMP_ROOT/bin"
export PATH=$TMP_ROOT/bin:$PATH

# The ssh stand-in runs its last argument, the remote command, on this host. Its standard input is the connection's.
cat >"$TMP_ROOT/bin/ssh" <<'EOF'
#!/usr/bin/env bash
exec bash -c "${@: -1}"
EOF

# The systemctl stand-in ends the round's scope: it kills every process of the round's group, as the scope's end does.
cat >"$TMP_ROOT/bin/systemctl" <<'EOF'
#!/usr/bin/env bash
printf '%s\n' "$*" >>"$SYSTEMCTL_LOG"
case $* in
  "--user stop improve-$DIRECTION.scope")
    kill -KILL -- "-$(<"$ROUND_PGID_FILE")" 2>/dev/null || true
    ;;
  *)
    printf 'stub systemctl: unexpected call: %s\n' "$*" >&2
    exit 1
    ;;
esac
EOF

# The launcher stand-in holds the heartbeat as remote-launch.sh does, then waits for its round.
cat >"$TMP_ROOT/bin/launcher.sh" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
source "$MODULE"
SSH=(ssh -T -o BatchMode=yes -o ConnectTimeout=10)
mkfifo "$PAYLOAD/heartbeat"
exec 3<>"$PAYLOAD/heartbeat"
heartbeat_keep "$HOST" "bash -c 'cat >/dev/null' improve-heartbeat $LAUNCH $DIRECTION" 3>&- &
sleep 1000 3>&- &
wait
EOF

# The round's wrapper stand-in: the round starts in its own group, and the watch runs beside it, outside that group.
cat >"$TMP_ROOT/bin/wrapper.sh" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
source "$MODULE"
setsid bash "$ROUND" &
round_pid=$!
printf '%s\n' "$round_pid" >"$ROUND_PGID_FILE"
watch_launcher "$LAUNCH" "$DIRECTION" "$round_pid" &
wait "$round_pid" || true
EOF

# The round's processes: this shell and a child that stays in the round's group.
cat >"$TMP_ROOT/round.sh" <<'EOF'
#!/usr/bin/env bash
sleep 1000 &
wait
EOF
chmod 755 -- "$TMP_ROOT/bin/"*

source "$MODULE"

# wait_until <seconds> <command...>: runs the command every 0.2 s until it succeeds, and fails at the bound.
wait_until() {
  local deadline=$((SECONDS + $1))
  shift
  until "$@"; do
    (( SECONDS < deadline )) || return 1
    sleep 0.2
  done
}

# round_members: the number of live processes in the round's group. A zombie is not a live process.
round_members() {
  local stat fields state pgrp count=0
  for stat in /proc/[0-9]*/stat; do
    { read -r fields; } 2>/dev/null <"$stat" || continue
    fields=${fields##*) }
    read -r state _ pgrp _ <<<"$fields"
    if [[ $state != Z && $pgrp == "$ROUND_PGID" ]]; then
      count=$((count + 1))
    fi
  done
  printf '%s\n' "$count"
}

round_alive() {
  [[ $(round_members) -gt 0 ]]
}

round_empty() {
  [[ $(round_members) == 0 ]]
}

# heartbeat_renewed: whether the launch holds a heartbeat connection that is not one the case recorded before.
heartbeat_renewed() {
  local now
  now=$(heartbeat_pids "$LAUNCH" "$DIRECTION")
  [[ -n $now && $now != "$BEFORE_PIDS" ]]
}

# start_case <name>: starts the launcher stand-in and the wrapper with the round, and waits until the heartbeat is
# connected and the round runs.
start_case() {
  local case_dir=$TMP_ROOT/$1
  mkdir -- "$case_dir" "$case_dir/payload"
  export PAYLOAD=$case_dir/payload ROUND_PGID_FILE=$case_dir/round.pgid SYSTEMCTL_LOG=$case_dir/systemctl.log
  export ROUND=$TMP_ROOT/round.sh
  setsid bash "$TMP_ROOT/bin/launcher.sh" &
  LAUNCHER_PID=$!
  bash "$TMP_ROOT/bin/wrapper.sh" &
  WRAPPER_PID=$!
  wait_until 10 heartbeat_live "$LAUNCH" "$DIRECTION" || { echo "FAIL $1: no heartbeat connected" >&2; exit 1; }
  wait_until 10 test -s "$ROUND_PGID_FILE" || { echo "FAIL $1: the round never started" >&2; exit 1; }
  ROUND_PGID=$(<"$ROUND_PGID_FILE")
  wait_until 5 round_alive || { echo "FAIL $1: the round has no live process" >&2; exit 1; }
}

# end_case: ends what the case started, so the next case starts with no process of its own.
end_case() {
  kill_case
  LAUNCHER_PID= WRAPPER_PID= ROUND_PGID= BEFORE_PIDS=
}

# expect_round_stops <case>: the round's group must empty within the bound after its launcher ended.
expect_round_stops() {
  wait_until "$BOUND" round_empty || {
    echo "FAIL $1: $(round_members) processes of the round still live $BOUND s after its launcher ended" >&2
    exit 1
  }
  echo "ok $1: the round stopped within $BOUND s of its launcher ending"
}

# case: the launcher is killed alone, as a crash or a kill does.
start_case killed-launcher
kill -KILL "$LAUNCHER_PID"
expect_round_stops 'a killed launcher'
end_case

# case: the launcher's process group is terminated, as a session cancel does.
start_case cancelled-launcher
kill -TERM -- "-$LAUNCHER_PID"
expect_round_stops 'a cancelled launcher'
end_case

# case: the connection drops while the launcher lives. The launcher connects again, the round keeps running, and systemd
# is not asked to stop it; a later end of the launcher still stops the round.
start_case dropped-connection
BEFORE_PIDS=$(heartbeat_pids "$LAUNCH" "$DIRECTION")
for pid in $BEFORE_PIDS; do
  for child in $(pgrep -P "$pid" 2>/dev/null || true); do
    kill -KILL "$child" 2>/dev/null || true
  done
  kill -KILL "$pid" 2>/dev/null || true
done
wait_until 10 heartbeat_renewed || { echo "FAIL dropped-connection: the launcher did not connect again" >&2; exit 1; }
sleep $((2 * IMPROVE_HEARTBEAT_GRACE_SECONDS + 2))
round_alive || { echo "FAIL dropped-connection: the round stopped while its launcher lived" >&2; exit 1; }
[[ ! -s $SYSTEMCTL_LOG ]] || {
  echo "FAIL dropped-connection: systemd was asked to stop the round: $(<"$SYSTEMCTL_LOG")" >&2
  exit 1
}
echo 'ok dropped-connection: a live launcher kept its round through a dropped connection'
kill -TERM -- "-$LAUNCHER_PID"
expect_round_stops 'a launcher ended after a dropped connection'
end_case

echo 'ok: the launcher heartbeat stops a round whose launcher ends, by any route'
