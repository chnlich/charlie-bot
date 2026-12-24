#!/usr/bin/env bash
# The skill-path guard: rule text and code name a skill (`skill plan-approval`, `skill writing-style, genre code`), so
# a skill loads when needed. It fails with `file:line` and the name to write when:
#   - a .md or .html file under prompts/, skills/ or dev/improve/, or AGENTS.md, holds `skills/<name>/<file>` with a
#     concrete name (a placeholder such as `skills/<name>/SKILL.md` passes);
#   - non-test Rust code holds a home-rooted skill file path such as `~/.claude/skills/<name>/<file>`;
#   - non-test Rust prints `skills/<name>/<file>` inside a longer string, as a help text or a refusal message does.
#     A string literal that is the path alone is a path the code opens (a root joins it), so it passes; the scan
#     blanks comments and leaves test code out, so neither reaches the match.
# A path that code itself opens, relative to the served tree, passes. CI runs it through dev/check-static.sh; run it by
# hand from anywhere inside the checkout. With --self-test, it also proves on a synthetic tree that it fails one added
# path of each kind. Usage: dev/check-skill-paths.sh [--self-test]
set -euo pipefail

scan=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)/improve/rust-production-scan.mjs

# One path segment of a concrete skill name or file: a placeholder starts with `<`, `{` or `$`.
segment='[A-Za-z0-9_][A-Za-z0-9_.-]*'
# The skill name and the file under it, such as `name/SKILL.md` or `writing-style/genres/code.md`.
skill_file="$segment(/$segment)+"
text_path="(^|[^A-Za-z0-9_-])skills/$skill_file"
rust_path="(~|\\\$HOME|\\\$\{HOME\})/(\.claude|\.agents|\{[^}]*\})/skills/$skill_file"

