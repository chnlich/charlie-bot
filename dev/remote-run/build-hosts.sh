#!/usr/bin/env bash
# The build host list: the check of each listed host, the choice of the host a run uses by its tree, its memory and its
# room, and the report of the hosts that were skipped.
#
# Sourced by run.sh and setup.sh after common.sh and build-dirs.sh. REMOTE_RUN_HOSTS holds remote_run.hosts in the order
# a run tries them, set by remote_run_read_config. A host whose check shows a Tailscale login link is skipped at once:
# ssh-guard stops ssh at the link, so the run never waits on the approval. Any other failed check skips the host too. A
# run stops only when no listed host remains.
#
# A command that needs room also needs REMOTE_RUN_MIN_AVAILABLE_MIB of MemAvailable on its host. A host below it is
# passed over, with no build directory removed there, for a host that has both the memory and the disk floor. Memory
# only chooses between hosts: when none has both, the disk rule alone chooses, and memory never stops a run. A pinned or
# bench run stays on its host and reports low memory there.
#
# A run that needs the user service manager takes only a host that does not put its runs in a PID namespace: there the
# user manager gives no scope. The host's remote-exec.pl answers which protection its runs take; no other run asks.

# ENABLE_BUILD_HOST_FAILOVER: 1 (or true, the default) lets a run move on to the next listed host. 0 (or false) limits
# every run to REMOTE_RUN_FIRST_HOST, which a bench that holds that host's bench lock needs. The switch is read once by
# run.sh; REMOTE_RUN_FAILOVER holds 1 or 0 after remote_run_read_failover.
REMOTE_RUN_FAILOVER=1
# The MemAvailable in MiB that a command which needs room wants on its build host.
REMOTE_RUN_MIN_AVAILABLE_MIB=25000
# 1 when a module check (module-checks.sh) reports that the run holds the bench lock of REMOTE_RUN_FIRST_HOST. Such a run
# never moves, so a refused one names no other host.
REMOTE_RUN_BENCH_LOCK=0
# 1 when a module check reports that the command needs a scope from the user service manager.
REMOTE_RUN_NEEDS_USER_MANAGER=0
# The hosts a run skipped, as "host<TAB>reason" lines, and the status the run stops with: 86 when any asked for a login.
REMOTE_RUN_SKIPPED=()
REMOTE_RUN_SKIP_STATUS=0
# The hosts a run or a sweep may use, set by remote_run_candidate_hosts.
REMOTE_RUN_CANDIDATES=()
# What the probe of the host being chosen reported: the epoch of the run's tree's last use, 0 when it has none. Set by
# remote_run_parse_probe.
REMOTE_RUN_PROBE_LAST_USE=''
# The host's MemAvailable in MiB from the same probe, empty when the host's answer has no readable value.
REMOTE_RUN_PROBE_AVAILABLE_MIB=''
# The host's free build slots from the same probe, empty when the host's answer has no readable value.
REMOTE_RUN_PROBE_FREE_SLOTS=''

remote_run_read_failover() {
  local value=${ENABLE_BUILD_HOST_FAILOVER-1}
  case "$value" in
    1|true) REMOTE_RUN_FAILOVER=1 ;;
    0|false) REMOTE_RUN_FAILOVER=0 ;;
    *)
      printf 'remote-run: ENABLE_BUILD_HOST_FAILOVER must be 1, true, 0 or false: %q\n' "$value" >&2
      exit 2
      ;;
  esac
}

# One check of REMOTE_RUN_HOST that runs the remote command $1 there. When the host answers, prints the command's output
# and returns 0. Otherwise returns the check's status: 86 for a Tailscale login link, and any other status for a
# failure, including the time limit.
remote_run_check_host_run() {
  local command=$1 stderr_file output status
  stderr_file=$(mktemp "${TMPDIR:-/tmp}/remote-run-connect.XXXXXX")
  if output=$(timeout -k 5 "$REMOTE_RUN_CONNECT_TIMEOUT" \
    "$REMOTE_RUN_SCRIPT_DIR/ssh-guard.pl" --server-alive 3 "$REMOTE_RUN_HOST" "$command" \
    2>"$stderr_file" </dev/null); then
    status=0
  else
    status=$?
  fi
  if (( status == 0 )); then
    rm -f -- "$stderr_file"
    printf '%s\n' "$output"
    return 0
  fi
  cat -- "$stderr_file" >&2
  rm -f -- "$stderr_file"
  return "$status"
}

