# The serve scope's memory of a trial: the sampler of its memory counters, the memory peak it reports, the
# classification of a server that the scope's OOM killer ended, and the CAUSE lines that state the last sample and the
# killer. A caller sources this file. Its functions read the caller's SERVE_UNIT, SERVE_SAMPLES, SERVE_SAMPLE_SECONDS,
# SERVE_MEMORY_MAX_BYTES, SERVE_SAMPLER_PID, SERVE_SCOPE_STARTED, SERVER_PID, SERVER_CGROUP_DIR, CGROUP_ROOT,
# JOURNAL_ROOT, IN_CALLER_SCOPE and SCOPE_RESULT, and call pid_gone and serve_scope_result from trial.sh. This file
# defines functions only.

# server_memory_cap_killed succeeds when the serve scope ended by its OOM killer: systemd records the scope's Result as
# oom-kill. The scope stays loaded in the failed state until stop_serve_scope resets it, so a caller reads the result
# before the stop. The Result does not say which killer chose the victim, a limit of the scope, a host-wide kill or
# systemd-oomd; memory_cap_failed reads the journal for the killer. In --in-caller-scope mode the caller's scope holds
# the cap, so this reads nothing.
server_memory_cap_killed() {
  (( IN_CALLER_SCOPE == 0 )) || return 1
  serve_scope_result || return 1
  [[ $SCOPE_RESULT == oom-kill ]]
}

# memory_cap_failed: the FAIL and CAUSE lines of a serve whose scope its OOM killer ended. The CAUSE line states what
# the sampler recorded and what the journal records; it does not assume that the scope reached its cap. The kernel
# keeps no peak once a scope ends, so the peak named is the last sampled one.
memory_cap_failed() {
  printf 'FAIL serve MemoryCap: the memory cap of scope %s ended the trial server pid %s by an OOM kill\n' \
    "$SERVE_UNIT.scope" "$SERVER_PID"
  printf 'CAUSE serve: %s; %s\n' "$(oom_sample_text)" "$(oom_killer_text)"
}

# oom_sample_text prints the last sample of the serve scope, or that the sampler recorded none. The peak counts as at
# the cap only when it reaches 95 % of MemoryMax.
oom_sample_text() {
  local sampled_at current peak file anon last at_cap=
  if [[ ! -s $SERVE_SAMPLES ]]; then
    printf 'scope %s has no memory sample, MemoryMax=%s bytes' "$SERVE_UNIT.scope" "$SERVE_MEMORY_MAX_BYTES"
    return
  fi
  last=$(tail -n 1 -- "$SERVE_SAMPLES")
  IFS=$'\t' read -r sampled_at current peak file anon _ <<<"$last"
  if (( peak * 100 >= SERVE_MEMORY_MAX_BYTES * 95 )); then
    at_cap=' (at the cap)'
  fi
  printf 'scope %s last sample %s: memory.current=%s bytes, memory.peak=%s bytes%s, ' \
    "$SERVE_UNIT.scope" "$sampled_at" "$current" "$peak" "$at_cap"
  printf 'file=%s bytes, anon=%s bytes, MemoryMax=%s bytes' "$file" "$anon" "$SERVE_MEMORY_MAX_BYTES"
}

