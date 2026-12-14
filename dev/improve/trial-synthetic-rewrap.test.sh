#!/usr/bin/env bash
# Tests of trial_synthetic_rewrap in scripts/release/trial-synthetic-rewrap.sh: the re-wrap of a seed's synthetic pages
# into a trial copy, the seed left unchanged, the failures that stop the trial, and the side's refusal of
# --rewrap-synthetic without --seed-home. A stub stands in for `charliebot artifact wrap`: it writes the genre and the
# fragment it is given, so each case checks the body that the module hands to the wrap. The whole serve trial that runs
# the re-wrap is not run here; the side refusal case stops before any trial starts.
#
#   dev/improve/trial-synthetic-rewrap.test.sh
set -uo pipefail

TEST_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
REPO_ROOT=$(cd -- "$TEST_DIR/../.." && pwd)
REWRAP_MODULE="$REPO_ROOT/scripts/release/trial-synthetic-rewrap.sh"
ROOT=$(mktemp -d)
trap 'rm -rf -- "$ROOT"' EXIT

failures=0
pass() { printf 'PASS %s\n' "$1"; }
fail() {
  printf 'FAIL %s\n' "$1" >&2
  failures=$((failures + 1))
}
# expect <name> <expected> <actual>
expect() {
  if [[ $2 == "$3" ]]; then pass "$1"; else fail "$1: expected $2, got $3"; fi
}
# expect_in_stdout <name> <needle>: the last run's stdout holds the needle as a fixed string.
expect_in_stdout() {
  if grep -qF -- "$2" "$ROOT/stdout"; then pass "$1"; else fail "$1: stdout was: $(cat "$ROOT/stdout")"; fi
}
# expect_in_stderr <name> <needle>: the last run's stderr holds the needle as a fixed string.
expect_in_stderr() {
  if grep -qF -- "$2" "$ROOT/stderr"; then pass "$1"; else fail "$1: stderr was: $(cat "$ROOT/stderr")"; fi
}
# expect_copy <name> <genre> <body> <copy>: the copy is exactly the wrap stub's output for that genre and body.
expect_copy() {
  printf 'WRAP genre=%s\n%s' "$2" "$3" >"$ROOT/expected"
  if cmp -s -- "$ROOT/expected" "$4"; then pass "$1"; else fail "$1: $4 holds: $(cat -- "$4")"; fi
}
# expect_same <name> <seed file> <copy>: the copy is byte-identical to the seed file.
expect_same() {
  if cmp -s -- "$2" "$3"; then pass "$1"; else fail "$1: $3 differs from $2"; fi
}

# The wrap stub checks the argument shape that the module passes. With STUB_WRAP_FAIL set it fails with that message.
# Otherwise it writes the genre and the fragment file to the output path.
mkdir -p -- "$ROOT/wrap"
WRAP_CLI="$ROOT/wrap/charliebot"
cat >"$WRAP_CLI" <<'STUB'
#!/bin/sh
if [ "$1" != artifact ] || [ "$2" != wrap ] || [ "$4" != --genre ] ||
  [ "$6" != --output ] || [ "$8" != --no-math ]; then
  printf 'wrap stub: unexpected arguments: %s\n' "$*" >&2
  exit 64
fi
if [ -n "${STUB_WRAP_FAIL:-}" ]; then
  printf '%s\n' "$STUB_WRAP_FAIL" >&2
  exit 1
fi
mkdir -p -- "$(dirname -- "$7")"
{
  printf 'WRAP genre=%s\n' "$5"
  cat -- "$3"
} >"$7"
STUB
chmod 755 -- "$WRAP_CLI"

# seed_page <file> <body>: writes a seed page with a template head and the body text inside its body tag. The page keeps
# a fixed modification time, as the seed copy's pages do, so the mtime case can tell a kept time from a new one.
seed_page() {
  mkdir -p -- "$(dirname -- "$1")"
  {
    printf '<!doctype html>\n<html>\n<head><title>seed</title></head>\n'
    printf '<body class="seed">\n%s\n</body>\n</html>\n' "$2"
  } >"$1"
  touch -d '2001-02-03 04:05:06 UTC' -- "$1"
}

