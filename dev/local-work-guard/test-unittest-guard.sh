#!/usr/bin/env bash
set -euo pipefail

guard_dir=$(cd -P -- "$(dirname -- "$0")" && pwd -P)
test_python=${UNITTEST_GUARD_TEST_PYTHON:-python3}
test_root=$(mktemp -d "${TMPDIR:-/tmp}/unittest-guard-test.XXXXXX")
trap 'rm -rf -- "$test_root"' EXIT

export PYTHONPATH="$guard_dir/python"

fail() {
  printf 'FAIL: %s\n' "$1" >&2
  exit 1
}

assert_refused() {
  local description=$1 status
  shift
  if "$test_python" "$@" > "$test_root/output" 2>&1; then
    fail "$description was allowed"
  else
    status=$?
  fi
  if (( status != 97 )); then
    fail "$description exited with $status instead of 97"
  fi
  if ! grep -Fq 'refused: python -m unittest compiles or runs tests on this host.' "$test_root/output"; then
    fail "$description did not print the unittest refusal"
  fi
}

assert_allowed() {
  local description=$1 status
  shift
  if "$test_python" "$@" > "$test_root/output" 2>&1; then
    :
  else
    status=$?
    fail "$description exited with $status"
  fi
}

assert_refused 'python -m unittest' -m unittest
assert_refused 'python -B -m unittest' -B -m unittest x
assert_refused 'python -W error -m unittest' -W error -m unittest x
assert_refused 'python -X dev -m unittest' -X dev -m unittest x
assert_refused 'python -R -m unittest' -R -m unittest x
assert_refused 'python -t -munittest' -t -munittest
assert_refused 'python -munittest' -munittest
assert_refused 'python -Bm unittest' -Bm unittest

assert_allowed 'python -c trailing arguments' -c 'print("ok")' probe -m unittest

cat > "$test_root/wrapper.py" <<'EOF'
import sys

assert sys.argv[1:] == ["remote", "--", "python3", "-m", "unittest", "x"]
EOF
assert_allowed 'Python script arguments' "$test_root/wrapper.py" remote -- python3 -m unittest x
assert_allowed 'python -m json.tool --help' -m json.tool --help

cat > "$test_root/check-option-values.py" <<'EOF'
import sitecustomize

cases = [
    (["python3", "-W", "-m", "unittest"], False),
    (["python3", "-X", "-m", "unittest"], False),
    (["python3", "--check-hash-based-pycs", "-m", "unittest"], False),
]
for argv, expected in cases:
  actual = sitecustomize.runs_unittest(argv)
  assert actual == expected, (argv, actual, expected)
EOF
assert_allowed 'option values that resemble module arguments' "$test_root/check-option-values.py"

printf 'All unittest guard checks passed.\n'
