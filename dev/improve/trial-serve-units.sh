# The serve units of the improve trials. scripts/release/trial.sh starts its server in a systemd scope named
# charliebot-release-trial-serve-<UTC stamp>-<trial pid>, and its own cleanup stops that scope. A trial that a SIGKILL
# ended never runs the cleanup, so the round or the side that ended the trial stops the unit here, by the trial's pid.
# The file defines a function only. Its callers source it.

# stop_trial_serve_units <trial pid>...: stop each serve unit of this user whose name ends in one of the pids. A unit
# that stays loaded is printed on stderr with its reason, and the function returns 1. With no pid it lists nothing.
stop_trial_serve_units() {
  local -A wanted=()
  local pid name unit listing reason status=0
  (( $# > 0 )) || return 0
  for pid in "$@"; do
    wanted[$pid]=1
  done
  if ! listing=$(systemctl --user list-units --all --plain --no-legend --full 'charliebot-release-trial-serve-*'); then
    printf 'cannot list the trial serve units of this user\n' >&2
    return 1
  fi
  while read -r unit _; do
    name=${unit%.scope}
    [[ $name == charliebot-release-trial-serve-* ]] || continue
    pid=${name##*-}
    [[ -n ${wanted[$pid]-} ]] || continue
    if ! reason=$(systemctl --user stop "$unit" 2>&1); then
      printf 'cannot stop the trial serve unit %s: %s\n' "$unit" "${reason//$'\n'/ }" >&2
      status=1
    fi
  done <<<"$listing"
  return "$status"
}
