# The round-merge switch: whether a round merges its own pull request, or the merge waits for a merge outside a round.
#
# The switch is ENABLE_ROUND_MERGE in a round's environment, and it is on by default. The kit's direction list
# round-merge-off.txt names each direction whose rounds merge outside the round, one name per line. The launch reads the
# direction's switch from that list (round_merge_switch) and ships it in its payload as the file enable-round-merge,
# which holds 1 or 0. The runner exports it to the round (round_merge_export), and github-post.sh pr-merge refuses a
# merge inside the round while it is off (round_merge_refuse). Outside a round the switch does nothing:
# merge-outside-round-fresh.sh is the merge path there.
#
# Sourced, not run: this file defines functions and runs nothing.

# round_merge_switch <direction> <list file>: print the direction's switch. The list names each direction whose round
# merges are off, one name per line; a direction the list does not name, or an empty list, prints 1. A list that is
# missing or unreadable returns 1, and the caller names it.
round_merge_switch() {
  [[ -r $2 ]] || return 1
  if grep -Fxq -- "$1" "$2"; then printf '0'; else printf '1'; fi
}

# round_merge_export <launch directory>: export ENABLE_ROUND_MERGE with the value that the launch wrote there.
# A file that is missing or holds another value returns 1. The readable check comes first: a `$(<file)` read of a
# missing file ends the shell under errexit before a `|| return` can run.
round_merge_export() {
  local file="$1/enable-round-merge" value
  [[ -r $file ]] || return 1
  value=$(<"$file")
  case $value in
    0 | 1) export ENABLE_ROUND_MERGE=$value ;;
    *) return 1 ;;
  esac
}

# round_merge_refuse: exit 2 when a pr-merge inside a round finds the switch off, and name
# merge-outside-round-fresh.sh as the merge path. An unset switch means 1; 0 and false turn it off; any other value
# refuses, so a bad value is named and nothing is merged. Outside a round this returns at once. It runs before any call
# to GitHub.
round_merge_refuse() {
  [[ -n ${IMPROVE_LAUNCH_DIR-} ]] || return 0
  case ${ENABLE_ROUND_MERGE-1} in
    1 | true) ;;
    0 | false)
      printf '%s\n' \
        'Refused pr-merge inside a round: round merges are off for this direction (ENABLE_ROUND_MERGE is 0 or false).' \
        'Merge the pull request outside a round with dev/improve/merge-outside-round-fresh.sh; nothing was merged and' \
        'the pull request stays open.' >&2
      exit 2
      ;;
    *)
      printf 'Refused pr-merge: ENABLE_ROUND_MERGE=%s is not 0, 1, false or true; nothing was merged.\n' \
        "$ENABLE_ROUND_MERGE" >&2
      exit 2
      ;;
  esac
}
