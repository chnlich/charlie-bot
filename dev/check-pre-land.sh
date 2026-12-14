#!/usr/bin/env bash
# The pre-land check: the model-free repository tests that `charliebot land` runs on a head before it writes the base
# branch (rust/crates/runtime/tasks/src/land/pre_land.rs). The landing runs the base's copy of this script on the head,
# so a head that edits the script does not change which checks run.
#
# The structure tests (`charliebot-structure`) are `#[ignore = "integration"]`, which `cargo test --workspace` skips.
# This script runs them with the ignored tests included. A landing runs it on the head before it waits for the head's
# CI and writes main (land/head_ci.rs), so these checks run here, first.
#
# A `remote_run.hosts` that is set sends the run through dev/remote-run/cargo-slot.sh (AGENTS.md, "Test and
# Verification"); an unset one runs it in this checkout with the toolchain on PATH. A failing run exits with the
# cargo exit status, and its last lines name each failed test as `pre-land check failed: <test>`.
set -euo pipefail

cd -- "$(git rev-parse --show-toplevel)/rust"

output=$(mktemp)
trap 'rm -f -- "$output"' EXIT

# A key that the config reports unset runs the check in this checkout; any other failure to read it stops the script.
if hosts=$(charliebot config get remote_run.hosts 2>&1); then
  cargo=(../dev/remote-run/cargo-slot.sh)
elif [[ $hosts == *'config key remote_run.hosts is unset' ]]; then
  cargo=(cargo)
else
  printf '%s\n' "$hosts" >&2
  exit 1
fi

status=0
"${cargo[@]}" test -p charliebot-structure --locked -- --include-ignored >"$output" 2>&1 || status=$?
cat -- "$output"
if (( status != 0 )); then
  sed -n 's/^test \(.*\) \.\.\. FAILED$/pre-land check failed: \1/p' "$output"
  exit "$status"
fi