# run_rewrap <seed> <sessions>: runs the module's function in a subshell against the wrap stub and sets rc. The stdout
# and stderr of the run go to $ROOT/stdout and $ROOT/stderr.
run_rewrap() {
  rc=0
  bash -c 'source "$1"; trial_synthetic_rewrap "$2" "$3" "$4" "$5"' _ "$REWRAP_MODULE" "$1" "$2" "$WRAP_CLI" \
    "$ROOT/fragment" >"$ROOT/stdout" 2>"$ROOT/stderr" || rc=$?
}

# seed_digest: the content of every file under the seed, for the check that the re-wrap leaves the seed unchanged.
seed_digest() {
  find "$SEED" -type f -exec sha256sum {} + | sort
}

echo '== trial_synthetic_rewrap: the re-wrap of a seed'

EXPLAIN_BODY=$'<p>explain one</p>\n<p>second line</p>'
PLAN_BODY='<p>plan one</p>'
PLAN2_BODY='<p>plan two, a later lineage</p>'
UNDERSTANDING_BODY='<p>understanding two</p>'
SITREP_BODY='<p>sitrep three</p>'
DEBUG_BODY='<p>debug four</p>'
NOTES_BODY='<p>notes six, not synthetic</p>'

SEED="$ROOT/seed"
seed_page "$SEED/s1/artifacts/explain_one.html" "$EXPLAIN_BODY"
seed_page "$SEED/s1/artifacts/plan_slug_v1.html" "$PLAN_BODY"
seed_page "$SEED/s1/artifacts/plan2_slug_v1.html" "$PLAN2_BODY"
seed_page "$SEED/s2/artifacts/understanding_two.html" "$UNDERSTANDING_BODY"
seed_page "$SEED/s2/artifacts/sitrep_three.html" "$SITREP_BODY"
seed_page "$SEED/s2/artifacts/debug_four.html" "$DEBUG_BODY"
seed_page "$SEED/s2/artifacts/notes_six.html" "$NOTES_BODY"
mkdir -p -- "$SEED/s2/data"
printf 'a\n' >"$SEED/s2/data/chat_events.jsonl"

# The trial copy takes the seed's files with their modification times, as copy_seed_sessions does.
TRIAL="$ROOT/trial"
mkdir -p -- "$TRIAL/sessions"
cp -a -- "$SEED/." "$TRIAL/sessions/"

seed_before=$(seed_digest)
run_rewrap "$SEED" "$TRIAL/sessions"
expect "a seed with synthetic pages re-wraps exits 0" 0 "$rc"
expect "the re-wrap prints the count of pages it re-wrapped" \
  "SERVE rewrap synthetic=6 from=$SEED" "$(cat "$ROOT/stdout")"
expect "the shared seed keeps every file unchanged" "$seed_before" "$(seed_digest)"

expect_copy "an explain page re-wraps as explain, with its body" explain "$EXPLAIN_BODY" \
  "$TRIAL/sessions/s1/artifacts/explain_one.html"
expect_copy "a plan page re-wraps as the plan genre" plan "$PLAN_BODY" \
  "$TRIAL/sessions/s1/artifacts/plan_slug_v1.html"
expect_copy "a later plan lineage re-wraps as the plan genre" plan "$PLAN2_BODY" \
  "$TRIAL/sessions/s1/artifacts/plan2_slug_v1.html"
expect_copy "an understanding page re-wraps as understanding" understanding "$UNDERSTANDING_BODY" \
  "$TRIAL/sessions/s2/artifacts/understanding_two.html"
expect_copy "a sitrep page re-wraps as sitrep" sitrep "$SITREP_BODY" \
  "$TRIAL/sessions/s2/artifacts/sitrep_three.html"
expect_copy "a debug page re-wraps as debug" debug "$DEBUG_BODY" \
  "$TRIAL/sessions/s2/artifacts/debug_four.html"

expect_same "a page of another name stays as the seed copy has it" \
  "$SEED/s2/artifacts/notes_six.html" "$TRIAL/sessions/s2/artifacts/notes_six.html"
expect_same "a session file outside the artifacts stays as the seed copy has it" \
  "$SEED/s2/data/chat_events.jsonl" "$TRIAL/sessions/s2/data/chat_events.jsonl"

