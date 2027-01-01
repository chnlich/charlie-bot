#!/usr/bin/env bash
# The static checks: the cheap, repository-only guards that CI runs. Each step of STEPS is one guard, and ci.yml runs a
# step by name, as `dev/check-static.sh <step>`. dev/check-pre-land.sh runs every step of --list before its cargo group,
# so a command is written once and the workflow and the landing cannot drift.
#
#   dev/check-static.sh --list                 print the step names, one per line, in run order
#   dev/check-static.sh <step> [<base-ref>]    run one step from the checkout's root. A step that compares against a
#                                              base takes its ref; an empty ref runs the step on the tree alone
#   dev/check-static.sh --coverage <workflow>  fail when the workflow runs a static step that STEPS lacks, or runs a
#                                              guard by path that is neither a step nor in AFTER_TESTS_GUARDS
#
# No step runs a build, a test or the network, and none needs more than git, node or rustfmt.
set -euo pipefail

STEPS=(
  check-integration-ignores
  check-no-python
  check-skills-host-leak
  check-session-origin
  check-workflow-names
  check-lead-dispatch-rules
  check-skill-paths
  check-key-file-growth-self-test
  check-key-file-growth
  check-rust-width-self-test
  check-rust-width
  check-prompt-dashes-self-test
  check-prompt-dashes
  check-cold-read-growth-self-test
  check-cold-read-growth
  check-static-coverage
)

# The guards that a workflow runs by path and that stay out of STEPS. Each reads what a build or a test leaves behind,
# so it runs after them and cannot run as a static check.
AFTER_TESTS_GUARDS=(
  check-unit-test-time.mjs # reads the JUnit report that the test steps write
  check-leaked-script-test-processes.sh # reads the processes that the test steps leave behind
)

# Print each static reference of the workflow at <file> as `static<TAB>step`, and each guard that it runs by path as
# `guard<TAB>script`. A comment line runs nothing, so it names nothing.
references() {  # <workflow file>
  LC_ALL=C awk '
    /^[[:space:]]*#/ { next }
    {
      line = $0
      while (match(line, /dev\/check-static\.sh[[:space:]]+[A-Za-z0-9_.-]+/)) {
        split(substr(line, RSTART, RLENGTH), words, /[[:space:]]+/)
        printf "static\t%s\n", words[2]
        line = substr(line, RSTART + RLENGTH)
      }
      line = $0
      gsub(/dev\/check-static\.sh/, "", line)
      while (match(line, /dev\/check-[A-Za-z0-9_.-]+\.(sh|mjs)/)) {
        printf "guard\t%s\n", substr(line, RSTART + 4, RLENGTH - 4)
        line = substr(line, RSTART + RLENGTH)
      }
    }
  ' "$1"
}

# Print one failure for each reference of the workflow at <file> that the table does not cover, then return 1.
coverage() {  # <workflow file>
  local status=0 refs kind name
  refs=$(references "$1")
  while IFS=$'\t' read -r kind name; do
    [[ -n $kind ]] || continue
    case "$kind" in
      static)
        [[ " ${STEPS[*]} " == *" $name "* ]] && continue
        printf 'ci.yml runs static step %s, which dev/check-static.sh lacks: add it to STEPS\n' "$name" >&2
        ;;
      guard)
        [[ " ${AFTER_TESTS_GUARDS[*]} " == *" $name "* ]] && continue
        printf 'ci.yml runs %s by path: make it a step of dev/check-static.sh\n' "$name" >&2
        ;;
    esac
    status=1
  done <<< "$refs"
  return "$status"
}

# The throwaway repositories must work even when the caller's system hooks reject git init.
run_self_test() {
  GIT_CONFIG_NOSYSTEM=1 "$@" --self-test
}

# Run one step. An arm is one command, or guards chained with &&: the step's status is that of the last command that
# ran, and the top-level call exits with it, so a self-test runs only after its guard passes.
run_step() {  # <step> [<base-ref>]
  local step=$1 base=${2-}
  case "$step" in
    check-integration-ignores) node dev/check-integration-ignores.mjs ;;
    check-no-python) dev/check-no-python.sh ;;
    check-skills-host-leak) dev/check-skills-host-leak.sh ;;
    check-session-origin) dev/check-session-origin.sh && run_self_test dev/check-session-origin.sh ;;
    check-workflow-names) dev/check-workflow-names.sh && run_self_test dev/check-workflow-names.sh ;;
    check-lead-dispatch-rules) dev/check-lead-dispatch-rules.sh && run_self_test dev/check-lead-dispatch-rules.sh ;;
    check-skill-paths) dev/check-skill-paths.sh && run_self_test dev/check-skill-paths.sh ;;
    check-key-file-growth-self-test) run_self_test dev/check-key-file-growth.sh ;;
    check-key-file-growth) dev/check-key-file-growth.sh "$base" ;;
    check-rust-width-self-test) run_self_test dev/check-rust-width.sh ;;
    check-rust-width) dev/check-rust-width.sh ;;
    check-prompt-dashes-self-test) run_self_test node dev/check-prompt-dashes.mjs ;;
    check-prompt-dashes) node dev/check-prompt-dashes.mjs "$base" ;;
    check-cold-read-growth-self-test) run_self_test node dev/check-cold-read-growth.mjs ;;
    check-cold-read-growth) node dev/check-cold-read-growth.mjs "$base" ;;
    check-static-coverage) coverage "$(git rev-parse --show-toplevel)/.github/workflows/ci.yml" ;;
    *)
      printf 'unknown static step: %s\n' "$step" >&2
      return 2
      ;;
  esac
}

usage() {
  printf 'usage: dev/check-static.sh --list | --coverage <workflow file> | <step> [<base-ref>]\n' >&2
  exit 2
}

case "${1:-}" in
  '') usage ;;
  --list) printf '%s\n' "${STEPS[@]}" ;;
  --coverage)
    [[ $# -eq 2 ]] || usage
    coverage "$2"
    ;;
  --*) usage ;;
  *)
    cd -- "$(git rev-parse --show-toplevel)"
    run_step "$1" "${2-}"
    ;;
esac
