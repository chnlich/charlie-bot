# Whether the profile backup of a home runs on this host, read from the processes. The cron record is not enough: after
# a restart the first run's restic lives on while the record belongs to the catch-up run. scripts/switch-server.sh and
# scripts/release-follow.sh source this file.

# The switch's refusal text, which the follower matches in the switch log.
BACKUP_REFUSAL="the backup of this home is running"

# backup_alive HOME: a `restic ... backup HOME` process is alive, as rust/crates/features/cron/src/backup.rs starts it.
backup_alive() {
  local home pid i
  local -a argv
  home="$(readlink -f "$1")"
  for pid in $(pgrep -f '(^|/)restic .*backup '); do
    mapfile -d '' -t argv 2> /dev/null < "/proc/$pid/cmdline" || continue
    [[ "${argv[0]-}" =~ (^|/)restic$ ]] || continue
    for ((i = 1; i + 1 < ${#argv[@]}; i++)); do
      [ "${argv[i]}" != backup ] || [ "$(readlink -f "${argv[i + 1]}")" != "$home" ] || return 0
    done
  done
  return 1
}
