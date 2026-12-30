#!/usr/bin/env bash
# The remote runner's check for the improve loop's tests that need a scope from the user service manager.
# dev/remote-run/module-checks.sh runs it on the tree before each sync. It exits 4, which reports that need
# (REMOTE_RUN_USER_MANAGER_STATUS in module-checks.sh), for two commands, and passes every other command:
#
# - a cargo test or cargo nextest run that includes ignored tests and can select the improve_remote test binary of a
#   tree that has it: it names improve_remote, or it names no --test target and does not limit itself to packages other
#   than charliebot-script-tests. -p, --package and --exclude limit it, and so do nextest filters when each one is a
#   union of package(=<name>) terms that leaves out charliebot-script-tests;
# - a run of dev/improve/round-memory.test.sh.
#
# A cargo command is read from the command's words, and from each word that is a shell script with cargo in it, such as
# the one after `bash -c`. There a quoted filter is judged before the script is split, since it holds parentheses and
# may hold `|`.
#
#   remote-run-check.sh <sync root> <tree commit> <working dir> <command> [args...]
set -euo pipefail

readonly NEEDS_USER_MANAGER=4
readonly TEST_PACKAGE=charliebot-script-tests
readonly TEST_BINARY=improve_remote
readonly PACKAGE_TERM='package\(=[A-Za-z0-9_-]+\)'
readonly UNION='([[:space:]]*[|+][[:space:]]*|[[:space:]]+or[[:space:]]+)'
readonly PACKAGE_UNION="^[[:space:]]*$PACKAGE_TERM($UNION$PACKAGE_TERM)*[[:space:]]*\$"
# A filter option with a quoted value that ends its word: the option, the quoted value, the character after it.
readonly QUOTED_FILTER="((-E|--filterset|--filter-expr)(=|[[:blank:]]*))('[^']*'|\"[^\"]*\")([[:space:];&|)]|\$)"
# What a quoted filter becomes in a script word.
readonly LIMITED_FILTER=--charliebot-limited-filter
readonly OTHER_FILTER=--charliebot-other-filter

root=$1
working_dir=$3
shift 3

# Whether a nextest filter is a union of package terms that leaves out the test package.
limits_to_other_packages() {
  [[ $1 =~ $PACKAGE_UNION && $1 != *"=$TEST_PACKAGE)"* ]]
}

# Set `masked` to a script with each quoted filter replaced by the word for its verdict. A quoted value with cargo in it
# may be a shell script, so it stays.
mask_filters() {
  local rest=$1 match option value after
  masked=''
  while [[ $rest =~ $QUOTED_FILTER ]]; do
    match=${BASH_REMATCH[0]} option=${BASH_REMATCH[1]} value=${BASH_REMATCH[4]} after=${BASH_REMATCH[5]}
    masked+=${rest%%"$match"*}
    rest=${rest#*"$match"}
    if [[ $value == *cargo[[:space:]]* ]]; then
      masked+=$option
      rest=$value$after$rest
    elif limits_to_other_packages "${value:1:-1}"; then
      masked+=" $LIMITED_FILTER$after"
    else
      masked+=" $OTHER_FILTER$after"
    fi
  done
  masked+=$rest
}

# Whether the words of one simple command are a cargo test run that needs the user manager.
needs_user_manager() {
  local -a words=("$@") targets=() packages=()
  local index word filter subcommand='' ignored=0 named=0 workspace=0 limited=0 other=0
  for (( index = 0; index < ${#words[@]}; index++ )); do
    case ${words[index]##*/} in
      cargo|cargo-slot.sh) break ;;
    esac
  done
  for (( index++; index < ${#words[@]}; index++ )); do
    if [[ ${words[index]} != [-+]* ]]; then
      subcommand=${words[index]}
      break
    fi
  done
  [[ $subcommand == test || $subcommand == t || $subcommand == nextest ]] || return 1
  [[ "${words[*]:index}" == *"$TEST_BINARY"* ]] && named=1
  for (( index++; index < ${#words[@]}; index++ )); do
    word=${words[index]}
    case $word in
      --ignored|--include-ignored|--run-ignored|--run-ignored=*) ignored=1 ;;
      --workspace|--all) workspace=1 ;;
      --test) targets+=("${words[++index]-}") ;;
      --test=*) targets+=("${word#*=}") ;;
      -p|--package) packages+=("${words[++index]-}") ;;
      --package=*) packages+=("${word#*=}") ;;
      -p?*) packages+=("${word#-p}") ;;
      --exclude) [[ ${words[++index]-} == "$TEST_PACKAGE" ]] && return 1 ;;
      --exclude="$TEST_PACKAGE") return 1 ;;
      "$LIMITED_FILTER") limited=1 ;;
      "$OTHER_FILTER") other=1 ;;
      -E|--filterset|--filter-expr|-E?*|--filterset=*|--filter-expr=*)
        case $word in
          -E|--filterset|--filter-expr) filter=${words[++index]-} ;;
          --*) filter=${word#*=} ;;
          *) filter=${word#-E} filter=${filter#=} ;;
        esac
        if limits_to_other_packages "$filter"; then limited=1; else other=1; fi
        ;;
      # -E behind other short flags, such as -vE.
      -[!-]*E*) other=1 ;;
    esac
  done
  (( ignored )) || return 1
  (( named )) && return 0
  (( ${#targets[@]} == 0 )) || return 1
  # Several filters are a union.
  [[ $subcommand == nextest ]] && (( limited && ! other )) && return 1
  (( workspace || ${#packages[@]} == 0 )) && return 0
  for word in "${packages[@]}"; do
    [[ ${word%@*} == "$TEST_PACKAGE" ]] && return 0
  done
  return 1
}

for argument in "$@"; do
  if [[ $argument == /* ]]; then
    candidate=$argument
  else
    candidate=$root/$working_dir/$argument
  fi
  resolved=$(realpath -m -- "$candidate")
  case $resolved in
    */dev/improve/round-memory.test.sh) exit "$NEEDS_USER_MANAGER" ;;
  esac
done

if [[ ! -d $root/rust/crates/app/script-tests/tests/$TEST_BINARY ]]; then
  exit 0
fi
# The command's own words are one simple command. A script word holds several: one per line, ; && || or |.
scripts=()
for argument in "$@"; do
  if [[ $argument == *[[:space:]]* && $argument == *cargo* ]]; then
    scripts+=("$argument")
  fi
done
# A filter argument can itself contain spaces and the word cargo. Keep it in the command too.
if needs_user_manager "$@"; then
  exit "$NEEDS_USER_MANAGER"
fi
for script in "${scripts[@]}"; do
  mask_filters "${script//\\$'\n'/ }"
  script=$masked
  script=${script//[\"\'()]/ }
  script=${script//&&/$'\n'}
  script=${script//[;|]/$'\n'}
  while read -r -a words; do
    if needs_user_manager "${words[@]}"; then
      exit "$NEEDS_USER_MANAGER"
    fi
  done <<<"$script"
done
