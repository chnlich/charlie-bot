#!/usr/bin/env bash
# The settled items of a round's dispatch note: the one section that the note may hold under the heading
# `### Settled items`. remote-launch.sh sources this module, reads the round's prompt with it and sends the section with
# the launch as settled.md. review-task.sh copies that section into every review the round starts.
#
#   settled_items_section <prompt file>
#
# The section runs from its heading to the next heading of any level, or to the end of the prompt. It prints the heading
# and the section's lines up to its last non-blank line, and prints nothing when the prompt holds no such heading. It
# fails with exit 1, naming the reason on stderr, when the prompt holds more than one such heading, or when the section
# names no item. The module does not parse markdown: a heading inside a fenced code block counts as a heading.
#
# The heading is the contract that landing.md states to the round.
readonly SETTLED_ITEMS_HEADING='### Settled items'

settled_items_section() {  # <prompt file>
  local prompt=$1 headings status=0
  headings=$(grep -cFx -- "$SETTLED_ITEMS_HEADING" "$prompt") || status=$?
  # grep exits 1 when no line matches, and 2 on an error it has already printed.
  (( status <= 1 )) || return 1
  if (( headings == 0 )); then
    return 0
  fi
  if (( headings > 1 )); then
    printf 'the prompt holds %s "%s" sections; a dispatch note holds one\n' "$headings" "$SETTLED_ITEMS_HEADING" >&2
    return 1
  fi
  awk -v heading="$SETTLED_ITEMS_HEADING" '
    $0 == heading { inside = 1; print; next }
    inside && /^#+[[:space:]]/ { exit }
    inside && /[^[:space:]]/ {
      for (; pending > 0; pending--) print ""
      print
      items++
      next
    }
    inside { pending++ }
    END {
      if (items == 0) {
        print "the settled items section names no item" > "/dev/stderr"
        exit 1
      }
    }
  ' "$prompt"
}
