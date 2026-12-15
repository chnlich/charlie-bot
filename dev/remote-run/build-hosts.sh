#!/usr/bin/env bash
# The build host list: the check of each listed host, the choice of the host a run uses by its free space, and the report
# of the hosts that were skipped.
#
# Sourced by run.sh and setup.sh after common.sh. REMOTE_RUN_HOSTS holds remote_run.hosts in the order a run tries them,
# set by remote_run_read_config. A host whose check shows a Tailscale login link is skipped at once: ssh-guard stops
# ssh at the link, so the run never waits on the approval. Any other failed check skips the host too. A run stops only
# when no listed host remains.

# ENABLE_BUILD_HOST_FAILOVER: 1 (or true, the default) lets a run move on to the next listed host. 0 (or false) limits
# every run to the first listed host, which a bench that holds that host's bench lock needs. The switch is read once by
# run.sh; REMOTE_RUN_FAILOVER holds 1 or 0 after remote_run_read_failover.
REMOTE_RUN_FAILOVER=1
# The hosts a run skipped, as "host<TAB>status" lines, and the highest status among them: 86 when any asked for a login.
REMOTE_RUN_SKIPPED=()
REMOTE_RUN_SKIP_STATUS=0
# The hosts a run or a sweep may use, set by remote_run_candidate_hosts.
REMOTE_RUN_CANDIDATES=()
# What the probe of the host being chosen reported: 1 when the run's tree exists under the remote base, 0 when not, and the
# free KiB of the filesystem that holds the base. Set by remote_run_parse_probe.
REMOTE_RUN_PROBE_TREE=''
REMOTE_RUN_PROBE_FREE_KIB=''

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
# and returns 0. Otherwise returns the check's status: 86 for a Tailscale login link, and any other status for a failure,
# including the time limit.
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

# The plain connectivity check of REMOTE_RUN_HOST, which sweeps and setup use. Returns as remote_run_check_host_run does.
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

# Records a skipped host and names it with its reason. The reason tells the agent which step of the approval is pending.
remote_run_skip_host() {
  local host=$1 status=$2 reason
  if (( status == REMOTE_RUN_TAILSCALE_STATUS )); then
    reason='its Tailscale SSH approval is required (the link is above)'
    REMOTE_RUN_SKIP_STATUS=$REMOTE_RUN_TAILSCALE_STATUS
  else
    reason="its connectivity check failed (exit $status)"
    if (( REMOTE_RUN_SKIP_STATUS == 0 )); then
      REMOTE_RUN_SKIP_STATUS=87
    fi
  fi
  REMOTE_RUN_SKIPPED+=("$host"$'\t'"$reason")
  printf 'remote-run: skipped build host %s: %s\n' "$host" "$reason" >&2
}

# The skipped hosts as one line, each with its reason: "<alias>: its Tailscale ...; <alias>: its connectivity check ...".
remote_run_skipped_summary() {
  local entry summary=''
  for entry in "${REMOTE_RUN_SKIPPED[@]}"; do
    summary+="${summary:+; }${entry%%$'\t'*}: ${entry#*$'\t'}"
  done
  printf '%s' "$summary"
}

# Prints the stop text for the skipped hosts, with the /host-auth page when a host asked for a login. Used when no listed
# host answered, or a sweep skipped a host.
remote_run_report_skipped() {
  local reason=$1
  remote_run_stop_text "$reason: $(remote_run_skipped_summary)."
  if (( REMOTE_RUN_SKIP_STATUS == REMOTE_RUN_TAILSCALE_STATUS )); then
    remote_run_host_auth_text
  fi
}

# The hosts a run or a sweep may use, in order, into REMOTE_RUN_CANDIDATES: every listed host, or the first one alone with
# failover off, so a pinned bench run does not sweep or check the other hosts either.
remote_run_candidate_hosts() {
  if (( REMOTE_RUN_FAILOVER )); then
    REMOTE_RUN_CANDIDATES=("${REMOTE_RUN_HOSTS[@]}")
  else
    REMOTE_RUN_CANDIDATES=("${REMOTE_RUN_HOSTS[0]}")
  fi
}

# The probe's remote command: prints "remote-run-probe <1 or 0> <free KiB>". The first value says whether the run's tree
# exists under the remote base; the second is the free space of the filesystem that holds the base. A new host may not
# have the base yet, so the free space is measured at its nearest existing directory. The base and the tree name were
# checked before this call, and they are embedded as they are.
remote_run_probe_command() {
  local base=$REMOTE_RUN_REMOTE_BASE tree=$REMOTE_RUN_TREE_NAME
  cat <<EOF
d=\$HOME/$base; t=0; [ -d "\$d/trees/$tree" ] && t=1; while [ ! -d "\$d" ]; do d=\$(dirname "\$d"); done; echo "remote-run-probe \$t \$(df -Pk "\$d" | awk 'NR==2 {print \$4}')"
EOF
}

