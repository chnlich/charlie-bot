# The pinned cargo target cache of a round's direction, and the trim that bounds it and keeps the filesystem's free
# space at or above a floor. remote-runner.sh sources this file in the round's scope, after the `started` marker,
# and calls
#
#   trim_target_cache <home directory> <direction> <clone directory>
#
# once, before the round's agent or build starts. The trim first removes the build directories of the round's own clone.
# dev/poor-network/build-side.sh sources the file too, for target_cache_root, the one place that names the cache root.
# The file defines functions and constants only. The trim relies on the runner's `fail`, `round_is_live` and
# STDERR_PREFIX.

# The directions whose rounds build in a pinned cache: each direction's cache is the directory of its name in the cache
# root. The trim removes another direction's cache only when that direction is listed here and no round of it runs.
# Every other entry of the cache root is kept, because the trim cannot tell whether a round uses it.
readonly -a TARGET_CACHE_DIRECTIONS=(code_style ux perf dead_code decoupling)

# A direction's pinned cargo target cache is capped at 128 GiB. Host3's perf target measured 79 GiB after its
# incremental data went, a figure recorded in commit 99705ae7d7 (2026-11-28), which introduced the cap. The cap leaves
# about 49 GiB for one release and debug target to grow before the next trim.
readonly TARGET_CACHE_CAP_MIB=$((128 * 1024))
# The growth of one round build, measured on host3 on 2026-12-04 (UTC): one cold `cargo test --workspace --locked
# --no-run` of the charlie-bot workspace, run through dev/remote-run into an empty target directory, grew that directory
# by 12958 MiB. The directory's size before and after the build is the measured growth. The filesystem's free space
# fell by 4687 MiB over the same build, but other writers on the filesystem changed it too, so it is not the basis. The
# runner's sccache restored the compiled outputs, and its store grew by 1 MiB. The measurement's record is
# summary.txt in the profile home's scratch directory, improve-floor-measure, on the host that ran the measurement.
readonly TARGET_BUILD_GROWTH_MIB=12958
# The free space that the perf line's measurement sides keep on the filesystem that holds the target caches: 120 GiB.
# The sides stop below it by their own check. A round below it trims the idle caches of the other directions (the trim
# goal, TARGET_TRIM_GOAL_MIB) and proceeds, so the sides find the space; a round stops only below TARGET_FREE_FLOOR_MIB.
readonly TARGET_MEASUREMENT_FLOOR_MIB=$((120 * 1024))
# The stop floor: the growth of one round build times the directions that can build at once, which is every direction in
# TARGET_CACHE_DIRECTIONS. A round, a side, a build and a copy stop below it. It is unchanged by the trim goal, and the
# copies that a serve trial or side makes check this same floor before each copy (scripts/release/free-floor.sh), so no
# caller holds its own number.
readonly TARGET_FREE_FLOOR_MIB=$((TARGET_BUILD_GROWTH_MIB * ${#TARGET_CACHE_DIRECTIONS[@]}))
# The trim goal: the larger of the stop floor and the measurement floor. Below it a round removes the idle caches of the
# other directions, largest first, and proceeds once the free space reaches it or no idle cache is left.
readonly TARGET_TRIM_GOAL_MIB=$((TARGET_FREE_FLOOR_MIB > TARGET_MEASUREMENT_FLOOR_MIB \
  ? TARGET_FREE_FLOOR_MIB : TARGET_MEASUREMENT_FLOOR_MIB))

# target_cache_root <home directory>: the directory that holds every direction's pinned target cache.
target_cache_root() {
  printf '%s/.cache/improve-target\n' "$1"
}

# target_size_mib <directory>: the size of a directory in MiB, 0 when it does not exist.
target_size_mib() {
  local directory=$1 output
  if [[ ! -e $directory ]]; then
    printf '0\n'
    return
  fi
  output=$(du -sm -- "$directory") || fail 1 "cannot read the size of $directory"
  printf '%s\n' "${output%%$'\t'*}"
}

# target_free_mib <directory>: the free space in MiB of the filesystem that holds the directory.
target_free_mib() {
  local directory=$1 output available
  output=$(df -P -k -- "$directory") || fail 1 "cannot read the free space of $directory"
  available=$(awk 'NR == 2 { print $4 }' <<<"$output")
  [[ $available =~ ^[0-9]+$ ]] || fail 1 "cannot read the free space of $directory from df: $output"
  printf '%s\n' $((available / 1024))
}

# remove_incremental_data <target directory>: removes the incremental data of every target tree in the directory, only
# that. A round can keep a target tree below the direction's cache instead of at it: the perf direction's dirs on host3
# are <cache>/<name>/<profile>/incremental, one level deeper than <cache>/<profile>/incremental. A two-level match
# leaves that data, frees nothing, and lets the next step delete the whole cache.
remove_incremental_data() {
  [[ -d $1 ]] || return 0
  find "$1" -mindepth 2 -type d -name incremental -prune -exec rm -rf -- {} +
}

# target_floor_log <message> <free MiB>: one line that names a removal or a free-space reading of the floor step. The line
# names the stop floor, which the round's stop and the copies share; the trim goal is not printed.
target_floor_log() {
  printf '%s target floor: %s: free=%sMiB floor=%sMiB\n' "$STDERR_PREFIX" "$1" "$2" "$TARGET_FREE_FLOOR_MIB" >&2
}

# target_cache_in_use <direction>: prints why a round may use the direction's cache and returns 0. Returns 1 when no
# round of the direction runs and its scope is inactive or failed. The scope's ActiveState is read, which systemctl
# reports as inactive for a scope that is not loaded; any other state, or a state that cannot be read, counts as in use.
target_cache_in_use() {
  local name=$1 state
  if round_is_live "$name"; then
    printf 'its round runs\n'
    return 0
  fi
  if ! state=$(systemctl --user show --property=ActiveState --value "improve-$name.scope"); then
    printf 'the state of its scope improve-%s.scope cannot be read\n' "$name"
    return 0
  fi
  case $state in
    inactive | failed) return 1 ;;
    *)
      printf 'its scope improve-%s.scope is %s\n' "$name" "$state"
      return 0
      ;;
  esac
}

# trim_own_cache <cache root> <direction> <size MiB>: bounds the direction's pinned target cache at the cap. The size is
# the cache's size before the trim, which the caller reads. Above the cap it removes the incremental data, and then the
# whole target when the incremental data does not bring the cache under the cap.
trim_own_cache() {
  local target_dir=$1/$2 before=$3 after action=none
  after=$before
  if (( before > TARGET_CACHE_CAP_MIB )); then
    remove_incremental_data "$target_dir"
    after=$(target_size_mib "$target_dir")
    action=incremental
    if (( after > TARGET_CACHE_CAP_MIB )); then
      rm -rf -- "$target_dir"
      after=0
      action=incremental+directory
    fi
  fi
  printf '%s target cache: before=%sMiB action=%s after=%sMiB cap=%sMiB\n' \
    "$STDERR_PREFIX" "$before" "$action" "$after" "$TARGET_CACHE_CAP_MIB" >&2
}

# target_idle_caches <cache root> <direction>: prints a "<MiB> <direction>" line for each other listed direction whose
# cache no running round uses, and names each cache that a round keeps on stderr. The list is read once, before the trim
# removes anything, so the projection and the removal see the same caches. A size that cannot be read returns 1, which
# the caller's assignment turns into a stop: a command substitution does not inherit the runner's errexit.
target_idle_caches() {
  local cache_root=$1 direction=$2 name reason size
  for name in "${TARGET_CACHE_DIRECTIONS[@]}"; do
    [[ $name != "$direction" && -d $cache_root/$name ]] || continue
    if reason=$(target_cache_in_use "$name"); then
      printf '%s target floor: keeps the cache of %s: %s\n' "$STDERR_PREFIX" "$name" "$reason" >&2
      continue
    fi
    size=$(target_size_mib "$cache_root/$name") || return 1
    printf '%s %s\n' "$size" "$name"
  done
}

# trim_other_caches <cache root> <idle caches>: removes the idle caches, largest first. Each cache loses its incremental
# data, and then its whole directory, with one log line per removal. The loop ends at the first free-space reading at or
# above the trim goal. The list is the output of target_idle_caches.
trim_other_caches() {
  local cache_root=$1 idle=$2 name free
  [[ -n $idle ]] || return 0
  while read -r _ name; do
    remove_incremental_data "$cache_root/$name"
    free=$(target_free_mib "$cache_root")
    target_floor_log "removed the incremental data of $name" "$free"
    if (( free >= TARGET_TRIM_GOAL_MIB )); then
      return 0
    fi
    rm -rf -- "${cache_root:?}/$name"
    free=$(target_free_mib "$cache_root")
    target_floor_log "removed the target directory of $name" "$free"
    if (( free >= TARGET_TRIM_GOAL_MIB )); then
      return 0
    fi
  done < <(sort -k1,1nr <<<"$idle")
}

# trim_for_floor <cache root> <direction> <idle caches>: while the free space is below the stop floor, removes the
# direction's own incremental data, then its whole directory. The round's own cache is removed only below the stop
# floor. Then, while the free space is below the trim goal, removes the idle caches of the other directions, largest
# first. The free space is read after each removal. trim_target_cache checks the stop floor after this returns.
trim_for_floor() {
  local cache_root=$1 direction=$2 idle=$3 free
  local target_dir=$1/$2
  free=$(target_free_mib "$cache_root")
  if (( free < TARGET_FREE_FLOOR_MIB )); then
    remove_incremental_data "$target_dir"
    free=$(target_free_mib "$cache_root")
    target_floor_log 'removed the incremental data' "$free"
    if (( free < TARGET_FREE_FLOOR_MIB )); then
      rm -rf -- "$target_dir"
      free=$(target_free_mib "$cache_root")
      target_floor_log 'removed the target directory' "$free"
    fi
  fi
  (( free < TARGET_TRIM_GOAL_MIB )) || return 0
  trim_other_caches "$cache_root" "$idle"
}

# remove_round_build_dirs <clone directory>: removes the `rust/target` and `web/target` of the round's own clone, the
# build outputs that the clone keeps between builds. Each removal prints its path and size. A directory that does not
# exist is skipped. The clone's source, its untracked files and its git data stay.
remove_round_build_dirs() {
  local clone=$1 dir size
  for dir in "$clone/rust/target" "$clone/web/target"; do
    [[ -e $dir ]] || continue
    size=$(target_size_mib "$dir")
    rm -rf -- "$dir" || fail 1 "cannot remove the round clone's build directory $dir"
    printf '%s round build directory: removed %s size=%sMiB\n' "$STDERR_PREFIX" "$dir" "$size" >&2
  done
}

# trim_target_cache <home directory> <direction> <clone directory>: removes the round clone's build directories, then
# bounds the direction's pinned target cache, then trims the idle caches of the other directions below the trim goal and
# keeps the filesystem's free space at or above the stop floor. The build directories go first, so their space counts in
# the free space that is read below. The caller's scope is the direction's only round: the wrapper's sync_clone refused a
# live round of the direction before the scope started, so no build of the direction uses the clone's build directories
# now. Below the trim goal, the trim first projects the free space that the trim can reach: the free space now, plus the
# direction's own cache, plus the idle caches of the other directions. When the projection stays below the stop floor,
# the trim removes no cache and the round stops. Between the stop floor and the trim goal the round never stops: the trim
# removes idle caches and proceeds. The round's own cache is removed only below the stop floor. The free space is logged
# before and after the trim, so every launch logs both, also one that removes nothing. The trim holds the cache root's
# lock from its first read to its last removal. So a trim of another round cannot remove a cache while this trim reads
# it, and this round's build never starts while another round's trim removes a cache it may use.
trim_target_cache() {
  local home_dir=$1 direction=$2 clone=$3
  local cache_root lock_fd free own idle trimmable projected
  remove_round_build_dirs "$clone"
  cache_root=$(target_cache_root "$home_dir")
  mkdir -p -- "$cache_root"
  exec {lock_fd}>"$cache_root.lock" || fail 1 "cannot open the target cache lock $cache_root.lock"
  flock -- "$lock_fd" || fail 1 "cannot take the target cache lock $cache_root.lock"
  free=$(target_free_mib "$cache_root")
  target_floor_log 'free space before the trim' "$free"
  own=$(target_size_mib "$cache_root/$direction")
  idle=
  if (( free < TARGET_TRIM_GOAL_MIB )); then
    idle=$(target_idle_caches "$cache_root" "$direction")
    trimmable=$(awk -v total="$own" '{ total += $1 } END { print total }' <<<"$idle")
    projected=$((free + trimmable))
    if (( projected < TARGET_FREE_FLOOR_MIB )); then
      target_floor_log 'free space after the trim' "$free"
      fail 1 "the round stops before any build and removes no cache: free space on $cache_root is ${free}MiB, the" \
        "trimmable caches hold ${trimmable}MiB, the projected free space is ${projected}MiB, below the floor of" \
        "${TARGET_FREE_FLOOR_MIB}MiB"
    fi
  fi
  trim_own_cache "$cache_root" "$direction" "$own"
  trim_for_floor "$cache_root" "$direction" "$idle"
  free=$(target_free_mib "$cache_root")
  target_floor_log 'free space after the trim' "$free"
  (( free >= TARGET_FREE_FLOOR_MIB )) || fail 1 \
    "the round stops before any build: free space on $cache_root is ${free}MiB, below the floor of" \
    "${TARGET_FREE_FLOOR_MIB}MiB, after every cache that may be trimmed is removed"
  exec {lock_fd}>&-
}