# system_journal_readable succeeds when the trial user can read every file of the system journal under JOURNAL_ROOT, and
# the root holds at least one file. The probe reads each file's mode and ACL, which access(2) grants through the
# user's groups too, so adm and systemd-journal membership count. It does not read journalctl's exit status: a filtered
# query of the system journal exits 0 with no line when the user cannot read the journal.
system_journal_readable() {
  local file found=0
  for file in "$JOURNAL_ROOT"/*/system*.journal*; do
    [[ -f $file ]] || continue
    found=1
    [[ -r $file ]] || return 1
  done
  (( found == 1 ))
}

# first_line_naming TEXT PATTERN...: prints the first line of TEXT that holds one of the PATTERNs as a fixed string.
first_line_naming() {
  local text=$1 pattern
  local -a options=()
  shift
  for pattern in "$@"; do
    options+=(-e "$pattern")
  done
  grep -F -m 1 "${options[@]}" <<<"$text"
}

# oom_killer_text prints the killer that the journals record for the serve scope, from the scope's start, as `killer: `
# and the line verbatim. It searches in this order and takes the first line found:
#   1. the systemd-oomd line that names the scope, in the user manager's journal, which holds the trial user's units;
#   2. the same line in the system journal: systemd-oomd is a system service (systemd 255), so its lines go there;
#   3. the kernel's OOM line that names the scope or the server pid, in the system journal.
# The system journal is searched only when system_journal_readable passes. A source that cannot be read is named when
# no line is found: `killer unread: <source> not readable by <user>`. `killer not recorded` means that every source
# was read and none holds a line for the scope.
oom_killer_text() {
  local since=$SERVE_SCOPE_STARTED user_oomd= system_oomd= kernel= line= names=
  local user_unread=0 system_unread=0
  user_oomd=$(journalctl --user --no-pager -o cat -t systemd-oomd --since "@$since") || user_unread=1
  if system_journal_readable; then
    system_oomd=$(journalctl --no-pager -o cat -t systemd-oomd --since "@$since") || system_unread=1
    kernel=$(journalctl --no-pager -o cat -k --since "@$since") || system_unread=1
  else
    system_unread=1
  fi
  line=$(first_line_naming "$user_oomd" "$SERVE_UNIT.scope")
  if [[ -z $line ]]; then
    line=$(first_line_naming "$system_oomd" "$SERVE_UNIT.scope")
  fi
  if [[ -z $line ]]; then
    line=$(first_line_naming "$kernel" "$SERVE_UNIT.scope" "Killed process $SERVER_PID ")
  fi
  if [[ -n $line ]]; then
    printf 'killer: %s' "$line"
    return
  fi
  if (( user_unread == 1 )); then
    names="user journal"
  fi
  if (( system_unread == 1 )); then
    names=${names:+$names and }"system journal"
  fi
  if [[ -z $names ]]; then
    printf 'killer not recorded'
  else
    printf 'killer unread: %s not readable by %s' "$names" "$(id -un)"
  fi
}

# report_server_peak: prints the serve scope's memory peak and cap while the server still runs. A read that fails fails
# the side.
report_server_peak() {
  local peak max
  peak=$(cat -- "$SERVER_CGROUP_DIR/memory.peak") \
    || { printf 'FAIL serve MemoryPeak: the memory peak of scope %s cannot be read\n' "$SERVE_UNIT.scope"; return 1; }
  max=$(cat -- "$SERVER_CGROUP_DIR/memory.max") \
    || { printf 'FAIL serve MemoryPeak: the memory cap of scope %s cannot be read\n' "$SERVE_UNIT.scope"; return 1; }
  printf 'SERVE PASS MemoryPeak: scope=%s peak=%s max=%s\n' "$SERVE_UNIT.scope" "$peak" "$max"
}

# read_serve_sample DIR prints one sample of the serve scope whose cgroup is DIR, as one line of SERVE_SAMPLES. It fails
# when a counter cannot be read or memory.stat has no file or anon line.
read_serve_sample() {
  local dir=$1 current peak stat pressure file anon
  current=$(cat -- "$dir/memory.current") || return 1
  peak=$(cat -- "$dir/memory.peak") || return 1
  stat=$(cat -- "$dir/memory.stat") || return 1
  pressure=$(cat -- "$dir/memory.pressure") || return 1
  file=$(sed -n 's/^file //p' <<<"$stat")
  anon=$(sed -n 's/^anon //p' <<<"$stat")
  [[ -n $file && -n $anon ]] || return 1
  printf '%s\t%s\t%s\t%s\t%s\t%s\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "$current" "$peak" "$file" "$anon" \
    "$(paste -sd'|' <<<"$pressure")"
}

# run_serve_sampler PID is the sampler of the serve scope. The trial runs it in the background beside the server PID.
# It waits until systemd reports the scope's cgroup, then appends a sample to SERVE_SAMPLES every SERVE_SAMPLE_SECONDS
# while PID runs. A read that fails while PID still runs fails the side: the sampler prints the FAIL line and returns
# 1. A read that fails after PID is gone is the scope ending, not a failure.
run_serve_sampler() {
  local pid=$1 control_group dir= line
  while [[ -z $dir ]]; do
    pid_gone "$pid" && return 0
    control_group=$(systemctl --user show -p ControlGroup --value "$SERVE_UNIT.scope") || {
      printf 'FAIL serve MemorySample: the cgroup of scope %s cannot be read\n' "$SERVE_UNIT.scope"
      return 1
    }
    if [[ -n $control_group && -d $CGROUP_ROOT$control_group ]]; then
      dir="$CGROUP_ROOT$control_group"
    else
      sleep 0.1
    fi
  done
  while ! pid_gone "$pid"; do
    if ! line=$(read_serve_sample "$dir"); then
      pid_gone "$pid" && return 0
      printf 'FAIL serve MemorySample: the memory sample of scope %s cannot be read\n' "$SERVE_UNIT.scope"
      return 1
    fi
    printf '%s\n' "$line" >>"$SERVE_SAMPLES"
    sleep "$SERVE_SAMPLE_SECONDS"
  done
}

# start_serve_sampler starts run_serve_sampler beside the trial server, which the caller has just started in the scope.
start_serve_sampler() {
  run_serve_sampler "$SERVER_PID" &
  SERVE_SAMPLER_PID=$!
}

# stop_serve_sampler reaps the sampler and succeeds when it ended without a failed read. Once its server has exited the
# sampler ends within one sample interval, so the stop waits that long; a sampler still running after the wait is ended,
# which is not a failure. The wait lets the sampler finish its sleep, so no sleep is left behind as an orphan.
stop_serve_sampler() {
  local status=0 started=$SECONDS
  [[ -n $SERVE_SAMPLER_PID ]] || return 0
  until pid_gone "$SERVE_SAMPLER_PID" || (( SECONDS - started > SERVE_SAMPLE_SECONDS + 1 )); do
    sleep 0.1
  done
  if ! pid_gone "$SERVE_SAMPLER_PID"; then
    kill "$SERVE_SAMPLER_PID"
  fi
  wait "$SERVE_SAMPLER_PID" || status=$?
  SERVE_SAMPLER_PID=
  (( status == 0 || status == 143 ))
}