# The plain connectivity check of REMOTE_RUN_HOST, which sweeps and setup use. Returns as remote_run_check_host_run
# does.
remote_run_check_host() {
  remote_run_check_host_run true >/dev/null
}

# Whether the argument names a host of remote_run.hosts.
remote_run_is_listed_host() {
  local listed
  for listed in "${REMOTE_RUN_HOSTS[@]}"; do
    [[ "$listed" == "$1" ]] && return 0
  done
  return 1
}

# Records a skipped host with its reason, prints it, and sets the status the run stops with: a login stops with 86, and
# any other skip with the given status unless a login already set 86.
remote_run_record_skip() {
  local host=$1 reason=$2 stop=$3
  REMOTE_RUN_SKIPPED+=("$host"$'\t'"$reason")
  printf 'remote-run: skipped build host %s: %s\n' "$host" "$reason" >&2
  if (( stop == REMOTE_RUN_TAILSCALE_STATUS || REMOTE_RUN_SKIP_STATUS == 0 )); then
    REMOTE_RUN_SKIP_STATUS=$stop
  fi
}

# Skips a host whose connectivity check failed with the check's status.
remote_run_skip_host() {
  local host=$1 status=$2 reason stop=87
  if (( status == REMOTE_RUN_TAILSCALE_STATUS )); then
    reason=$REMOTE_RUN_TAILSCALE_REASON
    stop=$REMOTE_RUN_TAILSCALE_STATUS
  else
    reason="its connectivity check failed (exit $status)"
  fi
  remote_run_record_skip "$host" "$reason" "$stop"
}

# The skipped hosts as one line, each with its reason: "<alias>: its Tailscale ...; <alias>: its connectivity check
# ...".
remote_run_skipped_summary() {
  local entry summary=''
  for entry in "${REMOTE_RUN_SKIPPED[@]}"; do
    summary+="${summary:+; }${entry%%$'\t'*}: ${entry#*$'\t'}"
  done
  printf '%s' "$summary"
}

# Prints the stop text for the skipped hosts, with the /host-auth page when a host asked for a login. Used when no
# listed host answered, when no host has room, or when a sweep skipped a host.
remote_run_report_skipped() {
  local reason=$1
  remote_run_stop_text "$reason: $(remote_run_skipped_summary)."
  if (( REMOTE_RUN_SKIP_STATUS == REMOTE_RUN_TAILSCALE_STATUS )); then
    remote_run_host_auth_text
  fi
}

# Ends a run that no listed host can take, with the reason $1, whether it needs room ($2, 1 or 0) and the executable file
# it needs ($3, empty for none). With failover on, the stop names every skipped host. A pinned run (failover off) never
# moves to another host itself: moving one run of a base/head pair would split the pair. So each other listed host is
# checked the way a run checks it, read-only, and each that can take the run is named with the variable that pins to it;
# the run then exits 87 without the end-the-run text. A login on the pinned host ends the run with 86 and no other host
# is checked. A bench run (REMOTE_RUN_BENCH_LOCK) is pinned to REMOTE_RUN_FIRST_HOST by its bench lock, so it names no
# other host and no other host is checked for it: its stop names the skipped hosts, as a run with failover on does.
remote_run_refuse() {
  local reason=$1 needs_room=$2 executable=$3 host status detail named=0 floor=$REMOTE_RUN_MIN_FREE_GIB
  if (( REMOTE_RUN_FAILOVER || REMOTE_RUN_BENCH_LOCK || REMOTE_RUN_SKIP_STATUS == REMOTE_RUN_TAILSCALE_STATUS )); then
    remote_run_report_skipped "$reason"
    exit "$REMOTE_RUN_SKIP_STATUS"
  fi
  for host in "${REMOTE_RUN_HOSTS[@]}"; do
    if [[ "$host" == "$REMOTE_RUN_FIRST_HOST" ]]; then
      continue
    fi
    REMOTE_RUN_HOST=$host
    status=0
    remote_run_check_host || status=$?
    if (( status != 0 )); then
      remote_run_skip_host "$host" "$status"
      continue
    fi
    if [[ -n "$executable" ]] && ! remote_run_executable_step "$executable"; then
      continue
    fi
    if (( REMOTE_RUN_NEEDS_USER_MANAGER )) && ! remote_run_user_manager_step; then
      continue
    fi
    detail=''
    if (( needs_room && floor > 0 )); then
      if ! remote_run_room_step "$host" "$floor"; then
        continue
      fi
      detail=" (free $(( REMOTE_RUN_ROOM_FREE_KIB / 1048576 )) GiB, floor $floor GiB)"
    fi
    printf 'remote-run: rerun on build host %s: set REMOTE_RUN_BUILD_HOST=%s and ENABLE_BUILD_HOST_FAILOVER=0%s. For a base/head timing pair, run base and head both with these values, so the pair stays on one host.\n' \
      "$host" "$host" "$detail" >&2
    named=1
  done
  if (( named )); then
    exit 87
  fi
  remote_run_report_skipped "$reason"
  exit "$REMOTE_RUN_SKIP_STATUS"
}

