# The round's agent turns, and the continuation that keeps a round going until its final report exists.
#
# A round ends when its final report exists: report.md in the round's evidence directory, not empty. An agent turn can
# end before that. When a turn ends with no report, round_agent_run resumes the same agent session with a continuation
# prompt that names the missing report. The round runs at most ROUND_CONTINUATIONS_MAX continuations, so it has at most
# ROUND_CONTINUATIONS_MAX + 1 turns. The record round-continuations.txt in the evidence directory names each
# continuation and the end of a round that has no report. The launch copies the evidence directory back, so the line
# session reads the record there.
#
# The session: a turn's output names the agent's session. The claude stream names it as `session_id` in every event;
# the codex stream names its thread as `thread_id` in the thread.started event. A turn that names no session leaves
# nothing to resume, so the round ends at once.
#
# The argv of a continuation turn resumes the session. For claude, `--resume <session id>` goes before the flags. For
# codex, the form is `codex exec resume <flags> <session id> -`: `resume` follows `exec`, the session id precedes the
# `-` that reads the prompt from stdin. The codex driver's streaming command has this form (the driver's build_command
# in rust/crates/backends/all/src/drivers/codex/backend.rs).
#
# The module is sourced by remote-runner.sh's scope form. It uses the runner's names: direction, RUNNER_ROOT,
# LAUNCH_DIR, ROUND_EVENTS, STDERR_PREFIX and fail, and it reads CHARLIEBOT_SESSION_CGROUP from the environment.
#
# Exit codes: round_agent_run returns the status of the turn that wrote the report, or 1 when the round ends with no
# report.

readonly ROUND_CONTINUATIONS_MAX=3

# The time of a record line, in UTC.
round_agent_stamp() {
  date -u +%Y-%m-%dT%H:%M:%SZ
}

# The session id that a turn's output names, or nothing.
round_agent_session_id() {  # <member kind> <turn output>
  local key
  case $1 in
    claude) key=session_id ;;
    codex) key=thread_id ;;
    *) fail 1 "the member kind $1 names no session field" ;;
  esac
  sed -n "s/.*\"$key\"[[:space:]]*:[[:space:]]*\"\([^\"]\{1,\}\)\".*/\1/p" "$2" | sed -n '1p'
}

