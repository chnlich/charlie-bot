#!/usr/bin/env bash
# Tests dev/improve/round-agent.sh with stub agents. The stub improve-sandbox runs the command after `--`, as the real
# program does, and the stub claude and codex on PATH record each turn's argv and stdin. A stub prints its session id
# as the first line of its stream and writes the final report when STUB_REPORT says so: `all` on every turn, `resume`
# only on a resumed turn, `after-first` on turn 2+, `never` on no turn.
#
#   dev/improve/round-agent.test.sh
#
# Every directory the test makes is under its own mktemp root.
set -euo pipefail

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)
TMP=$(mktemp -d)
trap 'rm -rf -- "$TMP"' EXIT
case_name=

die() {
  printf 'FAIL %s: %s\n' "${case_name:-setup}" "$*" >&2
  exit 1
}

# round-agent.sh reports through the runner's STDERR_PREFIX and fail, so the test defines both before it sources the
# module.
STDERR_PREFIX='improve runner:'
fail() {
  local code=$1
  shift
  printf '%s %s\n' "$STDERR_PREFIX" "$*" >&2
  exit "$code"
}
source "$SCRIPT_DIR/round-agent.sh"

RUNNER_ROOT=$TMP/runner
mkdir -p -- "$RUNNER_ROOT/bin" "$TMP/bin"
PATH=$TMP/bin:$PATH
export PATH
direction=perf
# The stand-in boundary: `improve-sandbox <direction> --round-cgroup <cgroup> -- <command...>` runs the command.
cat >"$RUNNER_ROOT/bin/improve-sandbox" <<'EOF'
#!/usr/bin/env bash
shift 4
exec "$@"
EOF
chmod +x "$RUNNER_ROOT/bin/improve-sandbox"

# write_stub_agent <kind>: a stub agent named <kind> on PATH. Its first stream line names its session.
write_stub_agent() {
  local kind=$1 init
  case $kind in
    claude) init='{"type":"system","subtype":"init","session_id":"%s"}' ;;
    codex) init='{"type":"thread.started","thread_id":"%s"}' ;;
    *) die "no stub for $kind" ;;
  esac
  cat >"$TMP/bin/$kind" <<EOF
#!/usr/bin/env bash
turn=\$(( \$(cat "\$STUB_DIR/turns" 2>/dev/null || printf 0) + 1 ))
printf '%s' "\$turn" >"\$STUB_DIR/turns"
printf '%s\n' "\$@" >"\$STUB_DIR/turn-\$turn.argv"
cat >"\$STUB_DIR/turn-\$turn.stdin"
printf '$init\n' "\$STUB_SESSION"
resumed=0
for argument in "\$@"; do
  [[ \$argument == --resume || \$argument == resume ]] && resumed=1
done
case \$STUB_REPORT:\$resumed:\$turn in
  never:*:*|resume:0:*|after-first:*:1) ;;
  *) printf 'the final report\n' >"\$STUB_EVIDENCE/report.md" ;;
esac
EOF
  chmod +x "$TMP/bin/$kind"
}
write_stub_agent claude
write_stub_agent codex

PROMPT_TEXT='Improve one topic in the performance direction.'

# new_case <name>: the directories and globals that one case uses.
new_case() {
  case_name=$1
  CASE=$TMP/case-$case_name
  mkdir -p -- "$CASE/evidence/stamp" "$CASE/launch" "$CASE/stub"
  LAUNCH_DIR=$CASE/launch
  ROUND_EVENTS=$CASE/events.ndjson
  : >"$ROUND_EVENTS"
  CHARLIEBOT_SESSION_CGROUP=$CASE/cgroup
  STUB_DIR=$CASE/stub
  STUB_EVIDENCE=$CASE/evidence/stamp
  export STUB_DIR STUB_EVIDENCE
  printf '%s' "$PROMPT_TEXT" >"$CASE/prompt.md"
}

# run_round <member kind> <report mode> <session id> <argument...>: round_agent_run for the case. RC is its status and
# ERR its stderr.
run_round() {
  local kind=$1 report=$2 session=$3
  shift 3
  export STUB_REPORT=$report STUB_SESSION=$session
  RC=0
  round_agent_run "$CASE/evidence/stamp" "$kind" "$@" <"$CASE/prompt.md" >"$CASE/stdout" 2>"$CASE/stderr" \
    || RC=$?
  ERR=$(<"$CASE/stderr")
}

# expect <description> <command...>: the case fails when the command fails.
expect() {
  local description=$1
  shift
  "$@" || die "$description"
}

turns() {
  cat -- "$CASE/stub/turns"
}

record() {
  cat -- "$CASE/evidence/stamp/round-continuations.txt"
}

CLAUDE_ARGS=(-p --output-format stream-json --session-id preassigned-id --append-system-prompt-file /synthetic/instructions.md)
CODEX_ARGS=(exec --json --skip-git-repo-check --config developer_instructions=Improve -)

new_case continues
run_round claude resume synthetic-session "${CLAUDE_ARGS[@]}"
expect "the turn that ends without the report did not resume the round: exit $RC, not 0" [ "$RC" = 0 ]
expect "the round runs two turns, not $(turns)" [ "$(turns)" = 2 ]
expect "the continuation turn does not resume the session: $(<"$CASE/stub/turn-2.argv")" \
  cmp -s <(printf '%s\n' --resume synthetic-session -p --output-format stream-json \
    --append-system-prompt-file /synthetic/instructions.md) "$CASE/stub/turn-2.argv"
