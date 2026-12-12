#!/usr/bin/env bash
# The launch preflight of an improve chain. A chain runs its sides one after another, and each side's driver reads the
# variables it names. The chain calls this entry before its first side, with every variable that any of its sides reads.
#
#   dev/improve/chain-preflight.sh <VARIABLE>...
#
# Each named variable must be set and non-empty in the chain's environment. The first one that is not makes the entry
# print its name and exit 2, so the chain stops before any side starts. A call that names no variable exits 2 too: a
# chain with nothing to check has not named what its sides read. A round's chain gets the round's variables from the
# runner, which exports IMPROVE_MOCK_HOME and the rest of the side environment that side-env.sh owns.
set -uo pipefail

if (( $# == 0 )); then
  printf 'chain-preflight.sh: name each variable that the chain'\''s sides read\n' >&2
  exit 2
fi
for name in "$@"; do
  if [[ -z ${!name-} ]]; then
    printf 'chain-preflight.sh: %s is unset or empty, so the chain stops before its first side starts\n' "$name" >&2
    exit 2
  fi
done
