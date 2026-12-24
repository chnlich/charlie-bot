#!/usr/bin/env bash
# The remote runner's check for the improve loop's tests that need a scope from the user service manager.
# dev/remote-run/module-checks.sh runs it on the tree before each sync. It exits 4, which reports that need
# (REMOTE_RUN_USER_MANAGER_STATUS in module-checks.sh), for two commands, and passes every other command:
#
# - a cargo test or cargo nextest run that includes ignored tests and can select the improve_remote test binary of a
#   tree that has it: it names improve_remote, or it names no --test target and does not limit itself to packages other
#   than charliebot-script-tests;
# - a run of dev/improve/round-memory.test.sh.
#
# A cargo command is read from the command's words, and from each word that is a shell script with cargo in it, such as
# the one after `bash -c`.
#
#   remote-run-check.sh <sync root> <tree commit> <working dir> <command> [args...]
set -euo pipefail

readonly NEEDS_USER_MANAGER=4
readonly TEST_PACKAGE=charliebot-script-tests
readonly TEST_BINARY=improve_remote

root=$1
working_dir=$3
shift 3

# Whether the words of one simple command are a cargo test run that needs the user manager.
needs_user_manager() {
  local -a words=("$@") targets=() packages=()
  local index word subcommand='' ignored=0 named=0 workspace=0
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
    esac
  done
  (( ignored )) || return 1
  (( named )) && return 0
  (( ${#targets[@]} == 0 )) || return 1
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
command_words=()
scripts=()
for argument in "$@"; do
  if [[ $argument == *[[:space:]]* && $argument == *cargo* ]]; then
    scripts+=("$argument")
  else
    command_words+=("$argument")
  fi
done
if needs_user_manager "${command_words[@]}"; then
  exit "$NEEDS_USER_MANAGER"
fi
for script in "${scripts[@]}"; do
  script=${script//\\$'\n'/ }
  script=${script//[\"\'()]/ }
  script=${script//&&/$'\n'}
  script=${script//[;|]/$'\n'}
  while read -r -a words; do
    if needs_user_manager "${words[@]}"; then
      exit "$NEEDS_USER_MANAGER"
    fi
  done <<<"$script"
done