# Reads the probe's answer from its output: the last line must be "remote-run-probe <0|1> <KiB>". Any other output names a
# host that cannot be measured, and the run stops on it rather than choosing it blind.
remote_run_parse_probe() {
  local host=$1 output=$2 last
  last=$(printf '%s\n' "$output" | tail -n 1)
  if [[ ! "$last" =~ ^remote-run-probe\ ([01])\ ([0-9]+)$ ]]; then
    remote_run_fail "cannot read the probe of build host $host: $output"
  fi
  REMOTE_RUN_PROBE_TREE=${BASH_REMATCH[1]}
  REMOTE_RUN_PROBE_FREE_KIB=${BASH_REMATCH[2]}
}

# Chooses the build host for a run into REMOTE_RUN_HOST and names it with its free space in GiB. Every listed host is
# checked in order. With remote_run.min_free_gib at 0 the check is the plain connectivity check, and the first host that
# answers is used. Otherwise the check is the probe, and the choice among the hosts that answer is:
#   1. the first host where this run's tree already exists, whatever its free space;
#   2. else the first host with at least the floor free, which takes the new tree;
#   3. else the first host that answers, as it did before the floor existed.
# A host below the floor that is not chosen is named as skipped with its free space. When no host answers, the run stops
# with 86 when a host asked for a login and 87 otherwise, and names each host and its failure.
remote_run_select_host() {
  local host status output command index chosen=-1 none_above_floor=0 floor=$REMOTE_RUN_MIN_FREE_GIB
  local -a answered=() tree_here=() free_gib=()
  REMOTE_RUN_SKIPPED=()
  REMOTE_RUN_SKIP_STATUS=0
  remote_run_candidate_hosts
  if (( floor == 0 )); then
    command=true
  else
    command=$(remote_run_probe_command)
  fi
  for host in "${REMOTE_RUN_CANDIDATES[@]}"; do
    REMOTE_RUN_HOST=$host
    if output=$(remote_run_check_host_run "$command"); then
      answered+=("$host")
      if (( floor == 0 )); then
        break
      fi
      remote_run_parse_probe "$host" "$output"
      tree_here+=("$REMOTE_RUN_PROBE_TREE")
      free_gib+=("$(( REMOTE_RUN_PROBE_FREE_KIB / 1048576 ))")
    else
      status=$?
      remote_run_skip_host "$host" "$status"
    fi
  done
  if (( ${#answered[@]} == 0 )); then
    if (( REMOTE_RUN_FAILOVER )); then
      remote_run_report_skipped 'no listed build host answered'
    else
      remote_run_report_skipped 'the first listed build host did not answer, and ENABLE_BUILD_HOST_FAILOVER=0 keeps the run on it'
    fi
    exit "$REMOTE_RUN_SKIP_STATUS"
  fi
  if (( floor == 0 )); then
    REMOTE_RUN_HOST=${answered[0]}
    printf 'remote-run: using build host %s\n' "$REMOTE_RUN_HOST" >&2
    return 0
  fi
  for index in "${!answered[@]}"; do
    if (( tree_here[index] )); then
      chosen=$index
      break
    fi
  done
  if (( chosen < 0 )); then
    for index in "${!answered[@]}"; do
      if (( free_gib[index] >= floor )); then
        chosen=$index
        break
      fi
    done
  fi
  if (( chosen < 0 )); then
    chosen=0
    none_above_floor=1
  fi
  for index in "${!answered[@]}"; do
    if (( index != chosen && free_gib[index] < floor )); then
      printf 'remote-run: skipped build host %s: free %s GiB < floor %s GiB\n' \
        "${answered[index]}" "${free_gib[index]}" "$floor" >&2
    fi
  done
  if (( none_above_floor )); then
    printf 'remote-run: no checked build host has %s GiB free; using build host %s (first answering, free %s GiB)\n' \
      "$floor" "${answered[chosen]}" "${free_gib[chosen]}" >&2
  elif (( tree_here[chosen] )); then
    printf 'remote-run: using build host %s (its tree exists; free %s GiB, floor %s GiB)\n' \
      "${answered[chosen]}" "${free_gib[chosen]}" "$floor" >&2
  else
    printf 'remote-run: using build host %s (free %s GiB, floor %s GiB)\n' \
      "${answered[chosen]}" "${free_gib[chosen]}" "$floor" >&2
  fi
  REMOTE_RUN_HOST=${answered[chosen]}
  return 0
}

# Ends a sweep run: exits 0 when every listed host was swept, and otherwise prints the skipped hosts and exits with their
# status, so a host that did not answer leaves the run failed and named.
remote_run_exit_after_sweep() {
  if (( ${#REMOTE_RUN_SKIPPED[@]} == 0 )); then
    exit 0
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