# The hosts a run or a sweep may use, in order, into REMOTE_RUN_CANDIDATES: every listed host, or
# REMOTE_RUN_FIRST_HOST alone with failover off, so a pinned bench run does not sweep or check the other hosts either.
remote_run_candidate_hosts() {
  if (( REMOTE_RUN_FAILOVER )); then
    REMOTE_RUN_CANDIDATES=("${REMOTE_RUN_HOSTS[@]}")
  else
    REMOTE_RUN_CANDIDATES=("$REMOTE_RUN_FIRST_HOST")
  fi
}

# The probe's remote command: prints "remote-run-probe <last use> <available MiB> <free slots>". The last use is the epoch
# that the run's tree last recorded, 0 when it has none. The available MiB is MemAvailable of /proc/meminfo, "-" when it
# cannot be read. The free slots are remote_run_slot_probe_command's (build-slots.sh). The base and the tree name were
# checked before this call, and they are embedded as they are.
remote_run_probe_command() {
  local base=$REMOTE_RUN_REMOTE_BASE tree=$REMOTE_RUN_TREE_NAME
  cat <<EOF
u=0; [ -f "\$HOME/$base/tree-last-use/$tree" ] && u=\$(cat "\$HOME/$base/tree-last-use/$tree"); \
m=\$(awk '\$1 == "MemAvailable:" && \$2 ~ /^[0-9]+\$/ { printf "%d", \$2 / 1024 }' /proc/meminfo); \
$(remote_run_slot_probe_command); \
echo "remote-run-probe \$u \${m:--} \$s"
EOF
}

