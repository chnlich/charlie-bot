#!/usr/bin/env bash
# The improve trial side record: the one module that writes it and reads it.
#
# dev/improve/trial-side.sh writes one record for each serve trial side, and github-post.sh checks the records that a
# pull request body cites. trial-side.sh's header lists the record's lines. Each record is a file that mktemp
# creates in the round's evidence directory, so a later side run never names the same file.
#
# side_record_check_body is the body's one citation check. It also checks the poor-network run lines of the body, which
# poor-network-run.sh defines.
#
# This file defines functions only, and it sources poor-network-run.sh. A caller sources it.

source "$(dirname -- "${BASH_SOURCE[0]}")/poor-network-run.sh"

# side_record_open <run dir> <commit>: create the side record and its output directory under the run directory, write
# the commit and output lines, and set SIDE_RECORD and SIDE_OUTPUT to their paths.
side_record_open() {
  local run_dir=$1 commit=$2 stamp
  stamp=$(date -u +%Y%m%dT%H%M%SZ)
  mkdir -p -- "$run_dir" || return 1
  SIDE_RECORD=$(mktemp "$run_dir/side-record-$stamp-XXXXXX") || return 1
  SIDE_OUTPUT=$(mktemp -d "$run_dir/side-output-$stamp-XXXXXX") || return 1
  printf 'commit=%s\noutput=%s\n' "$commit" "$SIDE_OUTPUT" >>"$SIDE_RECORD"
}

# side_record_take_binary <record> <binary>: append the sha256 of the server binary that the trial starts with.
side_record_take_binary() {
  local digest
  digest=$(sha256sum -- "$2") || return 1
  printf 'binary_sha256=%s\n' "${digest%% *}" >>"$1"
}

# side_record_take_ledger_weeks <record> <output>: append usage_ledger_weeks=<weeks> when the trial wrote its week shift
# to <output>/usage-ledger-weeks, which scripts/release/trial.sh does when the seed holds a usage ledger. A side whose
# seed holds none writes no such file, so its record gets no such field.
side_record_take_ledger_weeks() {
  local file="$2/usage-ledger-weeks" weeks
  [[ -e $file ]] || return 0
  weeks=$(<"$file") || return 1
  if [[ ! $weeks =~ ^-?[0-9]+$ ]]; then
    printf 'side record: the week shift in %s is not a whole number: %s\n' "$file" "$weeks" >&2
    return 1
  fi
  printf 'usage_ledger_weeks=%s\n' "$weeks" >>"$1"
}

# side_record_close <record> <exit status>: append the side's exit status, which ends the record.
side_record_close() {
  printf 'exit_status=%s\n' "$2" >>"$1"
}

# side_record_refuse <record name> <reason...>: print the refusal on stderr and return 1.
side_record_refuse() {
  local name=$1
  shift
  printf 'side record check: %s: %s\n' "$name" "$*" >&2
  return 1
}

# side_record_first_screen_verdict <output dir>: succeed when the directory holds a first-screen verdict, the timeline
# that ux-first-screen.mjs writes once the judge has a verdict for each window size (first-screen-verdict.mjs).
side_record_first_screen_verdict() {
  node "$(dirname -- "${BASH_SOURCE[0]}")/first-screen-verdict.mjs" "$1"
}

