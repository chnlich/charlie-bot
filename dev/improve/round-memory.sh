# The round's memory facts and the OOM record, which names the candidate command of the kill. remote-runner.sh sources
# this file from the launch directory and calls
#
#   round_memory_record <launch id> <facts file> <peaks file>
#       in the scope, from the in-scope form's exit trap: writes the scope's OOM kill count and memory peak
#   round_memory_scope_result <unit>
#       after the scope ends, from the wrapper: prints the unit's systemd result, such as oom-kill or success, or the
#       state `unloaded` or `unfinished` when the unit holds no end result
#   round_memory_report <facts file> <event log> <unit> <cap> <scope status> <scope result>
#       after the scope ends, from the wrapper: prints the round's OOM record when the scope shows an OOM kill
#
# Two sources record an OOM kill in the scope. systemd records the scope's result as `oom-kill` when an OOM kill stopped
# the scope, and the scope's cgroup counts the kills in memory.events while one of its processes lives. Neither says
# which limit chose the victim: the scope's MemoryMax, a limit of the host, or systemd-oomd. The record therefore states
# the measured result, kill count, peak and MemoryMax, and it names no killer. OOMPolicy=stop makes systemd stop the
# scope on an OOM kill, which sends SIGTERM to the in-scope form; the form's exit trap reads the cgroup before the form
# exits. The form can also die before its trap runs, so the record takes the systemd result as the source of the stop.
# The facts file holds `oom_kill=<count>` and `memory_peak=<bytes>`, each `unreadable` when the kernel does not expose
# it. The memory peak is read only from the facts, since systemd does not account it for a scope.
#
# The candidate command is named from the round's event log, the agent's stream-json. The killed process has no command
# line after its death. The record names the round's last Bash call that exited 137 or was left without a result when
# the scope stopped, as the candidate for the OOM kill: the stop can land before the agent logs the result, so a call in
# flight may be the one the kill ended. A log with no such call makes the record say that the command cannot be named.
# The file defines functions only. It relies on the runner's STDERR_PREFIX and fail.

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

# round_memory_scope_result <unit>: print the unit's systemd result: oom-kill when an OOM kill stopped the scope,
# success or another result otherwise. A result other than success is final, since systemd keeps a scope's first failure,
# so it is printed also while the unit is still stopping. systemd answers `show` with its default Result, success, for a
# unit that holds no end result, so with that answer the state decides. `unloaded` is printed when systemd no longer
# loads the unit, as it does for a scope whose form dies of SIGKILL. `unfinished` is printed when the unit is still
# active after the settle wait, as it is while a child of the form outlives the form. A unit that systemd cannot answer
# for prints `unreadable`; the message of systemctl stays on stderr.
#
# The wrapper reads the unit right after its form exits, so the read polls every 0.1 s until the unit ends. The settle
# wait is ROUND_MEMORY_SETTLE_SECONDS, 100 s by default: a stop lasts while a process of the scope outlives its SIGTERM,
# and systemd sends SIGKILL after the scope's stop timeout, 90 s by default (DefaultTimeoutStopSec).
round_memory_scope_result() {
  local deadline=$(( SECONDS + ${ROUND_MEMORY_SETTLE_SECONDS:-100} )) state load active result
  while :; do
    if ! state=$(systemctl --user show -p LoadState -p ActiveState -p Result -- "$1"); then
      printf 'unreadable\n'
      return 0
    fi
    load=$(sed -n 's/^LoadState=//p' <<<"$state")
    active=$(sed -n 's/^ActiveState=//p' <<<"$state")
    result=$(sed -n 's/^Result=//p' <<<"$state")
    [[ $result == success ]] || break
    case $active in
      active | activating | deactivating | reloading)
        if (( SECONDS >= deadline )); then
          printf 'unfinished\n'
          return 0
        fi
        sleep 0.1
        ;;
      *) break ;;
    esac
  done
  if [[ $load == not-found ]]; then
    printf 'unloaded\n'
  else
    printf '%s\n' "$result"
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
# the round's OOM record when the scope's result or kill count shows an OOM kill: those measured values, the candidate
# command and the memory peak. A scope that neither systemd nor its facts show an OOM kill for prints nothing. When the
# facts are missing and the result shows no stop, the record says that the kill is unknown. It returns 0 in each case,
# so the round's exit status stays the scope's.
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
      printf '%s whether an OOM kill happened in %s is unknown: its OOM kill count is %s, ' \
        "$STDERR_PREFIX" "$unit" "$oom" >&2
      printf 'and its result is %s\n' "$scope_result" >&2
      return 0
    fi
    printf "%s the round's scope %s recorded OOM kills: oom_kill %s under MemoryMax=%s;" \
      "$STDERR_PREFIX" "$unit" "$oom" "$cap" >&2
    printf ' the round exited %s\n' "$scope_status" >&2
  else
    printf "%s the round's scope %s ended with result oom-kill under MemoryMax=%s;" \
      "$STDERR_PREFIX" "$unit" "$cap" >&2
    printf ' the round exited %s\n' "$scope_status" >&2
  fi
  if [[ ! -r $events ]]; then
    printf '%s the command of the OOM kill cannot be named: the round event log %s is missing\n' \
      "$STDERR_PREFIX" "$events" >&2
  elif ! killed=$(round_memory_killed_command "$events"); then
    printf '%s the command of the OOM kill cannot be named: the round event log %s cannot be read\n' \
      "$STDERR_PREFIX" "$events" >&2
  elif [[ -z $killed ]]; then
    printf '%s the command of the OOM kill cannot be named: no Bash call of the round exited 137 ' \
      "$STDERR_PREFIX" >&2
    printf 'or was left without a result in %s\n' "$events" >&2
  else
    printf "%s the round's last Bash call that exited 137 or had no result, the candidate for the OOM kill: %s\n" \
      "$STDERR_PREFIX" "$killed" >&2
  fi
  if [[ $peak =~ ^[0-9]+$ ]]; then
    printf '%s the memory peak of %s is %s bytes\n' "$STDERR_PREFIX" "$unit" "$peak" >&2
  else
    printf '%s the memory peak of %s is not readable\n' "$STDERR_PREFIX" "$unit" >&2
  fi
  return 0
}
