#!/usr/bin/env bash
# The step stamps of a launch: one line per step in the launch's steps log, `launch-steps.log`. The launcher writes its
# lines into the payload, which travels with the launch to the host, and the runner appends its own. A line names the
# step, the UTC times of its start and end, its seconds, the load average at its start, and a count when its step
# records one, so the times of a launch read from one file, and the round keeps the file as its evidence
# (keep_round_facts). A line holds no argument of its step, so it names no credential, access key or path.
#
# Two forms write the lines. The launcher times each span with launch_stamp_start and launch_stamp_end. The runner
# chains its steps: launch_stamp_receive starts the chain at the receipt, and each launch_stamp_mark (or
# launch_stamp_run, which runs a command first) writes one step's line from the chain's last mark to now, so the steps
# of a run cover its time with no gap between them. The run hands its last mark to its scope in IMPROVE_SCOPE_STAMP,
# and the scope continues the chain (launch_stamp_take_handover).
#
# Sourced: the file defines functions and runs nothing. The launcher and the runner source it beside themselves, and the
# launch payload carries it with them.

# launch_stamp_start: print the start of a step as `<UTC time> <nanoseconds> <load average>`. The caller keeps the
# output and passes it to launch_stamp_end when the step ends. A load average that cannot be read stops the caller.
launch_stamp_start() {
  local _load1 load5 _rest
  read -r _load1 load5 _rest </proc/loadavg || {
    printf 'cannot read the load average of the host\n' >&2
    return 1
  }
  printf '%s %s %s\n' "$(date -u +%Y-%m-%dT%H:%M:%S.%3NZ)" "$(date -u +%s%N)" "$load5"
}

# launch_stamp_end <log> <step> <start> [<field>]: append the step's line to <log>, from the output of
# launch_stamp_start. Its seconds come from the two nanosecond clocks, to the millisecond. An optional <field>,
# `name=value`, follows load5 when the step records a count (the live record's walks). A log that cannot be written
# stops the caller: a launch that keeps no stamp has lost the times its record is for.
launch_stamp_end() {
  local log=$1 step=$2 start_utc start_ns start_load end_utc end_ns elapsed_ms extra=
  read -r start_utc start_ns start_load <<<"$3"
  end_utc=$(date -u +%Y-%m-%dT%H:%M:%S.%3NZ)
  end_ns=$(date -u +%s%N)
  elapsed_ms=$(( (end_ns - start_ns) / 1000000 ))
  if [[ -n ${4:-} ]]; then extra=$'\t'$4; fi
  printf '%s\tstart=%s\tend=%s\tseconds=%d.%03d\tload5=%s%s\n' "$step" "$start_utc" "$end_utc" \
    $(( elapsed_ms / 1000 )) $(( elapsed_ms % 1000 )) "$start_load" "$extra" >>"$log" || {
    printf 'cannot write the step stamp of %s to %s\n' "$step" "$log" >&2
    return 1
  }
}

# launch_stamp_receive <log>: start the runner's chain at its receipt, and write the runner-received line, which
# runs from the receipt to this call.
launch_stamp_receive() {
  LAUNCH_STAMP_LAST=$(launch_stamp_start)
  launch_stamp_mark "$1" runner-received
}

# launch_stamp_take_handover: continue the chain from the last mark that the launch handed over in IMPROVE_SCOPE_STAMP,
# then clear the hand-over, so the round's agent never inherits it. A missing hand-over stops the caller.
launch_stamp_take_handover() {
  LAUNCH_STAMP_LAST=${IMPROVE_SCOPE_STAMP:?the start stamp of the scope is missing from the launch}
  unset -v IMPROVE_SCOPE_STAMP
}

# launch_stamp_mark <log> <step>: write the step's line from the chain's last mark to now, then start the next step at
# now. A log that cannot be written stops the caller (launch_stamp_end).
launch_stamp_mark() {
  launch_stamp_end "$1" "$2" "$LAUNCH_STAMP_LAST"
  LAUNCH_STAMP_LAST=$(launch_stamp_start)
}

# launch_stamp_run <log> <step> <command> [<argument>...]: run the command, then write the step's line with
# launch_stamp_mark. The step covers the time from the chain's last mark, so a command that the step's line follows is
# stamped with the steps that came before it. A failing command stops the caller with its status.
launch_stamp_run() {
  "${@:3}"
  launch_stamp_mark "$1" "$2"
}

# launch_steps_header: print the header that the launcher writes first into the steps log. It names the spans the agent
# box stamps and the gap that no stamp covers, so the evidence reads without any other document.
launch_steps_header() {
  cat <<'EOF'
# The step stamps of one round launch, in UTC. Each line holds the step, its start and end, its seconds, and load5,
# the five-minute load average at the step's start.
# Agent box: agent-box-to-send runs from the launcher's start to the send and holds the two spans inside it.
# agent-prepare runs from section 1a to the environment loop: the in-flight list and the live sessions record.
# agent-env-evidence runs from the environment loop to the end of the evidence copy. The launcher's start and section 1
# sit in agent-box-to-send only.
# Host: runner-received runs from the runner's receipt, and each later host line starts where the line before it ended.
# Not stamped: the gap from the send (agent-box-to-send's end) to the receipt (runner-received's start). It holds the
# tar send, the --prepare call with its host part, the live key and the run's ssh call.
EOF
}