# Print one finding for each path that <pattern> matches in the `file:line:text` lines on stdin.
report() {  # <pattern>
  PATTERN="$1" LC_ALL=C awk '
    {
      split($0, at, ":")
      text = substr($0, length(at[1]) + length(at[2]) + 3)
      while (match(text, ENVIRON["PATTERN"])) {
        path = substr(text, RSTART, RLENGTH)
        text = substr(text, RSTART + RLENGTH)
        sub(/^.*skills\//, "", path)
        sub(/\.+$/, "", path)
        parts = split(path, part, "/")
        name = "skill " part[1]
        if (part[1] == "writing-style" && part[2] == "genres" && parts > 2) {
          genre = part[3]
          sub(/\.md$/, "", genre)
          name = name ", genre " genre
        }
        printf "%s:%s: names a skill file path; write `%s`\n", at[1], at[2], name
      }
    }'
}

# Print one finding for each repo-relative `skills/<name>/<file>` that printed Rust text carries: a match with text
# around it inside its string. A string literal that is the path alone — the quote touches both ends — is a path the
# code opens, so it passes. The match needs the same left boundary as `text_path`; the scan's `file:line:text` lines
# give the text after the second colon.
printed_paths() {
  PATTERN="skills/$skill_file" LC_ALL=C awk '
    {
      split($0, at, ":")
      text = substr($0, length(at[1]) + length(at[2]) + 3)
      rest = text
      base = 0
      while (match(rest, ENVIRON["PATTERN"])) {
        start = base + RSTART
        span = RLENGTH
        before = start > 1 ? substr(text, start - 1, 1) : ""
        after = substr(text, start + span, 1)
        path = substr(text, start, span)
        base += RSTART + span - 1
        rest = substr(rest, RSTART + span)
        boundary = before !~ /[A-Za-z0-9_-]/
        literal = before == "\"" && after == "\""
        if (boundary && !literal) {
          sub(/^skills\//, "", path)
          sub(/\.+$/, "", path)
          parts = split(path, part, "/")
          name = "skill " part[1]
          if (part[1] == "writing-style" && part[2] == "genres" && parts > 2) {
            genre = part[3]
            sub(/\.md$/, "", genre)
            name = name ", genre " genre
          }
          printf "%s:%s: names a skill file path; write `%s`\n", at[1], at[2], name
        }
      }
    }'
}

# Check the git checkout at the current directory. Return 1 after printing every finding.
check_tree() {
  local texts rust findings printed home_rooted
  texts=$(git ls-files -- AGENTS.md prompts skills dev/improve | { grep -E '(^AGENTS\.md|\.(md|html))$' || true; })
  findings=$(
    if [[ -n $texts ]]; then
      xargs -d '\n' grep -HnE -- "$text_path" <<< "$texts" /dev/null | report "$text_path" || true
    fi
  )
  if [[ -n $(git ls-files -- '*.rs') ]]; then
    # The scan yields production lines alone, each comment blanked to spaces; a comment holds no string.
    rust=$(node "$scan" --blank-comments . 2> /dev/null) || { node "$scan" --blank-comments . > /dev/null; return 1; }
    home_rooted=$(grep -E -- "$rust_path" <<< "$rust" || true)
    if [[ -n $home_rooted ]]; then
      findings+=${findings:+$'\n'}$(report "$rust_path" <<< "$home_rooted")
    fi
    printed=$({ grep -E -- "$text_path" <<< "$rust" || true; } | printed_paths)
    if [[ -n $printed ]]; then
      findings+=${findings:+$'\n'}$printed
    fi
  fi
  [[ -z $findings ]] && return 0
  printf '%s\n' "$findings" >&2
  return 1
}

# Prove the guard on a synthetic tree: the allowed forms pass, and one added path of each kind fails with its name.
self_test() {
  self_test_dir=$(mktemp -d)
  trap 'rm -rf "$self_test_dir"' EXIT
  cd -- "$self_test_dir"
  git init -q
  mkdir -p prompts skills/demo src
  printf 'Use skill demo. New skills go in skills/<name>/SKILL.md.\n' > prompts/rule.md
  printf '[notes](notes.md)\n' > skills/demo/SKILL.md
  printf '%s\n' '// ~/.claude/skills/demo/SKILL.md' 'const FILE: &str = "skills/demo/SKILL.md";' \
    '#[cfg(test)]' 'mod tests {' '  const HOME: &str = "~/.claude/skills/demo/SKILL.md";' '}' > src/lib.rs
  git add -A

  expect 'the allowed forms pass' 0 '' || return 1
  printf '%s\n' 'const TRAIL: &str = "ok"; // skills/demo/SKILL.md' \
    '/* skills/demo/SKILL.md' '   and ~/.claude/skills/demo/SKILL.md' '*/' \
    'const BLK: &str = "x"; /* trailing block */' >> src/lib.rs
  expect 'paths in trailing and block comments pass' 0 '' || return 1
  git checkout -q -- src/lib.rs
  printf 'Read `skills/writing-style/genres/code.md`.\n' >> prompts/rule.md
  expect 'a path in rule text fails' 1 'prompts/rule.md:2: names a skill file path; write `skill writing-style, genre code`' ||
    return 1
  git checkout -q -- prompts/rule.md
  printf 'const BAD: &str = "~/.agents/skills/demo/SKILL.md";\n' >> src/lib.rs
  expect 'a home-rooted path in code fails' 1 'src/lib.rs:7: names a skill file path; write `skill demo`' || return 1
  git checkout -q -- src/lib.rs
  printf 'const HELP: &str = r#"See skills/demo/SKILL.md for the contract."#;\n' >> src/lib.rs
  expect 'a repo-relative path in printed Rust text fails' 1 \
    'src/lib.rs:7: names a skill file path; write `skill demo`' || return 1
  git checkout -q -- src/lib.rs
  printf 'const MSG: &str = "see https://example.com/skills/demo/SKILL.md for details";\n' >> src/lib.rs
  expect 'a path after a URL in a string fails' 1 \
    'src/lib.rs:7: names a skill file path; write `skill demo`' || return 1
  git checkout -q -- src/lib.rs
  printf '%s\n' 'const MSG: &str = "first' '// skills/demo/SKILL.md' 'end";' >> src/lib.rs
  expect 'a path on a multiline string continuation fails' 1 \
    'src/lib.rs:8: names a skill file path; write `skill demo`' || return 1
}

# Compare the check's exit status, and the text it prints, with what the case expects.
expect() {  # <label> <wanted status: 0 or 1> <needle, empty for none>
  local label=$1 wanted=$2 needle=$3 got=0 out
  out=$(check_tree 2>&1) || got=$?
  if [[ $got -ne $wanted ]] || { [[ -n $needle ]] && ! grep -qF -- "$needle" <<< "$out"; }; then
    printf 'self-test FAILED: %s (exit %s, wanted %s, needle %s)\n%s\n' "$label" "$got" "$wanted" "$needle" "$out" >&2
    return 1
  fi
  printf 'self-test ok: %s\n' "$label"
}

case "${1:-}" in
  '')
    cd -- "$(git rev-parse --show-toplevel)"
    check_tree
    ;;
  --self-test) self_test ;;
  *)
    printf 'usage: dev/check-skill-paths.sh [--self-test]\n' >&2
    exit 2
    ;;
esac
