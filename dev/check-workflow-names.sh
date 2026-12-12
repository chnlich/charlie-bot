#!/usr/bin/env bash
# The workflow-name guard: fail when two workflow files declare the same `name:`. CI runs it in the frontend-test job,
# before the installs; run it by hand from anywhere inside the checkout. With --self-test, it also proves on fixtures
# that the guard fails two equal names (one of them quoted) and passes distinct ones.
#
# A reader that selects a run by workflow display name cannot tell two workflows apart when they share one, so each
# reader selects by file name, as `gh run list --workflow ci.yml` does. This guard keeps the display names distinct.
# A file that declares no `name:` line, or an empty one, has no display name to share, so it is not compared.
#
# Usage: dev/check-workflow-names.sh [WORKFLOWS_DIR]   (default: .github/workflows of this checkout)
set -euo pipefail

# Print one tab-separated line per workflow file in <dir> that declares a name: the name, then the file's path.
declared_names() {  # <dir>
  local file line name
  for file in "$1"/*.yml "$1"/*.yaml; do
    [[ -f "$file" ]] || continue
    line=$(grep -m1 '^name:' "$file" || true)
    [[ -n "$line" ]] || continue
    name=${line#name:}
    name=${name#"${name%%[![:space:]]*}"}
    name=${name%"${name##*[![:space:]]}"}
    case "$name" in
      \"*\" | \'*\') name=${name:1:-1} ;;
    esac
    [[ -n "$name" ]] || continue
    printf '%s\t%s\n' "$name" "$file"
  done
}

# Print one line for each name that two or more workflow files in <dir> declare, naming those files; print nothing when
# every declared name is distinct.
shared_names() {  # <dir>
  declared_names "$1" | sort -t $'\t' -k1,1 | awk -F '\t' '
    function report() {
      if (count > 1) printf "workflow-name guard: workflow name \"%s\" is declared by %s\n", name, files
    }
    $1 != name { report(); name = $1; files = $2; count = 1; next }
    { files = files ", " $2; count++ }
    END { report() }
  '
}

# Prove on fixtures that the guard passes distinct names and fails two equal names, one of them quoted. The fixture
# directory is global so the EXIT trap, which runs after this function returns, still sees it.
self_test() {
  work=$(mktemp -d)
  trap 'rm -rf -- "$work"' EXIT
  mkdir "$work/distinct" "$work/equal"
  printf 'name: CI\non: push\njobs: {}\n' > "$work/distinct/ci.yml"
  printf 'name: PR body contract\non: pull_request\njobs: {}\n' > "$work/distinct/pr-body.yml"
  printf 'name: CI\non: push\njobs: {}\n' > "$work/equal/ci.yml"
  printf 'name: "CI"\non: pull_request\njobs: {}\n' > "$work/equal/pr-body.yml"

  if ! "$0" "$work/distinct" > /dev/null; then
    echo "workflow-name guard: self-test: distinct names were refused" >&2
    exit 1
  fi
  if "$0" "$work/equal" 2> "$work/stderr"; then
    echo "workflow-name guard: self-test: two equal names passed" >&2
    exit 1
  fi
  if ! grep -q 'workflow name "CI" is declared by' "$work/stderr"; then
    echo "workflow-name guard: self-test: the refusal does not name the shared name" >&2
    cat "$work/stderr" >&2
    exit 1
  fi
  echo "workflow-name guard: self-test passed"
}

if [[ "${1:-}" == --self-test ]]; then
  self_test
  exit 0
fi

dir=${1:-$(git rev-parse --show-toplevel)/.github/workflows}
if [[ ! -d "$dir" ]]; then
  printf 'workflow-name guard: no workflow directory %s\n' "$dir" >&2
  exit 2
fi

duplicates=$(shared_names "$dir")
if [[ -n "$duplicates" ]]; then
  printf '%s\n' "$duplicates" >&2
  exit 1
fi
echo "workflow-name guard: every workflow name in $dir is distinct"
