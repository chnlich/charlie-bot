# The free-space floor that a copy of a serve trial or an improve side checks before it starts. A caller sources this
# file, passes the floor it reads from its owner (TARGET_FREE_FLOOR_MIB in dev/improve/target-cache.sh, which
# dev/improve/trial-side.sh passes to trial.sh as --free-floor-mib), and calls free_floor_check once before each copy
# operation. The file defines functions and one constant only.
#
# FREE_FLOOR_RETRY_EXIT is the status of a copy that stops below the floor. It differs from the bench-lock wait's 75,
# the merge turn's 76 and the main-moved refusal's 77, so a caller that reads 74 knows that its copy wrote nothing and
# that it can run the copy again once the filesystem has free space.
readonly FREE_FLOOR_RETRY_EXIT=74

# free_floor_mib <directory>: prints the free MiB of the filesystem that holds the existing directory. A reading that df
# does not give returns 1 with its reason on stderr.
free_floor_mib() {
  local directory=$1 output available
  if ! output=$(df -P -k -- "$directory"); then
    printf 'cannot read the free space of %s\n' "$directory" >&2
    return 1
  fi
  available=$(awk 'NR == 2 { print $4 }' <<<"$output")
  if [[ ! $available =~ ^[0-9]+$ ]]; then
    printf 'cannot read the free space of %s from df: %s\n' "$directory" "$output" >&2
    return 1
  fi
  printf '%s\n' $((10#$available / 1024))
}

# free_floor_check <floor MiB> <directory> <copy>: returns 0 when the filesystem of <directory> has at least <floor MiB>
# free. A floor of 0 turns the check off, and the call reads no free space. Below the floor, the check prints one line
# that names the copy, the free MiB, the floor and the path, and exits FREE_FLOOR_RETRY_EXIT before the copy writes.
free_floor_check() {
  local floor=$1 directory=$2 copy=$3 free
  if [[ ! $floor =~ ^[0-9]+$ ]]; then
    printf 'free_floor_check: floor must be a whole number of MiB, got %s\n' "$floor" >&2
    exit 1
  fi
  (( 10#$floor > 0 )) || return 0
  free=$(free_floor_mib "$directory") || exit 1
  if (( 10#$free >= 10#$floor )); then
    return 0
  fi
  printf 'FAIL free floor: %s stops before it copies: free=%sMiB floor=%sMiB path=%s; ' \
    "$copy" "$free" "$((10#$floor))" "$directory" >&2
  printf 'retry it once that filesystem has free space\n' >&2
  exit "$FREE_FLOOR_RETRY_EXIT"
}
