#!/usr/bin/env bash
# Runs the settled items path against synthetic dispatch notes: settled_items_section reads the round's prompt, the way
# remote-launch.sh does, and review-task.sh writes each review's task file from the launch directory that holds the
# section. Each case makes its prompts and launch directories under one temporary directory, which the script deletes
# on exit.
#
#   dev/improve/review-task.test.sh
set -euo pipefail

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
source "$SCRIPT_DIR/settled-items.sh"
BUILDER=$SCRIPT_DIR/review-task.sh
PROMPT=$SCRIPT_DIR/code_review_prompt.md

TMP_ROOT=$(mktemp -d)
trap 'rm -rf -- "$TMP_ROOT"' EXIT

die() {
  printf 'review-task test: %s\n' "$*" >&2
  exit 1
}

# A dispatch note's prompt with the settled items section, followed by the next worker section.
note_with_section() {  # <file>
  cat >"$1" <<'EOF'
Synthetic round prompt.

## Session note

The ux line settled these items; the reviews must not raise them again.

### Settled items

- The transient toast overlap ruled acceptable for #5750, #5754 and #5766.

- The toast stack shows two lines on a 900 px window: accepted.

## Iteration Reports
EOF
}

# A prompt whose session note names no settled items.
note_without_section() {  # <file>
  cat >"$1" <<'EOF'
Synthetic round prompt.

## Session note

The ux line settled nothing this round.

## Iteration Reports
EOF
}

# The launcher's step 4: the section goes to the launch's payload as settled.md, and an empty section is no file.
launch_from() {  # <prompt file> <launch directory>
  mkdir -p -- "$2"
  settled_items_section "$1" >"$2/settled.md"
  [[ -s $2/settled.md ]] || rm -f -- "$2/settled.md"
}

# The section as the module prints it: the heading, then the items, with no blank line after the last item.
SECTION='### Settled items

- The transient toast overlap ruled acceptable for #5750, #5754 and #5766.

- The toast stack shows two lines on a 900 px window: accepted.
'

expect_file() {  # <actual> <expected> <label>
  if ! cmp -s -- "$1" "$2"; then
    diff -u -- "$2" "$1" >&2 || true
    die "$3: $1 differs from the expected text"
  fi
}

# Case 1: a note with the section. Every review, the first and the rerun alike, holds the section verbatim.
case_dir=$TMP_ROOT/with-section
mkdir -p -- "$case_dir"
note_with_section "$case_dir/prompt.md"
launch_from "$case_dir/prompt.md" "$case_dir/launch"
[[ -e $case_dir/launch/settled.md ]] || die "a note with the section sent no settled.md"
expect_file "$case_dir/launch/settled.md" <(printf '%s' "$SECTION") "the launch's settled.md"

{ cat -- "$PROMPT"; printf '\n%s\n' "$SECTION"; printf 'PR: 7\n'; } >"$case_dir/expected-review.md"
IMPROVE_LAUNCH_DIR=$case_dir/launch "$BUILDER" "$case_dir/first.md" 7
expect_file "$case_dir/first.md" "$case_dir/expected-review.md" "the first review of a note with the section"
IMPROVE_LAUNCH_DIR=$case_dir/launch "$BUILDER" "$case_dir/rerun.md" 7
expect_file "$case_dir/rerun.md" "$case_dir/expected-review.md" "the rerun of a note with the section"

# Case 2: the evidence line sits between the section and the PR line, and the PR line stays last.
cat >"$case_dir/body.md" <<'EOF'
Demo: demo-home.png
- Before: `before.png`, after: evidence/after.png.
- Again: after.png
EOF
IMPROVE_LAUNCH_DIR=$case_dir/launch "$BUILDER" "$case_dir/evidence.md" 7 "$TMP_ROOT/evidence/20261129T0000Z" \
  "$case_dir/body.md"
{
  cat -- "$PROMPT"
  printf '\n%s\n' "$SECTION"
  printf 'EVIDENCE: %s\n' "$TMP_ROOT/evidence/20261129T0000Z"
  for image in after.png before.png demo-home.png; do
    printf 'IMAGE: %s/%s\n' "$TMP_ROOT/evidence/20261129T0000Z" "$image"
  done
  printf 'PR: 7\n'
} >"$case_dir/expected-evidence.md"
expect_file "$case_dir/evidence.md" "$case_dir/expected-evidence.md" "a review with screenshots and the section"

# A body that names no image adds no line.
printf 'No screenshots.\n' >"$case_dir/plain.md"
IMPROVE_LAUNCH_DIR=$case_dir/launch "$BUILDER" "$case_dir/no-image.md" 7 "$TMP_ROOT/evidence/x" "$case_dir/plain.md"
{ cat -- "$PROMPT"; printf '\n%s\n' "$SECTION"; printf 'EVIDENCE: %s\nPR: 7\n' "$TMP_ROOT/evidence/x"; } \
  >"$case_dir/expected-no-image.md"
expect_file "$case_dir/no-image.md" "$case_dir/expected-no-image.md" "a review of a body without an image"

# Case 3: a note without the section. The module prints nothing and sends no file, and the review file is the prompt
# with the PR line, as the round wrote it before the section existed.
case_dir=$TMP_ROOT/without-section
mkdir -p -- "$case_dir"
note_without_section "$case_dir/prompt.md"
launch_from "$case_dir/prompt.md" "$case_dir/launch"
[[ ! -e $case_dir/launch/settled.md ]] || die "a note without the section sent a settled.md"
{ cat -- "$PROMPT"; printf 'PR: 7\n'; } >"$case_dir/expected-review.md"
IMPROVE_LAUNCH_DIR=$case_dir/launch "$BUILDER" "$case_dir/review.md" 7
expect_file "$case_dir/review.md" "$case_dir/expected-review.md" "a review of a note without the section"

# Case 4: a note with two sections, or a section that names no item, stops the launch.
case_dir=$TMP_ROOT/refused
mkdir -p -- "$case_dir"
note_with_section "$case_dir/one.md"
cat -- "$case_dir/one.md" "$case_dir/one.md" >"$case_dir/two.md"
if settled_items_section "$case_dir/two.md" >"$case_dir/two.out" 2>"$case_dir/two.err"; then
  die "a note with two settled items sections was accepted"
fi
grep -qF 'holds 2' "$case_dir/two.err" || die "the two-section refusal names no count: $(cat "$case_dir/two.err")"
printf 'Synthetic round prompt.\n\n### Settled items\n\n## Iteration Reports\n' >"$case_dir/empty.md"
if settled_items_section "$case_dir/empty.md" >"$case_dir/empty.out" 2>"$case_dir/empty.err"; then
  die "a settled items section with no item was accepted"
fi
grep -qF 'names no item' "$case_dir/empty.err" || die "the empty refusal names no reason: $(cat "$case_dir/empty.err")"

# Case 5: a pull request number that is not a number stops the builder before it writes anything.
if IMPROVE_LAUNCH_DIR=$TMP_ROOT/without-section/launch "$BUILDER" "$TMP_ROOT/never.md" seven 2>/dev/null; then
  die "a non-numeric pull request number was accepted"
fi
[[ ! -e $TMP_ROOT/never.md ]] || die "the builder wrote a task file for a refused pull request number"

printf 'review-task tests: all cases pass\n'