# The argv of a continuation turn, from the first turn's argv: it is set in ROUND_AGENT_TURN_ARGV.
# For claude, `--session-id`, `--resume`, `-r`, `--continue` and `-c` from the first turn are dropped before
# prepending `--resume <session>`, because `claude` rejects `--resume` combined with `--session-id` (unless
# `--fork-session` is set) and a prior `--resume` would duplicate the flag.
# For codex, `--profile <name>` precedes `resume` when present, as `codex exec` requires.
round_agent_resume_argv() {  # <member kind> <session id> <first turn argument...>
  local kind=$1 session=$2
  shift 2
  case $kind in
    claude)
      local -a args=("$@") filtered=()
      local i=0 arg
      while (( i < ${#args[@]} )); do
        arg=${args[i]}
        case $arg in
          --session-id)
            i=$(( i + 2 ))
            ;;
          --resume|-r)
            if (( i + 1 < ${#args[@]} )) && [[ ${args[i + 1]} != -* ]]; then
              i=$(( i + 2 ))
            else
              i=$(( i + 1 ))
            fi
            ;;
          --session-id=*|--resume=*|-r=*|--continue|-c)
            i=$(( i + 1 ))
            ;;
          *)
            filtered+=("$arg")
            i=$(( i + 1 ))
            ;;
        esac
      done
      ROUND_AGENT_TURN_ARGV=(--resume "$session" "${filtered[@]}")
      ;;
    codex)
      [[ ${1-} == exec && $# -ge 2 && ${!#} == - ]] || fail 1 "a codex turn's argv must be exec ... -: $*"
      local -a args=("$@") head=(exec) tail=()
      local start=1 end=$(( $# - 1 ))
      if (( start < end )) && [[ ${args[start]} == --profile ]]; then
        (( start + 1 < end )) || fail 1 "a codex turn's --profile needs a name: $*"
        head+=(--profile "${args[start + 1]}")
        start=$(( start + 2 ))
      elif (( start < end )) && [[ ${args[start]} == --profile=* ]]; then
        head+=("${args[start]}")
        start=$(( start + 1 ))
      fi
      if (( start < end )) && [[ ${args[start]} == resume ]]; then
        ROUND_AGENT_TURN_ARGV=("$@")
      else
        tail=("${args[@]:start:$(( end - start ))}")
        ROUND_AGENT_TURN_ARGV=("${head[@]}" resume "${tail[@]}" "$session" -)
      fi
      ;;
    *) fail 1 "the member kind $kind names no resume form" ;;
  esac
}

# One turn of the round's agent under the write boundary. Its stdin is the prompt file. Its stream goes to the round's
# event log, to the turn output and to stdout, as the round's stream always went to stdout.
round_agent_turn() {  # <member kind> <prompt file> <turn output> <argument...>
  local kind=$1 prompt=$2 output=$3
  shift 3
  "$RUNNER_ROOT/bin/improve-sandbox" "$direction" --round-cgroup "${CHARLIEBOT_SESSION_CGROUP-}" \
    -- "$kind" "$@" <"$prompt" | tee -a "$ROUND_EVENTS" "$output"
}

# The continuation prompt. It names the missing report and the round's contract. Each line is one instruction.
round_agent_continuation_prompt() {  # <report path>
  cat <<EOF
The round has not ended: its final report is missing. The round ends when this file exists and is not empty: $1
Continue the round from where your last turn stopped, under the same contract as the round's first turn.
That contract is the direction prompt and landing.md.
When a check is still pending, keep waiting for it in calls of 60 seconds or less.
A pending check does not end the round.
Then write the round's final report to $1, and write the round's final message.
Do not end your turn before that file exists.
EOF
}

# round_agent_run <evidence dir> <member kind> <argument...>: run the round's agent turns until its final report exists.
# The arguments are the launch's agent arguments, without the binary. The round's stdin is the prompt of its first turn.
round_agent_run() {
  local evidence=$1 kind=$2 report record turn_output prompt status session= continuations=0
  shift 2
  local -a first_argv=("$@") turn_argv=("$@")
  report=$evidence/report.md
  record=$evidence/round-continuations.txt
  turn_output=$LAUNCH_DIR/round-turn.ndjson
  prompt=$LAUNCH_DIR/round-prompt.md
  cat >"$prompt" || return 1
  while :; do
    : >"$turn_output" || return 1
    status=0
    round_agent_turn "$kind" "$prompt" "$turn_output" "${turn_argv[@]}" || status=$?
    if [[ -z $session ]]; then
      session=$(round_agent_session_id "$kind" "$turn_output") || return 1
    fi
    if [[ -s $report ]]; then
      if (( continuations > 0 )); then
        printf '%s report.md written after %s continuation(s)\n' "$(round_agent_stamp)" "$continuations" >>"$record" \
          || return 1
      fi
      return "$status"
    fi
    if [[ -z $session ]]; then
      printf '%s round ends with exit 1: the turn exited %s with no session id, so there is no session to resume\n' \
        "$(round_agent_stamp)" "$status" >>"$record" || return 1
      printf '%s the round ends with no final report: the agent turn named no session, so it cannot continue; ' \
        "$STDERR_PREFIX" >&2
      printf '%s is missing; exit 1\n' "$report" >&2
      return 1
    fi
    if (( continuations == ROUND_CONTINUATIONS_MAX )); then
      printf '%s round ends with exit 1: report.md is missing after %s continuations; the last turn exited %s\n' \
        "$(round_agent_stamp)" "$continuations" "$status" >>"$record" || return 1
      printf '%s the round ends with no final report: %s is missing or empty after %s continuations; exit 1\n' \
        "$STDERR_PREFIX" "$report" "$continuations" >&2
      return 1
    fi
    continuations=$(( continuations + 1 ))
    prompt=$evidence/continuation-$continuations.md
    round_agent_continuation_prompt "$report" >"$prompt" || return 1
    round_agent_resume_argv "$kind" "$session" "${first_argv[@]}"
    turn_argv=("${ROUND_AGENT_TURN_ARGV[@]}")
    printf '%s continuation %s of %s: the turn exited %s with no report.md; resuming session %s with %s\n' \
      "$(round_agent_stamp)" "$continuations" "$ROUND_CONTINUATIONS_MAX" "$status" "$session" \
      "$(basename -- "$prompt")" >>"$record" || return 1
  done
}
