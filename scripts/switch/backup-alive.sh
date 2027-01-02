# Whether a long job of a home runs on this host, read without state that a restart could lose. The profile backup is
# read from its restic processes, and a disk sweep from the flock it holds (rust/crates/features/disk_sweep): the
# kernel drops the lock when the server dies, so a dead server shows no sweep and no cleanup step is needed. A home
# whose server predates the sign never holds the lock, and the reads then show no job. scripts/switch-server.sh and
# scripts/release-follow.sh source this file.

# The switch's refusal texts, which the follower matches in the switch log.
BACKUP_REFUSAL="the backup of this home is running"
SWEEP_REFUSAL="the disk sweep of this home is running"

# restic_env_home PID: the home of a restic that names none in its arguments, from the environment the process
# started with: CHARLIEBOT_HOME, else $HOME/.charliebot, the default of scripts/home-paths.sh.
restic_env_home() {
  local entry charliebot_home="" user_home=""
  local -a environment
  mapfile -d '' -t environment 2> /dev/null < "/proc/$1/environ" || return 1
  for entry in "${environment[@]}"; do
    case "$entry" in
      CHARLIEBOT_HOME=*) charliebot_home="${entry#*=}" ;;
      HOME=*) user_home="${entry#*=}" ;;
    esac
  done
  printf '%s\n' "${charliebot_home:-$user_home/.charliebot}"
}

# The session-file move (rust/crates/features/cron/src/session_files) runs restic too and holds no switch: a stopped
# save, dump or prune loses nothing, because a local file goes only after a finished comparison.
#
# backup_alive HOME: a `restic ... backup HOME` or a `restic ... forget --keep-daily ...` of HOME is alive, the two long steps that
# rust/crates/features/cron/src/backup.rs runs in that order. No state covers the short time between them: a follower
# that goes on there reaches the check directly before the stop, which sees the forget.
backup_alive() {
  local home pid i
  local -a argv
  home="$(readlink -f "$1")"
  for pid in $(pgrep -f '(^|/)restic .*(backup|forget)( |$)'); do
    mapfile -d '' -t argv 2> /dev/null < "/proc/$pid/cmdline" || continue
    [[ "${argv[0]-}" =~ (^|/)restic$ ]] || continue
    for ((i = 1; i < ${#argv[@]}; i++)); do
      case "${argv[i]}" in
        backup) [ "$(readlink -f -- "${argv[i + 1]-}")" != "$home" ] || return 0 ;;
        # Only the backup's retention pass names --keep-daily. Every other forget leaves the switch free.
        forget)
          [[ " ${argv[*]} " == *" --keep-daily "* ]] || continue
          [ "$(readlink -f "$(restic_env_home "$pid")")" != "$home" ] || return 0
          ;;
      esac
    done
  done
  return 1
}

# sweep_alive HOME: a disk sweep that can delete files runs for HOME: an apply run of the `disk_sweep` handler holds
# an exclusive flock on $HOME/run/disk-sweep.lock from before its scan to after its last removal, however the run
# started. A read-only `charliebot disk-sweep list` takes no lock. The probe takes a shared non-blocking lock, which
# fails only while an exclusive holder — a sweep — has it, and probes never refuse each other.
sweep_alive() {
  local home lock fd
  command -v flock > /dev/null 2>&1 || return 1
  home="$(readlink -f "$1")"
  lock="$home/run/disk-sweep.lock"
  # No file, no holder: only a sweep creates it.
  [ -e "$lock" ] || return 1
  # The braces keep the redirection to this command: an `exec` without them would drop the caller's stderr for good.
  { exec {fd}<>"$lock"; } 2> /dev/null || return 1
  if flock -s -n "$fd" 2> /dev/null; then
    exec {fd}>&-
    return 1
  fi
  exec {fd}>&-
  return 0
}