for rel in s1/artifacts/explain_one.html s1/artifacts/plan_slug_v1.html s1/artifacts/plan2_slug_v1.html \
  s2/artifacts/understanding_two.html s2/artifacts/sitrep_three.html s2/artifacts/debug_four.html; do
  expect "$rel keeps the seed's modification time" \
    "$(stat -c %Y -- "$SEED/$rel")" "$(stat -c %Y -- "$TRIAL/sessions/$rel")"
done

echo '== trial_synthetic_rewrap: the failures that stop the trial'

# A page without its closing body tag cannot be split into its body, so the re-wrap fails at that page.
BROKEN="$ROOT/broken"
mkdir -p -- "$BROKEN/s1/artifacts"
printf '<html>\n<body>\n<p>open</p>\n' >"$BROKEN/s1/artifacts/explain_open.html"
run_rewrap "$BROKEN" "$ROOT/broken-sessions"
expect "a seed page without a closing body tag fails the re-wrap" 1 "$rc"
expect_in_stdout "the failure names the page" \
  "FAIL serve Rewrap: the seed page s1/artifacts/explain_open.html has no <body> or no </body> tag"

# A wrap that fails stops the re-wrap at that page, and its message travels to the failure as the cause.
export STUB_WRAP_FAIL='wrap stub: refused the fragment'
run_rewrap "$SEED" "$ROOT/fail-sessions"
unset STUB_WRAP_FAIL
expect "a wrap that fails fails the re-wrap" 1 "$rc"
expect_in_stdout "the failure names the page that did not re-wrap" \
  "FAIL serve Rewrap: the page s1/artifacts/explain_one.html did not re-wrap"
expect_in_stdout "the failure carries the wrap's message as its cause" \
  "CAUSE serve: wrap stub: refused the fragment"

# A seed with no page of a synthetic genre fails the re-wrap, so no trial serves an unwrapped copy as if it were
# re-wrapped. The waiting page is not a synthetic genre: the mock home writes no waiting pages.
NONE="$ROOT/none"
seed_page "$NONE/s1/artifacts/notes_only.html" "$NOTES_BODY"
seed_page "$NONE/s1/artifacts/waiting_gate.html" "$NOTES_BODY"
run_rewrap "$NONE" "$ROOT/none-sessions"
expect "a seed with no synthetic page fails the re-wrap" 1 "$rc"
expect_in_stdout "the failure names the seed with no synthetic page" \
  "FAIL serve Rewrap: $NONE holds no synthetic artifact page"

echo '== trial-side.sh: --rewrap-synthetic without --seed-home'

# The side refuses the flag before it writes a record or takes the lock. Its IMPROVE_MOCK_HOME refusal is not set here.
SIDE_HOME="$ROOT/side-home"
SIDE_EVIDENCE="$ROOT/side-evidence"
mkdir -p -- "$SIDE_HOME" "$SIDE_EVIDENCE"
rc=0
env -u IMPROVE_MOCK_HOME HOME="$SIDE_HOME" IMPROVE_DIRECTION=ux IMPROVE_TRIAL_USE_LOCK=0 \
  IMPROVE_KIT_DIR="$ROOT/side-kit" CHARLIEBOT_REPO_ROOT="$ROOT/side-repo" IMPROVE_SCRATCH_ROOT="$ROOT/side-scratch" \
  CHARLIEBOT_RELEASE_RUN_DIR="$SIDE_EVIDENCE" TMPDIR="$ROOT" \
  bash "$TEST_DIR/trial-side.sh" --serve --rewrap-synthetic 0123456789abcdef0123456789abcdef01234567 \
  "$ROOT/side-binary" -- true >"$ROOT/stdout" 2>"$ROOT/stderr" || rc=$?
expect "a serve side with --rewrap-synthetic and no --seed-home exits 2" 2 "$rc"
expect_in_stderr "the refusal names the flag" "--rewrap-synthetic"
expect_in_stderr "the refusal says --seed-home is not given" "--seed-home is not given"
expect "the refused side writes no record" "" "$(ls -A -- "$SIDE_EVIDENCE")"

if (( failures > 0 )); then
  printf 'trial-synthetic-rewrap tests: %s failed\n' "$failures" >&2
  exit 1
fi
echo 'trial-synthetic-rewrap tests: all passed'