# Reads the probe's answer from its output: the last line must be "remote-run-probe <epoch> <MiB or -> <slots or ->".
# Any other output names a host that cannot be measured, and the run stops on it rather than choosing it blind.
remote_run_parse_probe() {
  local host=$1 output=$2 last
  last=$(printf '%s\n' "$output" | tail -n 1)
  if [[ ! "$last" =~ ^remote-run-probe\ ([0-9]+)\ ([0-9]+|-)\ ([0-9]+|-)$ ]]; then
    remote_run_fail "cannot read the probe of build host $host: $output"
  fi
  REMOTE_RUN_PROBE_LAST_USE=${BASH_REMATCH[1]}
  REMOTE_RUN_PROBE_AVAILABLE_MIB=${BASH_REMATCH[2]#-}
  REMOTE_RUN_PROBE_FREE_SLOTS=${BASH_REMATCH[3]#-}
}

# Whether $1 MiB available (empty for unknown) is below the memory floor.
remote_run_is_short_of_memory() {
  [[ -n "$1" ]] && (( $1 < REMOTE_RUN_MIN_AVAILABLE_MIB ))
}

# Reports the memory of host $1, with $2 MiB available, that a run which needs room is about to try. Returns 0 when the
# run passes the host over for now. A host with unknown memory is not passed over, and a pinned or bench run stays.
remote_run_pass_over_for_memory() {
  local host=$1 available=$2
  if [[ -z "$available" ]]; then
    printf 'remote-run: cannot read MemAvailable of build host %s; it is not passed over\n' "$host" >&2
    return 1
  fi
  remote_run_is_short_of_memory "$available" || return 1
  if (( ! REMOTE_RUN_FAILOVER || REMOTE_RUN_BENCH_LOCK )); then
    printf 'remote-run: build host %s is low on memory (MemAvailable %s MiB, floor %s MiB); the run stays on it\n' \
      "$host" "$available" "$REMOTE_RUN_MIN_AVAILABLE_MIB" >&2
    return 1
  fi
  printf 'remote-run: passed over build host %s: MemAvailable %s MiB < floor %s MiB\n' \
    "$host" "$available" "$REMOTE_RUN_MIN_AVAILABLE_MIB" >&2
}

# Takes host $1 for a run that needs room when it has the disk floor $2 GiB, into REMOTE_RUN_HOST. With the floor at 0
# no disk is measured and the host is taken. Returns 1 when the host is skipped (remote_run_room_step).
remote_run_take_host() {
  local host=$1 floor=$2
  if (( floor == 0 )); then
    REMOTE_RUN_HOST=$host
    printf 'remote-run: using build host %s\n' "$host" >&2
    return 0
  fi
  remote_run_room_step "$host" "$floor" || return 1
  REMOTE_RUN_HOST=$host
  printf 'remote-run: using build host %s (free %s GiB, floor %s GiB)\n' \
    "$host" "$(( REMOTE_RUN_ROOM_FREE_KIB / 1048576 ))" "$floor" >&2
}

# Takes the first of the hosts in the arguments after the floor $1 that has the disk floor: the hosts that were passed
# over for memory, tried once no other host took the run. Returns 1 when none takes it, or when there is none.
remote_run_take_passed_over() {
  local floor=$1 host
  shift
  (( $# )) || return 1
  printf 'remote-run: no build host has both the memory and the disk floor; the disk rule alone chooses\n' >&2
  for host in "$@"; do
    if remote_run_take_host "$host" "$floor"; then
      return 0
    fi
  done
  return 1
}

# Prints the one line of a run that leaves hosts whose build slots are all held: $1 is the host it takes, and the other
# arguments are those hosts. Prints nothing without them.
remote_run_report_slot_move() {
  local taken=$1
  shift
  (( $# )) || return 0
  local IFS=,
  printf 'remote-run: moved this run to build host %s: no free build slot on %s\n' "$taken" "$*" >&2
}

# Whether a command needs room on its build host: a cargo command does, because its build writes the target directories.
remote_run_command_needs_room() {
  local word
  for word in "$@"; do
    if [[ $word == *cargo* ]]; then
      return 0
    fi
  done
  return 1
}

# The make-room mode of a host: the first listed host removes build directories to make room, and the other hosts only
# report their free space.
remote_run_room_mode() {
  if [[ "$1" == "$REMOTE_RUN_FIRST_HOST" ]]; then
    printf 'delete'
  else
    printf 'read-only'
  fi
}

# Asks host $1 to make room for the floor $2 GiB, in its mode, for this run's tree. Returns 0 when the host has the
# floor. Otherwise records the host as skipped with its reason and returns 1: a Tailscale login link with its own stop
# status, any other shortfall with 87.
remote_run_room_step() {
  local host=$1 floor=$2 mode status=0
  mode=$(remote_run_room_mode "$host")
  remote_run_make_room "$host" "$mode" "$floor" "$REMOTE_RUN_TREE_NAME" "$REMOTE_RUN_COMMAND_ROOM_BUDGET_SECS" \
    unbounded || status=$?
  if (( status == 0 )); then
    return 0
  fi
  if (( status == REMOTE_RUN_TAILSCALE_STATUS )); then
    remote_run_skip_host "$host" "$status"
  else
    remote_run_record_skip "$host" "$(remote_run_room_reason "$mode" "$floor")" 87
  fi
  return 1
}

# Checks that REMOTE_RUN_HOST has the executable file $1, a path that the host's shell expands. Returns 0 when it has it.
# Otherwise records the host as skipped with the file named and returns 1: a Tailscale login link with its own stop
# status, a missing file with 87, and any other failed check with 87 and its status.
remote_run_executable_step() {
  local path=$1 status=0
  remote_run_check_host_run "test -x $path" >/dev/null || status=$?
  if (( status == 0 )); then
    return 0
  fi
  if (( status == REMOTE_RUN_TAILSCALE_STATUS )); then
    remote_run_skip_host "$REMOTE_RUN_HOST" "$status"
  elif (( status == 1 )); then
    remote_run_record_skip "$REMOTE_RUN_HOST" "no executable $path" 87
  else
    remote_run_record_skip "$REMOTE_RUN_HOST" "its check of $path failed (exit $status)" 87
  fi
  return 1
}

# Checks that runs on REMOTE_RUN_HOST can get a scope from the user service manager: syncs this checkout's
# remote-exec.pl there and asks which protection a run takes. Returns 0 unless that is the PID namespace. Otherwise, and
# when the host cannot be asked, records the host as skipped with the reason and returns 1: a Tailscale login link with
# its own stop status, anything else with 87.
remote_run_user_manager_step() {
  local status=0
  REMOTE_RUN_OUTPUT=''
  remote_run_refresh_remote_exec && remote_run_capture "$(remote_run_protection_form_command)" || status=$?
  if (( status == REMOTE_RUN_TAILSCALE_STATUS )); then
    remote_run_skip_host "$REMOTE_RUN_HOST" "$status"
  elif (( status != 0 )); then
    remote_run_record_skip "$REMOTE_RUN_HOST" "its check of the run protection failed (exit $status)" 87
  else
    case "$REMOTE_RUN_OUTPUT" in
      signal-scope|unprotected) return 0 ;;
      pid-namespace)
        remote_run_record_skip "$REMOTE_RUN_HOST" \
          'its runs use a PID namespace where the user service manager gives no scope' 87
        ;;
      *) remote_run_fail "cannot read the run protection of build host $REMOTE_RUN_HOST: $REMOTE_RUN_OUTPUT" ;;
    esac
  fi
  return 1
}

# Chooses the build host for a run into REMOTE_RUN_HOST, for the command in the arguments. A run that needs the user
# service manager counts a host that fails remote_run_user_manager_step as skipped, before every rule below. With remote_run.min_free_gib
# at 0 no disk is measured: a command without cargo takes the first host that answers the connectivity check, and a
# command with cargo takes the first that has the memory, else the first that answered. Otherwise every listed host
# answers the probe. A command without cargo needs no room, so no host gets a room check for it: it goes to the host
# where its tree was used last, else to the first listed host that answered. Any other run needs room: the answering
# hosts are tried in order, the host where its tree was used last first, else the first listed host. The first listed
# host removes build directories to make room; the other hosts only report their free space. The first host with the
# floor free takes the run. A host short of memory is tried only after every other (see the top of this file). When no
# host answers, or none has the room, the run stops with 86 when a host asked for a login and 87 otherwise; a pinned
# run's 87 names each other listed host that can take it, and a bench run's names none (remote_run_refuse).
# A command that takes a build slot tries the hosts with a free slot, or an unknown count, before the hosts whose slots
# are all held, each group in the order above; one line names the move. A pinned run, a bench run and a run that needs the
# user service manager keep the order above.
remote_run_select_host() {
  local host status output command index primary reason best=-1 best_use=0 floor=$REMOTE_RUN_MIN_FREE_GIB needs_room=0 reached=0
  local may_move=0
  local -a answered=() last_uses=() available=() free_slots=() order=() passed_over=() with_slot=() full=() left=()
  REMOTE_RUN_SKIPPED=()
  REMOTE_RUN_SKIP_STATUS=0
  if remote_run_command_needs_room "$@"; then
    needs_room=1
  fi
  if (( REMOTE_RUN_FAILOVER && ! REMOTE_RUN_BENCH_LOCK && ! REMOTE_RUN_NEEDS_USER_MANAGER )) \
    && remote_run_command_takes_slot "$@"; then
    may_move=1
  fi
  remote_run_candidate_hosts
  if (( floor == 0 && needs_room == 0 && may_move == 0 )); then
    command=true
  else
    command=$(remote_run_probe_command)
  fi
  for host in "${REMOTE_RUN_CANDIDATES[@]}"; do
    REMOTE_RUN_HOST=$host
    if output=$(remote_run_check_host_run "$command"); then
      reached=1
      if (( REMOTE_RUN_NEEDS_USER_MANAGER )) && ! remote_run_user_manager_step; then
        continue
      fi
      answered+=("$host")
      if (( floor == 0 && needs_room == 0 && may_move == 0 )); then
        break
      fi
      remote_run_parse_probe "$host" "$output"
      last_uses+=("$REMOTE_RUN_PROBE_LAST_USE")
      available+=("$REMOTE_RUN_PROBE_AVAILABLE_MIB")
      free_slots+=("$REMOTE_RUN_PROBE_FREE_SLOTS")
      # With no disk floor the listed order alone ranks the hosts, so the first one with the memory ends the checks,
      # unless the run would leave it for its held slots.
      if (( floor == 0 )) && ! remote_run_is_short_of_memory "$REMOTE_RUN_PROBE_AVAILABLE_MIB" \
        && ! { (( may_move )) && [[ "$REMOTE_RUN_PROBE_FREE_SLOTS" == 0 ]]; }; then
        break
      fi
    else
      status=$?
      remote_run_skip_host "$host" "$status"
    fi
  done
  if (( ${#answered[@]} == 0 )); then
    if (( reached && REMOTE_RUN_FAILOVER )); then
      reason='no listed build host can take this run'
    elif (( reached )); then
      reason='the build host cannot take this run, and ENABLE_BUILD_HOST_FAILOVER=0 keeps the run on it'
    elif (( REMOTE_RUN_FAILOVER )); then
      reason='no listed build host answered'
    else
      reason='the build host did not answer, and ENABLE_BUILD_HOST_FAILOVER=0 keeps the run on it'
    fi
    remote_run_refuse "$reason" "$needs_room" ''
  fi
  if (( floor == 0 && needs_room == 0 && may_move == 0 )); then
    REMOTE_RUN_HOST=${answered[0]}
    printf 'remote-run: using build host %s\n' "$REMOTE_RUN_HOST" >&2
    return 0
  fi
  for index in "${!answered[@]}"; do
    if (( floor > 0 && last_uses[index] > best_use )); then
      best_use=${last_uses[index]}
      best=$index
    fi
  done
  primary=$(( best < 0 ? 0 : best ))
  order=("$primary")
  for index in "${!answered[@]}"; do
    if (( index != primary )); then
      order+=("$index")
    fi
  done
  if (( may_move )); then
    # left holds the full hosts ahead of the first host with a free slot: the ones a run that takes that host leaves.
    for index in "${order[@]}"; do
      if [[ "${free_slots[index]}" != 0 ]]; then
        with_slot+=("$index")
        continue
      fi
      full+=("$index")
      if (( ${#with_slot[@]} == 0 )); then
        left+=("${answered[index]}")
      fi
    done
    if (( ${#with_slot[@]} )); then
      order=("${with_slot[@]}" "${full[@]}")
    else
      left=()
    fi
  fi
  if (( needs_room == 0 )); then
    REMOTE_RUN_HOST=${answered[order[0]]}
    if (( order[0] != primary )); then
      reason='it has a free build slot'
    elif (( best >= 0 )); then
      reason='its tree was used last'
    else
      reason='no host has used its tree'
    fi
    remote_run_report_slot_move "$REMOTE_RUN_HOST" "${left[@]}"
    printf 'remote-run: using build host %s (%s; no room check ran for this command)\n' \
      "$REMOTE_RUN_HOST" "$reason" >&2
    return 0
  fi
  for index in "${order[@]}"; do
    host=${answered[index]}
    if remote_run_pass_over_for_memory "$host" "${available[index]}"; then
      passed_over+=("$host")
    elif remote_run_take_host "$host" "$floor"; then
      # A full host taken after every host with a free slot failed is no move.
      if [[ "${free_slots[index]}" != 0 ]]; then
        remote_run_report_slot_move "$host" "${left[@]}"
      fi
      return 0
    fi
  done
  if remote_run_take_passed_over "$floor" "${passed_over[@]}"; then
    return 0
  fi
  reason='no listed build host can take this build'
  if (( REMOTE_RUN_BENCH_LOCK && REMOTE_RUN_SKIP_STATUS != REMOTE_RUN_TAILSCALE_STATUS )); then
    reason="the bench host $REMOTE_RUN_FIRST_HOST is below its free-space floor, and the bench must run on that host"
  fi
  remote_run_refuse "$reason" "$needs_room" ''
}

# Chooses the build host that a gate run pins, for run.sh --pick-host, into REMOTE_RUN_HOST: the first host of
# remote_run.hosts, in the listed order, that answers the connectivity check, has the executable file $1 when one is
# given, and has the floor after its cleaning. Each host gets the executable and room steps of a run, so the rules have
# one owner. The executable step comes before the room step, so no host is cleaned for a run it cannot take. A host short
# of memory is tried only after every other, as in a run. Unlike a run, the pick does not prefer the host where a tree
# was used last: the listed order is the rule. The candidates follow ENABLE_BUILD_HOST_FAILOVER, as a run's do. A host
# named by REMOTE_RUN_BUILD_HOST wins without a check. With remote_run.min_free_gib at 0 no disk is measured, as for a
# run. When no host qualifies, the stop names each skipped host with its reason, and a pinned pick (failover off) also
# names each other listed host that qualifies, for the rerun (remote_run_refuse).
remote_run_pick_host() {
  local host status output command floor=$REMOTE_RUN_MIN_FREE_GIB executable=${1-} answered_any=0
  local -a passed_over=()
  if [[ -n "${REMOTE_RUN_BUILD_HOST:-}" ]]; then
    REMOTE_RUN_HOST=$REMOTE_RUN_BUILD_HOST
    return 0
  fi
  REMOTE_RUN_SKIPPED=()
  REMOTE_RUN_SKIP_STATUS=0
  remote_run_candidate_hosts
  command=$(remote_run_probe_command)
  for host in "${REMOTE_RUN_CANDIDATES[@]}"; do
    REMOTE_RUN_HOST=$host
    if output=$(remote_run_check_host_run "$command"); then
      :
    else
      status=$?
      remote_run_skip_host "$host" "$status"
      continue
    fi
    answered_any=1
    remote_run_parse_probe "$host" "$output"
    if [[ -n "$executable" ]] && ! remote_run_executable_step "$executable"; then
      continue
    fi
    if remote_run_pass_over_for_memory "$host" "$REMOTE_RUN_PROBE_AVAILABLE_MIB"; then
      passed_over+=("$host")
    elif remote_run_take_host "$host" "$floor"; then
      return 0
    fi
  done
  if remote_run_take_passed_over "$floor" "${passed_over[@]}"; then
    return 0
  fi
  if (( answered_any )); then
    remote_run_refuse 'no listed build host can take this build' 1 "$executable"
  else
    remote_run_refuse 'no listed build host answered' 1 "$executable"
  fi
}

# Ends a sweep run with the sweep's status when every listed host was swept. Otherwise it prints the skipped hosts and
# exits with their status, so a host that did not answer leaves the run failed and named.
remote_run_exit_after_sweep() {
  local sweep_status=$1
  if (( ${#REMOTE_RUN_SKIPPED[@]} == 0 )); then
    exit "$sweep_status"
  fi
  remote_run_report_skipped 'the sweep skipped build hosts'
  exit "$REMOTE_RUN_SKIP_STATUS"
}

# For setup: checks REMOTE_RUN_HOST and stops the run when it does not answer. An explicit host is never skipped.
remote_run_require_host() {
  local status
  if remote_run_check_host; then
    return 0
  else
    status=$?
  fi
  remote_run_skip_host "$REMOTE_RUN_HOST" "$status"
  remote_run_report_skipped 'the build host did not answer'
  exit "$REMOTE_RUN_SKIP_STATUS"
}