# side_record_check_one <evidence dir> <record name>: pass when the named record is complete. A complete record has one
# commit, one binary_sha256, an output directory that holds at least one entry, and an exit_status of 0. A first-screen
# side's record is complete at exit 1 too, when its output holds the verdict of each size: exit 1 is that side's
# finding. Its optional usage_ledger_weeks, when present, is a whole number.
side_record_check_one() {
  local dir=$1 name=$2 file key value output
  local -A field=()
  if [[ $name == */* || $name != side-record-* ]]; then
    printf 'side record check: a cited record is a side-record file name in the evidence directory: %s\n' "$name" >&2
    return 1
  fi
  file="$dir/$name"
  [[ -f $file ]] || { printf 'side record check: the cited side record is missing: %s\n' "$file" >&2; return 1; }
  while IFS='=' read -r key value; do
    case $key in
      commit | binary_sha256 | output | exit_status | usage_ledger_weeks) ;;
      *) side_record_refuse "$name" "a line is not a record field: $key" || return 1 ;;
    esac
    if [[ -n ${field[$key]+x} ]]; then
      side_record_refuse "$name" "the record holds $key twice" || return 1
    fi
    field[$key]=$value
  done <"$file"

  [[ ${field[commit]-} =~ ^[0-9a-f]{40}$ ]] \
    || { side_record_refuse "$name" "no full commit sha"; return 1; }
  [[ ${field[binary_sha256]-} =~ ^[0-9a-f]{64}$ ]] \
    || { side_record_refuse "$name" "no binary_sha256: the trial never took its server binary"; return 1; }
  output=${field[output]-}
  [[ -d $output ]] || { side_record_refuse "$name" "the raw output location is missing: ${output:-none}"; return 1; }
  [[ -n $(find "$output" -mindepth 1 -print -quit) ]] \
    || { side_record_refuse "$name" "the raw output location is empty: $output"; return 1; }
  [[ -n ${field[exit_status]+x} ]] || { side_record_refuse "$name" "no exit_status: the side did not end"; return 1; }
  if [[ ${field[exit_status]} == 1 ]]; then
    side_record_first_screen_verdict "$output" \
      || { side_record_refuse "$name" "the side exited 1 and its output holds no first-screen verdict"; return 1; }
  elif [[ ${field[exit_status]} != 0 ]]; then
    side_record_refuse "$name" "the side exited ${field[exit_status]}"
    return 1
  fi
  if [[ -n ${field[usage_ledger_weeks]+x} && ! ${field[usage_ledger_weeks]} =~ ^-?[0-9]+$ ]]; then
    side_record_refuse "$name" "the week shift is not a whole number: ${field[usage_ledger_weeks]}"
    return 1
  fi
  return 0
}

# side_record_check_body <evidence dir> <body file> <draft>: check the citations that one pull request body makes.
# A side record citation is a line that starts with `Side record:` and ends with one record file name. A poor-network
# run citation is a line that starts with `Poor-network run:`, and poor_network_run_check_line checks its form. Any
# other line that contains either phrase is refused, not skipped, because a skipped line would pass a body whose author
# meant to cite a record or a run. Each side record citation names one record file in the evidence directory, and each
# named record must pass side_record_check_one. Each run citation must pass poor_network_run_check_line.
# The body must name a side record when the pull request is ready (draft 0) and the evidence directory holds side
# records. draft is 1 for a draft pull request, 0 for a ready one. An empty evidence directory means the caller gave
# none: the body passes only when it cites no record or run, since no record or run can be checked without one.
side_record_check_body() {
  local dir=$1 body=$2 draft=$3 line name status=0
  local -a cited=() runs=()
  while IFS= read -r line; do
    if [[ $line =~ ^Side\ record:[[:space:]]+([^[:space:]]+)$ ]]; then
      cited+=("${BASH_REMATCH[1]}")
    elif [[ $line == *"Poor-network run:"* ]]; then
      runs+=("$line")
    elif [[ $line == *"Side record:"* ]]; then
      printf 'side record check: "%s" is not the accepted citation form, %s\n' "$line" \
        '"Side record: <record file name>", with nothing before "Side record:" or after the file name.' >&2
      status=1
    fi
  done <"$body"
  if [[ -z $dir ]]; then
    if (( ${#cited[@]} + ${#runs[@]} > 0 )); then
      printf 'side record check: the body cites a side record or a poor-network run, which needs --evidence-dir.\n' >&2
      return 1
    fi
    return "$status"
  fi
  [[ -d $dir ]] || { printf 'side record check: the evidence directory is missing: %s\n' "$dir" >&2; return 1; }
  if (( ${#cited[@]} == 0 )) && (( draft == 0 )) && compgen -G "$dir/side-record-*" >/dev/null; then
    printf 'side record check: the body names no side record, but %s holds side records.\n' "$dir" >&2
    printf 'side record check: cite each record on its own line that starts "Side record:".\n' >&2
    return 1
  fi
  for name in "${cited[@]}"; do
    side_record_check_one "$dir" "$name" || status=1
  done
  for line in "${runs[@]}"; do
    poor_network_run_check_line "$dir" "$line" || status=1
  done
  return "$status"
}
