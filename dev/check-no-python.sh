#!/usr/bin/env bash
# The Python guard: fail on tracked files that bring Python back into the repository. CI runs it in the
# frontend-test job, before the installs, and dev/check-pre-land.sh runs it before a landing; both run it through
# dev/check-static.sh. Run it by hand from anywhere inside the checkout.
#
# Four categories fail:
# - a tracked .py file;
# - a python shebang, the first line of a tracked file;
# - a line in a shell script, a git hook or a CI configuration that names python;
# - a line in prompts, skills or docs that names python. Prose names the language with a capital P, so a lowercase
#   `python` marks a command.
set -euo pipefail

# The script's own text names python in its rules; it runs none, so the line scans skip its path.
SELF=dev/check-no-python.sh

# The lines that name this guard and run nothing else: the step table's list entry and case arm in dev/check-static.sh,
# and the CI step that runs the guard by name. Only those forms are exempt; a command beside them still fails.
GUARD_NAMING='^[[:space:]]*('
GUARD_NAMING+='check-no-python|check-no-python\)[[:space:]]+dev/check-no-python\.sh[[:space:]]*;;|'
GUARD_NAMING+='run:[[:space:]]*dev/check-static\.sh check-no-python'
GUARD_NAMING+=')[[:space:]]*$'

cd "$(git rev-parse --show-toplevel)"

status=0

# One entry per path whose lines stay, with the reason. Keep the list as short as the tree allows.
EXEMPT_PATHS=(
  'README.md' # quotes the emergency rollback command of the last Python-server commit; that script and its mode exist only there
  'prompts/task_base.md' # the recorded prompt snapshot asserts on this text byte for byte (tasks/tests/fixtures)
  'skills/cli-tool-traps/SKILL.md' # quotes a recorded runaway process's argv as the pgrep anchoring example
  'dev/remote-run/README.md' # the refused-toolchain list names the pytest and unittest entry forms it must name
  'dev/remote-run/common.sh' # reads the project's .venv interpreter and asks uv for the matching one on the build host
  'dev/remote-run/setup.sh' # installs the project's pinned CPython on the build host through uv
  'dev/local-work-guard/README.md' # the mechanism table names the python directory of the refusing hooks
  'dev/local-work-guard/test-prescreen-run.sh' # drives the guard's refused Python toolchain to prove the guard stops it
  'dev/local-work-guard/test-unittest-guard.sh' # drives the unittest guard with interpreter and script arguments
)

exempt() {
  local file=$1 known
  for known in "${EXEMPT_PATHS[@]}"; do
    [[ "$file" == "$known" ]] && return 0
  done
  return 1
}

# The local work guard's hooks are Python modules that an interpreter loads by path, so the guard can refuse Python
# runs with them. That directory is the one place a tracked .py file stands.
py_files=$(git ls-files '*.py' ':!dev/local-work-guard/python/')
if [[ -n "$py_files" ]]; then
  printf 'Python files:\n%s\n' "$py_files" >&2
  status=1
fi

# git grep narrows the candidates to text files that name python anywhere; the first-line test keeps the shebang
# category to actual shebangs.
rc=0
candidates=$(git grep -Il -E '^#!.*python' -- .) || rc=$?
if (( rc > 1 )); then exit "$rc"; fi
while IFS= read -r file; do
  [[ -n "$file" ]] || continue
  first_line=$(head -n 1 -- "$file")
  if [[ "$first_line" == '#!'*python* ]]; then
    printf 'Python shebang in %s: %s\n' "$file" "$first_line" >&2
    status=1
  fi
done <<< "$candidates"

# One git grep per category; each output line carries its path, so the exemption and self-path filters read the path
# off the line.
scan() {
  local label=$1; shift
  local rc=0 output line file
  output=$(git grep -nI -E '\bpython3?\b' -- "$@") || rc=$?
  if (( rc > 1 )); then exit "$rc"; fi
  local offending=()
  while IFS= read -r line; do
    [[ -n "$line" ]] || continue
    file=${line%%:*}
    content=${line#*:*:}
    [[ "$file" == "$SELF" ]] && continue
    [[ "$file" == dev/check-static.sh || "$file" == .github/workflows/ci.yml ]] &&
      [[ "$content" =~ $GUARD_NAMING ]] && continue
    exempt "$file" && continue
    offending+=("$line")
  done <<< "$output"
  if ((${#offending[@]} > 0)); then
    printf '%s:\n' "$label" >&2
    printf '  %s\n' "${offending[@]}" >&2
    status=1
  fi
}

scan 'Lines naming python in shell scripts, git hooks and CI configuration:' -- '*.sh' .github dev/git-hooks
scan 'Lines naming python in prompts, skills and docs:' -- prompts skills docs '*.md'

exit "$status"