expect "the first turn's stdin is not the round prompt" cmp -s "$CASE/prompt.md" "$CASE/stub/turn-1.stdin"
expect "the continuation prompt does not say the report is missing" \
  grep -qF "The round has not ended: its final report is missing." "$CASE/stub/turn-2.stdin"
expect "the continuation prompt does not name $CASE/evidence/stamp/report.md" \
  grep -qF "$CASE/evidence/stamp/report.md" "$CASE/stub/turn-2.stdin"
expect "the stream of both turns did not reach stdout, which the launch passes on" \
  [ "$(grep -c -F '"session_id":"synthetic-session"' "$CASE/stdout")" = 2 ]
expect "the continuation is not in the record: $(record)" grep -qF 'continuation 1 of 3' <(record)
expect "the record does not say the report was written after one continuation: $(record)" \
  grep -qF 'report.md written after 1 continuation(s)' <(record)
expect "the continuation prompt is not in the evidence directory" [ -s "$CASE/evidence/stamp/continuation-1.md" ]
expect "the report is missing" [ -s "$CASE/evidence/stamp/report.md" ]

new_case claude-prior-resume
run_round claude resume synthetic-session -p --output-format stream-json --resume=prior-id --session-id=x \
  --append-system-prompt-file /synthetic/instructions.md
expect "a claude round with prior resume/session-id flags ended with exit $RC" [ "$RC" = 0 ]
expect "a claude round with prior resume/session-id flags kept conflicting flags: $(<"$CASE/stub/turn-2.argv")" \
  cmp -s <(printf '%s\n' --resume synthetic-session -p --output-format stream-json \
    --append-system-prompt-file /synthetic/instructions.md) "$CASE/stub/turn-2.argv"

new_case normal
run_round claude all synthetic-session "${CLAUDE_ARGS[@]}"
expect "a round with its report on the first turn ended with exit $RC" [ "$RC" = 0 ]
expect "a round with its report on the first turn ran $(turns) turns" [ "$(turns)" = 1 ]
expect "a round with its report on the first turn resumed a session" \
  [ "$(grep -c -- '--resume' "$CASE/stub/turn-1.argv" || true)" = 0 ]
expect "a round with its report on the first turn kept a continuation record" \
  [ ! -e "$CASE/evidence/stamp/round-continuations.txt" ]

new_case bound
run_round claude never synthetic-session "${CLAUDE_ARGS[@]}"
expect "a round with no report ended with exit $RC, not 1" [ "$RC" = 1 ]
expect "a round with no report ran $(turns) turns, not 4" [ "$(turns)" = 4 ]
expect "stderr does not name the missing report and the bound: $ERR" \
  grep -qF 'report.md is missing or empty after 3 continuations' "$CASE/stderr"
expect "the record does not end with the named error: $(record)" \
  grep -qF 'round ends with exit 1: report.md is missing after 3 continuations' <(record)
expect "the record does not name the third continuation: $(record)" grep -qF 'continuation 3 of 3' <(record)
expect "the round left a report" [ ! -e "$CASE/evidence/stamp/report.md" ]

new_case codex
run_round codex resume thread-7 "${CODEX_ARGS[@]}"
expect "a codex round ended with exit $RC after its continuation" [ "$RC" = 0 ]
expect "a codex round ran $(turns) turns, not 2" [ "$(turns)" = 2 ]
expect "the codex continuation argv is not the resume form: $(<"$CASE/stub/turn-2.argv")" \
  cmp -s <(printf '%s\n' exec resume --json --skip-git-repo-check --config developer_instructions=Improve thread-7 -) \
  "$CASE/stub/turn-2.argv"
expect "the codex continuation prompt is not on stdin" \
  grep -qF 'The round has not ended' "$CASE/stub/turn-2.stdin"

new_case codex-profile
run_round codex resume thread-9 exec --profile charliebot-1 --json --skip-git-repo-check -
expect "a codex round with --profile ended with exit $RC" [ "$RC" = 0 ]
expect "codex --profile did not precede resume: $(<"$CASE/stub/turn-2.argv")" \
  cmp -s <(printf '%s\n' exec --profile charliebot-1 resume --json --skip-git-repo-check thread-9 -) \
  "$CASE/stub/turn-2.argv"

new_case codex-prior-resume
run_round codex after-first thread-11 exec --profile charliebot-1 resume --json thread-11 -
expect "a codex round already resumed ended with exit $RC" [ "$RC" = 0 ]
expect "a codex round already resumed ran $(turns) turns, not 2" [ "$(turns)" = 2 ]
expect "a codex round already resumed duplicated resume: $(<"$CASE/stub/turn-2.argv")" \
  cmp -s <(printf '%s\n' exec --profile charliebot-1 resume --json thread-11 -) \
  "$CASE/stub/turn-2.argv"

new_case no-session
run_round claude never "" "${CLAUDE_ARGS[@]}"
expect "a turn with no session id ended with exit $RC, not 1" [ "$RC" = 1 ]
expect "a turn with no session id ran $(turns) turns, not 1" [ "$(turns)" = 1 ]
expect "stderr does not say the turn named no session: $ERR" \
  grep -qF 'the agent turn named no session' "$CASE/stderr"
expect "the record does not say there is no session to resume: $(record)" \
  grep -qF 'there is no session to resume' <(record)

echo 'round-agent tests passed'
