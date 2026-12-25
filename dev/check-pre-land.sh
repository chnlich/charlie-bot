#!/usr/bin/env bash
# The pre-land check: the repository checks that `charliebot land` runs on a head before it writes the base branch
# (rust/crates/runtime/tasks/src/land/pre_land.rs). The landing runs the base's copy of this script on the head, so a
# head that edits the script does not change which checks run. The scripts that it calls come from the head's tree,
# as they do in CI.
#
# Three groups run in order. A failing group stops the run before the next one, and each failing check prints
# `pre-land check failed: <check>`:
#   1. The static checks: the guards that CI runs before any build. `dev/check-static.sh --list` names them. Each runs
#      against origin/main as its base, which a step that takes no base ignores. None runs a build, a test or the
#      network, so a failure shows in seconds.
#   2. `cargo fmt --check`, the format gate of CI's rust-lint job.
#   3. The structure tests (`charliebot-structure`). They are `#[ignore = "integration"]`, which
#      `cargo test --workspace` skips, so this group runs them with the ignored tests included.
# A landing writes main before CI reads the head, so these checks run here, first.
#
# Groups 2 and 3 run cargo through dev/remote-run/cargo-slot.sh (AGENTS.md, "Test and Verification") when the charliebot
# CLI is on PATH and `remote_run.hosts` is set. They run plain `cargo` in this checkout, with the toolchain on PATH,
# when the CLI is not on PATH (a build host) or when the config reports the key unset. A failing structure run prints
# `pre-land check failed: <test>` for each test that cargo reports as FAILED, after cargo's output. A failure with no
# failed test, such as a build error, prints only cargo's output. Cargo's output passes through `tee` as it arrives,
# so a run that is stopped at its bound still shows its build slot waits.
set -euo pipefail

root=$(git rev-parse --show-toplevel)
cd -- "$root"

# Group 1. The list is read into a variable first, so a failing `--list` stops the script instead of running no step.
static_steps=$(dev/check-static.sh --list)
mapfile -t steps <<< "$static_steps"
for step in "${steps[@]}"; do
  if ! dev/check-static.sh "$step" origin/main; then
    printf 'pre-land check failed: %s\n' "$step" >&2
    exit 1
  fi
done

cd -- "$root/rust"

output=$(mktemp)
trap 'rm -f -- "$output"' EXIT

# Without the charliebot CLI on PATH, or with the key that the config reports unset, the cargo groups run in this
# checkout; any other failure to read the key stops the script.
if ! command -v charliebot >/dev/null; then
  cargo=(cargo)
elif hosts=$(charliebot config get remote_run.hosts 2>&1); then
  cargo=(../dev/remote-run/cargo-slot.sh)
elif [[ $hosts == *'config key remote_run.hosts is unset' ]]; then
  cargo=(cargo)
else
  printf '%s\n' "$hosts" >&2
  exit 1
fi

status=0
"${cargo[@]}" fmt --check 2>&1 | tee "$output" || status=$?
if (( status != 0 )); then
  # run.sh prints a sync refusal with a "sync:" or "setup:" prefix before cargo starts, so such a run has no format
  # result.
  if grep -qE '^(sync|setup): ' "$output"; then
    printf 'pre-land check failed: the build host sync refused the run; cargo fmt --check did not run\n' >&2
  else
    printf 'pre-land check failed: cargo fmt --check\n' >&2
  fi
  exit "$status"
fi

status=0
"${cargo[@]}" test -p charliebot-structure --locked -- --include-ignored 2>&1 | tee "$output" || status=$?
if (( status != 0 )); then
  sed -n 's/^test \(.*\) \.\.\. FAILED$/pre-land check failed: \1/p' "$output"
  exit "$status"
fi
