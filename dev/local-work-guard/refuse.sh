#!/usr/bin/env bash
# Prints the local work guard's refusal for a toolchain run on this host, and exits 97. Every refusal entry point calls
# this script, so the refusal text has one owner.
#
#   refuse.sh <tool>
set -euo pipefail

if (( $# != 1 )); then
  printf 'usage: %s <tool>\n' "$0" >&2
  exit 2
fi
tool=$1
here=$(cd -P -- "$(dirname -- "$0")" && pwd)
checkout=$(cd -P -- "$here/../.." && pwd)
# The build hosts are read from the host configuration at each refusal, in their order. While remote_run.hosts is unset, the text
# names the key, so the refusal still prints in full; the runner it points to reports the CLI's error itself.
hosts=()
if output=$(charliebot config get remote_run.hosts 2>/dev/null) && [[ -n "$output" ]]; then
  mapfile -t hosts <<< "$output"
fi
if (( ${#hosts[@]} == 0 )); then
  hosts_text='the build hosts (set remote_run.hosts in the host configuration)'
else
  hosts_text="the build hosts ($(IFS=', '; printf '%s' "${hosts[*]}"), in that order)"
fi
printf 'refused: %s compiles or runs tests on this host.\n' "$tool" >&2
printf 'Agents run that work on %s, so one run does not slow every other agent.\n' "$hosts_text" >&2
printf 'Run the same command from this directory through %s/dev/remote-run/run.sh (Cargo: cargo-slot.sh beside it).\n' \
  "$checkout" >&2
printf 'When the runner exits 86 or 87, end this run and report the blocker with the link it prints.\n' >&2
exit 97
