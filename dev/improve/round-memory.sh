# The round's memory cap facts and the failure record that names the command the cap killed. remote-runner.sh sources
# this file from the launch directory and calls
#
#   round_memory_record <launch id> <facts file> <peaks file>
#       in the scope, from the in-scope form's exit trap: writes the scope's OOM kill count and memory peak
#   round_memory_scope_result <unit>
#       after the scope ends, from the wrapper: prints the unit's systemd result, such as oom-kill or success
#   round_memory_report <facts file> <event log> <unit> <cap> <scope status> <scope result>
#       after the scope ends, from the wrapper: prints the round's failure record when the cap killed a process
#
# Two sources say that the cap killed a process. systemd records the result of a scope that its OOM policy stopped,
# `oom-kill`, and the scope's cgroup counts the kills while one of its processes lives. The cap's OOM kill makes
# systemd stop the scope (OOMPolicy=stop), which sends SIGTERM to the in-scope form; the form's exit trap reads the
# cgroup before the form exits. The form can also die before its trap runs, so the record takes the systemd result as
# the source of the stop. The facts file holds `oom_kill=<count>` and `memory_peak=<bytes>`, each `unreadable` when the
# kernel does not expose it. The memory peak is read only from the facts, since systemd does not account it for a scope.
#
# The killed command is named from the round's event log, the agent's stream-json. The killed process has no command
# line after its death. The record names the round's last Bash call that exited 137 or was left without a result when
# the scope stopped: the stop can land before the agent logs the result, and a call in flight then is the one the cap
# killed. A log with no such call makes the record say that the command cannot be named. The file defines functions
# only. It relies on the runner's STDERR_PREFIX and fail.

# round_memory_record <launch id> <facts file> <peaks file>: write the scope's OOM kill count and memory peak to the
# facts file, and append the peak to the peaks file with the launch id. Runs in the scope, so the scope's cgroup still
# exists.
round_memory_record() {
  local launch_id=$1 facts=$2 peaks=$3 cgroup oom peak
  cgroup=/sys/fs/cgroup$(sed -n 's/^0:://p' /proc/self/cgroup)
  oom=$(sed -n 's/^oom_kill //p' -- "$cgroup/memory.events") || oom=
  if [[ ! $oom =~ ^[0-9]+$ ]]; then
    printf '%s no oom_kill count in %s; the OOM kill count is not recorded\n' \
      "$STDERR_PREFIX" "$cgroup/memory.events" >&2
    oom=unreadable
  fi
  peak=$(cat -- "$cgroup/memory.peak") || peak=
  if [[ ! $peak =~ ^[0-9]+$ ]]; then
    printf '%s no memory.peak for launch %s; the peak is not recorded\n' "$STDERR_PREFIX" "$launch_id" >&2
    peak=unreadable
  fi
  printf 'oom_kill=%s\nmemory_peak=%s\n' "$oom" "$peak" >"$facts"
  if [[ $peak != unreadable ]]; then
    printf '%s\t%s\n' "$launch_id" "$peak" >>"$peaks"
  fi
}

# round_memory_scope_result <unit>: print the unit's systemd result: oom-kill when the cap's OOM kill stopped the
# scope, success or another result otherwise. A unit that systemd cannot answer for prints `unreadable`; the message
# of systemctl stays on stderr.
round_memory_scope_result() {
  local result
  if result=$(systemctl --user show -p Result --value -- "$1"); then
    printf '%s\n' "$result"
  else
    printf 'unreadable\n'
  fi
}

# round_memory_killed_command <event log>: print the command of the round's last Bash call that exited 137 or has no
# result, on one line. A result is a tool_result with the call's id, whose text (a string, or a list of text blocks)
# starts with `Exit code 137` for the exit. The program prints nothing when no such call exists, and it exits non-zero
# when the log is not JSON.
round_memory_killed_command() {
  jq -rs '
    def result_text:
      if (.content | type) == "string" then .content else ([.content[]? | .text? // empty] | join("")) end;
    ([.. | objects | select(.type == "tool_result")]) as $results
    | [.. | objects | select(.type == "tool_use" and .name == "Bash") as $call
      | ([$results[] | select(.tool_use_id == $call.id) | result_text] | first) as $text
      | select($text == null or ($text | test("^Exit code 137($|[[:space:]])")))
      | $call.input.command]
    | last // empty
    | gsub("\n"; " ")
  ' "$1"
}

# round_memory_report <facts file> <event log> <unit> <cap> <scope status> <scope result>: after the scope ends, print
# the round's failure record when the cap killed a process of the scope: the stop or the kill, the killed command and
# the memory peak. A scope that neither systemd nor its facts show killed a process prints nothing. When the facts are
# missing and the result shows no stop, the record says that the kill is unknown. It returns 0 in each case, so the
# round's exit status stays the scope's.
round_memory_report() {
  local facts=$1 events=$2 unit=$3 cap=$4 scope_status=$5 scope_result=$6 oom=missing peak=unreadable killed
  if [[ -r $facts ]]; then
    oom=$(sed -n 's/^oom_kill=//p' -- "$facts")
    peak=$(sed -n 's/^memory_peak=//p' -- "$facts")
    [[ $oom =~ ^[0-9]+$ || $oom == unreadable ]] || fail 1 "the OOM kill count in $facts is not a number: $oom"
  fi
  if [[ $scope_result != oom-kill ]]; then
    if [[ $oom == 0 ]]; then
      return 0
    fi
    if [[ ! $oom =~ ^[1-9][0-9]*$ ]]; then
      printf '%s whether the memory cap killed a process of %s is unknown: its OOM kill count is %s, ' \
        "$STDERR_PREFIX" "$unit" "$oom" >&2
      printf 'and its result is %s\n' "$scope_result" >&2
      return 0
    fi
    printf '%s the memory cap killed a process of the round: %s had oom_kill %s under MemoryMax=%s;' \
      "$STDERR_PREFIX" "$unit" "$oom" "$cap" >&2
    printf ' the round exited %s\n' "$scope_status" >&2
  else
    printf '%s the memory cap stopped the round: %s ended with result oom-kill under MemoryMax=%s,' \
      "$STDERR_PREFIX" "$unit" "$cap" >&2
    printf ' and the round exited %s\n' "$scope_status" >&2
  fi
  if [[ ! -r $events ]]; then
    printf '%s the command the memory cap killed cannot be named: the round event log %s is missing\n' \
      "$STDERR_PREFIX" "$events" >&2
  elif ! killed=$(round_memory_killed_command "$events"); then
    printf '%s the command the memory cap killed cannot be named: the round event log %s cannot be read\n' \
      "$STDERR_PREFIX" "$events" >&2
  elif [[ -z $killed ]]; then
    printf '%s the command the memory cap killed cannot be named: no Bash call of the round exited 137 ' \
      "$STDERR_PREFIX" >&2
    printf 'or was left without a result in %s\n' "$events" >&2
  else
    printf "%s the command the memory cap killed (the round's last Bash call that exited 137 or had no result): %s\n" \
      "$STDERR_PREFIX" "$killed" >&2
  fi
  if [[ $peak =~ ^[0-9]+$ ]]; then
    printf '%s the memory peak of %s is %s bytes\n' "$STDERR_PREFIX" "$unit" "$peak" >&2
  else
    printf '%s the memory peak of %s is not readable\n' "$STDERR_PREFIX" "$unit" >&2
  fi
  return 0
}
