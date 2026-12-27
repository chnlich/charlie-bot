# Whether the profile backup of a home runs on this host, read from the processes. The cron record is not enough: after
# a restart the first run's restic lives on while the record belongs to the catch-up run. scripts/switch-server.sh and
# scripts/release-follow.sh source this file.

# The switch's refusal text, which the follower matches in the switch log.
BACKUP_REFUSAL="the backup of this home is running"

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

# backup_alive HOME: a `restic ... backup HOME` or a `restic ... forget` of HOME is alive, the two long steps that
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
        backup) [ "$(readlink -f "${argv[i + 1]-}")" != "$home" ] || return 0 ;;
        forget) [ "$(readlink -f "$(restic_env_home "$pid")")" != "$home" ] || return 0 ;;
      esac
    done
  done
  return 1
}
