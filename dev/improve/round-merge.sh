# The round-merge switch: whether a round merges its own pull request, or the merge waits for a merge outside a round.
#
# The switch is ENABLE_ROUND_MERGE in a round's environment, and it is on by default. A direction turns it off with
# `enable_round_merge: false` in its cron task file. The launch reads that key (round_merge_from_setting) and ships the
# switch in its payload as the file enable-round-merge, which holds 1 or 0. The runner exports it to the round
# (round_merge_export), and github-post.sh pr-merge refuses a merge inside the round while it is off
# (round_merge_refuse). Outside a round the switch does nothing: merge-outside-round.sh is the merge path there.
#
# Sourced, not run: this file defines functions and runs nothing.

# round_merge_from_setting <value>: print the switch for a task file's enable_round_merge value, which is empty when the
# key is absent. An absent key and true print 1; false prints 0. Any other value returns 1, and the caller names it.
round_merge_from_setting() {
  case $1 in
    '' | true) printf '1' ;;
    false) printf '0' ;;
    *) return 1 ;;
  esac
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

# round_merge_refuse: exit 2 when a pr-merge inside a round finds the switch off, and name merge-outside-round.sh as the
# merge path. The switch is unset on 1; 0 and false turn it off; any other value refuses, so a bad value is named and
# nothing is merged. Outside a round this returns at once. It runs before any call to GitHub.
round_merge_refuse() {
  [[ -n ${IMPROVE_LAUNCH_DIR-} ]] || return 0
  case ${ENABLE_ROUND_MERGE-1} in
    1 | true) ;;
    0 | false)
      printf '%s\n' \
        'Refused pr-merge inside a round: round merges are off for this direction (ENABLE_ROUND_MERGE is 0 or false).' \
        'Merge the pull request outside a round with dev/improve/merge-outside-round.sh; nothing was merged and the' \
        'pull request stays open.' >&2
      exit 2
      ;;
    *)
      printf 'Refused pr-merge: ENABLE_ROUND_MERGE=%s is not 0, 1, false or true; nothing was merged.\n' \
        "$ENABLE_ROUND_MERGE" >&2
      exit 2
      ;;
  esac
}
