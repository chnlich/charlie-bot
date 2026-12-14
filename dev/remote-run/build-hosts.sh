#!/usr/bin/env bash
# The build host list: the connectivity check of each listed host, the choice of the host a run uses, and the report of
# the hosts that were skipped.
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

# One connectivity check of REMOTE_RUN_HOST. Returns 0 when the host answers; otherwise the check's status: 86 for a
# Tailscale login link, and any other status for a failure, including the time limit.
remote_run_check_host() {
  local stderr_file status
  stderr_file=$(mktemp "${TMPDIR:-/tmp}/remote-run-connect.XXXXXX")
  if timeout -k 5 "$REMOTE_RUN_CONNECT_TIMEOUT" \
    "$REMOTE_RUN_SCRIPT_DIR/ssh-guard.pl" --server-alive 3 "$REMOTE_RUN_HOST" true \
    2>"$stderr_file" >/dev/null; then
    status=0
  else
    status=$?
  fi
  if (( status == 0 )); then
    rm -f -- "$stderr_file"
    return 0
  fi
  cat -- "$stderr_file" >&2
  rm -f -- "$stderr_file"
  return "$status"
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

# Chooses the build host for a command: the first listed host whose check answers becomes REMOTE_RUN_HOST, and the run
# names it. With failover off, only the first listed host is checked. When no host answers, the run stops with 86 when a
# host asked for a login and 87 otherwise, and names each host and its failure.
remote_run_select_host() {
  local host status
  REMOTE_RUN_SKIPPED=()
  REMOTE_RUN_SKIP_STATUS=0
  remote_run_candidate_hosts
  for host in "${REMOTE_RUN_CANDIDATES[@]}"; do
    REMOTE_RUN_HOST=$host
    if remote_run_check_host; then
      printf 'remote-run: using build host %s\n' "$host" >&2
      return 0
    else
      status=$?
    fi
    remote_run_skip_host "$host" "$status"
  done
  if (( REMOTE_RUN_FAILOVER )); then
    remote_run_report_skipped 'no listed build host answered'
  else
    remote_run_report_skipped 'the first listed build host did not answer, and ENABLE_BUILD_HOST_FAILOVER=0 keeps the run on it'
  fi
  exit "$REMOTE_RUN_SKIP_STATUS"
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
