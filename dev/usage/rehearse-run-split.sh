#!/usr/bin/env bash
# Rehearses the run-split rebuild of the usage ledger on copies, before the switch. The expected figures are a file the
# caller makes from the pre-rebuild copy (the analysis script that reads the transcripts and run logs, outside this
# repository), the rebuild and its restore run on a second copy, and after the restore the two copies' usage and
# fallback_sessions tables must match row for row, in both directions. This script runs no Python: the repository's
# Python guard refuses a shell script that names it.
#
#   dev/usage/rehearse-run-split.sh <source ledger> <expected figures> <work dir> [RUN_ID ...]
#
# Each RUN_ID stays one row through the rebuild (`--keep-whole`); the rebuild names the runs it refuses and their sums.
# The work dir must not exist or must be empty. The script creates the two copies and copies the expected figures there, and it
# deletes nothing. Each step's output prints as it runs; the first failing step ends the run with its status.
# Needs the charliebot CLI and sqlite3 on PATH, and CHARLIEBOT_HOME set for the CLI.
set -euo pipefail

if [ "$#" -lt 3 ]; then
  echo "usage: $0 <source ledger> <expected figures> <work dir> [RUN_ID ...]" >&2
  exit 2
fi
src=$1
expected_in=$2
work=$3
shift 3
keep_args=()
for run_id in "$@"; do
  keep_args+=(--keep-whole "$run_id")
done

# Preflight: the tools and inputs every step needs, checked before anything is copied or written.
command -v sqlite3 >/dev/null || { echo "preflight: sqlite3 is not on PATH" >&2; exit 1; }
command -v charliebot >/dev/null || { echo "preflight: charliebot is not on PATH" >&2; exit 1; }
[ -n "${CHARLIEBOT_HOME:-}" ] || { echo "preflight: CHARLIEBOT_HOME is not set" >&2; exit 1; }
[ -r "$src" ] || { echo "preflight: source ledger $src is not readable" >&2; exit 1; }
[ -r "$expected_in" ] || { echo "preflight: expected figures $expected_in are not readable" >&2; exit 1; }
charliebot usage rebuild-runs --help >/dev/null
charliebot usage restore-runs --help >/dev/null
charliebot usage backfill-1h --help >/dev/null
if [ -e "$work" ]; then
  if [ ! -d "$work" ] || [ -n "$(ls -A "$work")" ]; then
    echo "preflight: work dir $work exists and is not an empty directory" >&2
    exit 1
  fi
fi
mkdir -p "$work"

pre="$work/pre-rebuild.sqlite3"
rebuild="$work/rebuild.sqlite3"
expected="$work/accept-expected.txt"

echo "== copy the ledger: the pre-rebuild copy and the copy to rebuild"
sqlite3 "$src" ".backup '$pre'"
sqlite3 "$src" ".backup '$rebuild'"

# The 1-hour cache writes come from the transcripts still on disk, before the rebuild, as the switch does. Both copies
# take the backfill, so the two-way comparison below sees the rebuild and nothing else.
echo "== backfill-1h on both copies: the 1-hour cache writes the transcripts still hold"
charliebot usage backfill-1h --ledger "$pre"
charliebot usage backfill-1h --ledger "$rebuild"

echo "== the expected figures, read from $expected_in"
cp "$expected_in" "$expected"
cat "$expected"

echo "== rebuild-runs on the copy to rebuild"
charliebot usage rebuild-runs --ledger "$rebuild" "${keep_args[@]}"

echo "== restore-runs on the rebuilt copy"
charliebot usage restore-runs --ledger "$rebuild"

# Compares one table of the rebuilt copy with the pre-rebuild copy, both directions. A difference fails the run.
compare_table() {
  local table=$1
  local only_restored only_pre
  only_restored=$(sqlite3 "$rebuild" "ATTACH '$pre' AS pre; SELECT COUNT(*) FROM (SELECT * FROM main.$table EXCEPT SELECT * FROM pre.$table);")
  only_pre=$(sqlite3 "$rebuild" "ATTACH '$pre' AS pre; SELECT COUNT(*) FROM (SELECT * FROM pre.$table EXCEPT SELECT * FROM main.$table);")
  echo "$table: rows only in the restored copy $only_restored, rows only in the pre-rebuild copy $only_pre"
  if [ "$only_restored" != 0 ] || [ "$only_pre" != 0 ]; then
    echo "compare: $table differs from the pre-rebuild copy" >&2
    return 1
  fi
}

echo "== compare the restored copy with the pre-rebuild copy"
compare_table usage
compare_table fallback_sessions

echo "== restore-runs again: the comparison must still be 0"
charliebot usage restore-runs --ledger "$rebuild"
compare_table usage
compare_table fallback_sessions

echo "rehearsal passed: the restored copy matches the pre-rebuild copy; expected figures in $expected"
