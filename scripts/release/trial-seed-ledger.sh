# The seeded usage ledger of a trial. This file defines functions only.

# trial_seed_ledger_copy SEED_HOME MOCK_HOME TRIAL_HOME EVIDENCE_PARENT ERROR_FILE FLOOR_MIB: copy the generated ledger
# into the path the usage reader opens, moved into the current Pacific weeks. Manifest versions before 16 have no
# ledger. The mock-home binary prints the week shift, which is saved for the improve side record. A failed copy fails
# the trial before the server starts and prints its cause. The copy starts only when the trial home's filesystem has
# FLOOR_MIB free (free_floor_check, from free-floor.sh, which the caller sources); 0 checks nothing.
trial_seed_ledger_copy() {
  local seed_home=$1 mock_home=$2 trial_home=$3 evidence_parent=$4 error_file=$5 floor_mib=$6 data_version weeks
  [[ -f $seed_home/manifest.json ]] || return 0
  data_version=$(jq -er '(.data_version // "0") | tonumber | select(. >= 0 and . == floor)' \
    "$seed_home/manifest.json") || {
    printf 'FAIL serve Seed: cannot read the data version of %s\n' "$seed_home"
    printf 'CAUSE serve: %s/manifest.json does not hold a whole-number data_version\n' "$seed_home"
    return 1
  }
  (( data_version >= 16 )) || return 0
  if [[ ! -x $mock_home ]]; then
    printf 'FAIL serve Seed: the usage ledger of %s needs mock-home beside the server binary\n' "$seed_home"
    printf 'CAUSE serve: no executable %s\n' "$mock_home"
    return 1
  fi
  free_floor_check "$floor_mib" "$trial_home" "the usage ledger copy"
  if ! weeks=$("$mock_home" copy-usage-ledger "$seed_home" "$trial_home/usage/ledger.sqlite3" 2>"$error_file"); then
    printf 'FAIL serve Seed: the usage ledger of %s did not copy into %s\n' "$seed_home" "$trial_home/usage"
    printf 'CAUSE serve: %s\n' "$(tr '\n' ' ' <"$error_file")"
    return 1
  fi
  printf '%s\n' "$weeks" >"$evidence_parent/usage-ledger-weeks" || {
    printf 'FAIL serve Seed: the week shift of the usage ledger cannot be recorded in %s\n' "$evidence_parent"
    return 1
  }
}
