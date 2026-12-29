# The disk preflight. The threshold and bound are the values the switch runbook has used live; the sample window
# follows one boot's cold-read burst, about 36 s, so a sample responds within it.
DISK_QUIET_MB="${CHARLIEBOT_SWITCH_DISK_QUIET_MB:-40}"
DISK_WAIT_S="${CHARLIEBOT_SWITCH_DISK_WAIT_S:-900}"
# Before the stop, `some avg60` of /proc/pressure/io must be below this.
DISK_PRESSURE_LIMIT=25
# The SECONDS value that ends every disk wait of this switch (start_disk_bound).
DISK_WAIT_END=""
# 1 once a disk wait has held the switch since the last read pass of the prewarm (read_again_after_waits).
DISK_WAITED=0
DISK_SAMPLE_S="${CHARLIEBOT_SWITCH_DISK_SAMPLE_S:-10}"
DISK_REPORT_TOP="${CHARLIEBOT_SWITCH_DISK_REPORT_TOP:-10}"
DISKSTATS="${CHARLIEBOT_SWITCH_DISKSTATS:-/proc/diskstats}"
MOUNTINFO="${CHARLIEBOT_SWITCH_MOUNTINFO:-/proc/self/mountinfo}"
CGROUP_ROOT="${CHARLIEBOT_SWITCH_CGROUP_ROOT:-/sys/fs/cgroup}"
PROC_ROOT="${CHARLIEBOT_SWITCH_PROC:-/proc}"
ROOT_DISK_NAME=""
ROOT_PART_DEV=""
ROOT_DISK_DEV=""

# ---- disk preflight: a bounded wait for a quiet root disk, and timeout diagnostics
#
# The 2026-10-29 boot took 225 s because the boot's cold reads queued behind a session's whole-home grep on the
# 125 MB/s root volume. These functions read /proc and the cgroup tree only; they change no cgroup setting.

# root_partition_dev: the major:minor of the filesystem mounted at /.
root_partition_dev() {
  awk '$5 == "/" { print $3; exit }' "$MOUNTINFO"
}

# diskstats_name DEV: the /proc/diskstats name of a major:minor device.
diskstats_name() {
  local name
  name="$(awk -v dev="$1" '$1 ":" $2 == dev { print $3; exit }' "$DISKSTATS")" || return 1
  [ -n "$name" ] || return 1
  printf '%s\n' "$name"
}

# diskstats_dev NAME: the major:minor of a /proc/diskstats name.
diskstats_dev() {
  local dev
  dev="$(awk -v name="$1" '$3 == name { print $1 ":" $2; exit }' "$DISKSTATS")" || return 1
  [ -n "$dev" ] || return 1
  printf '%s\n' "$dev"
}

# root_disk_name: the disk that carries /, read from /proc/diskstats. A partition gives its whole disk, because every
# partition shares the disk's read budget; a whole-disk mount gives itself.
root_disk_name() {
  if [ -n "$ROOT_DISK_NAME" ]; then
    printf '%s\n' "$ROOT_DISK_NAME"
    return 0
  fi
  local dev name candidate prefix rest best=""
  dev="$(root_partition_dev)" || return 1
  [ -n "$dev" ] || return 1
  name="$(diskstats_name "$dev")" || return 1
  while IFS= read -r candidate; do
    [ -n "$candidate" ] || continue
    # Linux names a partition "<disk>p<N>" when the disk name ends in a digit, and "<disk><N>" otherwise. Only one disk
    # matches a partition name under that rule, so the first match is the disk.
    case "$candidate" in
      *[0-9]) prefix="${candidate}p" ;;
      *) prefix=$candidate ;;
    esac
    rest="${name#"$prefix"}"
    if [ "$rest" != "$name" ] && [[ "$rest" =~ ^[0-9]+$ ]]; then
      best=$candidate
      break
    fi
  done < <(awk '{ print $3 }' "$DISKSTATS")
  ROOT_DISK_NAME="${best:-$name}"
  printf '%s\n' "$ROOT_DISK_NAME"
}

# root_devices: the major:minor identifiers of the device that carries /: its partition and its whole disk.
root_devices() {
  if [ -z "$ROOT_PART_DEV" ]; then
    ROOT_PART_DEV="$(root_partition_dev)"
    if ROOT_DISK_NAME="$(root_disk_name)"; then
      ROOT_DISK_DEV="$(diskstats_dev "$ROOT_DISK_NAME")" || ROOT_DISK_DEV=""
    else
      ROOT_DISK_DEV=""
    fi
  fi
  [ -n "$ROOT_PART_DEV" ] && printf '%s\n' "$ROOT_PART_DEV"
  if [ -n "$ROOT_DISK_DEV" ] && [ "$ROOT_DISK_DEV" != "$ROOT_PART_DEV" ]; then
    printf '%s\n' "$ROOT_DISK_DEV"
  fi
}

# root_read_sectors: the root disk's cumulative sectors-read counter from /proc/diskstats.
root_read_sectors() {
  local name
  name="$(root_disk_name)" || return 1
  awk -v name="$name" '$3 == name { print $6; found = 1; exit } END { exit !found }' "$DISKSTATS"
}

# disk_read_rate_mb: the root disk's read rate over DISK_SAMPLE_S seconds, in MB/s. The tests replace this function to
# inject the sampler, so they never read the live disk.
disk_read_rate_mb() {
  local before after window
  before="$(root_read_sectors)" || return 1
  window=$DISK_SAMPLE_S
  [ "$window" -gt 0 ] || window=1
  sleep "$DISK_SAMPLE_S"
  after="$(root_read_sectors)" || return 1
  printf '%s\n' $(( (after - before) * 512 / 1000000 / window ))
}

# Kernels without PSI expose no file. A present file must give a valid some avg60.
io_pressure_some_avg60() {
  [ -e "$PROC_ROOT/pressure/io" ] || { echo 0; return; }
  LC_ALL=C awk '
    $1 == "some" {
      for (i = 2; i <= NF; i++) {
        if ($i ~ /^avg60=[0-9]+([.][0-9]+)?$/) {
          print int(substr($i, 7))
          found = 1
        }
      }
    }
    END { if (!found) exit 1 }
  ' "$PROC_ROOT/pressure/io"
}

# session_cgroups: the charliebot-sess-* cgroup directories under CGROUP_ROOT, one per line.
session_cgroups() {
  [ -d "$CGROUP_ROOT" ] || return 1
  find "$CGROUP_ROOT" -type d -name 'charliebot-sess-*' 2> /dev/null | sort
}

# proc_read_bytes PID: the process's read_bytes from /proc/<pid>/io.
proc_read_bytes() {
  local file="$PROC_ROOT/$1/io"
  [ -r "$file" ] || return 1
  awk '$1 == "read_bytes:" { print $2; found = 1; exit } END { exit !found }' "$file" 2> /dev/null
}

# cgroup_proc_bytes DIR: the sum of read_bytes of the processes the cgroup holds now. It answers a cgroup whose
# io.stat is missing with a source that exists, so no row prints a zero for a file that was never read.
cgroup_proc_bytes() {
  local pid value total=0
  while IFS= read -r pid; do
    [ -n "$pid" ] || continue
    if value="$(proc_read_bytes "$pid")"; then
      total=$((total + value))
    fi
  done < "$1/cgroup.procs" 2> /dev/null
  printf '%s\n' "$total"
}

# session_rbytes_table: one line per charliebot-sess-* cgroup, "name<TAB>source<TAB>bytes<TAB>detail". The source is
# io.stat, whose rbytes for the root device is the cgroup's device read accounting. A cgroup without io.stat (the io
# controller is not enabled on it) gets the sum of its processes' /proc/<pid>/io read_bytes, and its detail names the
# missing io.stat path and the controllers the cgroup does expose. The function returns 1 when any io.stat was
# missing, so a caller never mistakes the proc sum for the cgroup's device accounting. This one function serves both
# the timeout error and the switch records.
session_rbytes_table() {
  local dir name file devices dirs bytes rc=0 controllers
  devices="$(root_devices | paste -sd' ' -)"
  if [ -z "$devices" ]; then
    printf 'unavailable\tunavailable\t-\tcannot resolve the root device from %s\n' "$MOUNTINFO"
    return 1
  fi
  dirs="$(session_cgroups)" || {
    printf 'unavailable\tunavailable\t-\tcannot list the session cgroups under %s\n' "$CGROUP_ROOT"
    return 1
  }
  while IFS= read -r dir; do
    [ -n "$dir" ] || continue
    name="${dir##*/}"
    file="$dir/io.stat"
    if [ ! -r "$file" ]; then
      if controllers="$(cat "$dir/cgroup.controllers" 2> /dev/null)"; then
        [ -n "$controllers" ] || controllers="(empty)"
      else
        controllers="unreadable"
      fi
      bytes="$(cgroup_proc_bytes "$dir")"
      printf '%s\tproc\t%s\tio.stat missing: %s; cgroup.controllers reads: %s\n' \
        "$name" "$bytes" "$file" "$controllers"
      rc=1
      continue
    fi
    bytes="$(awk -v devices=" $devices " '
      index(devices, " " $1 " ") && $2 ~ /^rbytes=/ { sub(/^rbytes=/, "", $2); total += $2 }
      END { printf "%d\n", total }
    ' "$file")"
    printf '%s\tio.stat\t%s\t\n' "$name" "$bytes"
  done <<< "$dirs"
  return "$rc"
}

# process_io_table: one line per process, "pid<TAB>comm<TAB>read_bytes". A process that ends while the table is built
# is skipped, which is expected churn rather than a read failure.
process_io_table() {
  local dir pid comm bytes
  for dir in "$PROC_ROOT"/[0-9]*; do
    [ -d "$dir" ] || continue
    pid="${dir##*/}"
    bytes="$(proc_read_bytes "$pid")" || continue
    comm="$(cat "$dir/comm" 2> /dev/null)" || comm="?"
    printf '%s\t%s\t%s\n' "$pid" "$comm" "$bytes"
  done
}

# read_deltas BEFORE AFTER: the positive AFTER-minus-BEFORE delta of the third column for each key in the first column,
# heaviest first, as "key<TAB>label<TAB>bytes<TAB>detail" (detail is whatever the row's fourth column holds). A key
# missing from BEFORE started inside the sample, so its whole count is its delta. A key missing from AFTER ended inside
# the sample, and is skipped. An empty snapshot gives no report: it may be a failed read, and a delta from it would
# count lifetime totals as the sample's.
read_deltas() {
  [ -s "$1" ] && [ -s "$2" ] || return 0
  awk -F'\t' '
    NR == FNR { before[$1] = $3; next }
    { delta = $3 - ($1 in before ? before[$1] : 0); if (delta > 0) printf "%s\t%s\t%d\t%s\n", $1, $2, delta, $4 }
  ' "$1" "$2" | sort -t $'\t' -k3,3nr
}

# report_heavy_readers DIR: the heaviest session cgroups and processes over the sample whose snapshots DIR holds. A
# cgroup row carries the source and detail of the accounting that answered, so a proc sum is never read as an io.stat
# rbytes and a missing io.stat shows its path.
report_heavy_readers() {
  local dir=$1 name source bytes detail pid comm
  read_deltas "$dir/cgroups.before" "$dir/cgroups.after" | head -n "$DISK_REPORT_TOP" > "$dir/cgroups.deltas"
  log "heaviest session cgroups over the last ${DISK_SAMPLE_S}s:"
  if [ -s "$dir/cgroups.deltas" ]; then
    while IFS=$'\t' read -r name source bytes detail; do
      if [ -n "$detail" ]; then
        log "  cgroup $name $bytes bytes ($source; $detail)"
      else
        log "  cgroup $name $bytes bytes ($source)"
      fi
    done < "$dir/cgroups.deltas"
  else
    log "  none"
  fi
  read_deltas "$dir/procs.before" "$dir/procs.after" | head -n "$DISK_REPORT_TOP" > "$dir/procs.deltas"
  log "heaviest processes over the last ${DISK_SAMPLE_S}s:"
  if [ -s "$dir/procs.deltas" ]; then
    while IFS=$'\t' read -r pid comm bytes; do
      log "  process $pid ($comm) $bytes bytes"
    done < "$dir/procs.deltas"
  else
    log "  none"
  fi
}

# start_disk_bound: the first wait of a switch starts DISK_WAIT_S, which all its waits share. A wait that runs in the
# background cannot set it for its parent, so the parent calls this first.
start_disk_bound() {
  [ -n "$DISK_WAIT_END" ] || DISK_WAIT_END=$((SECONDS + DISK_WAIT_S))
}

# report_disk_timeout DIR: the bound is used up. One more sample window, with the walks around it in DIR, names the
# heaviest readers. Returns 1 when that window cannot be sampled.
report_disk_timeout() {
  local dir=$1
  log "the root disk stayed busy for ${DISK_WAIT_S}s;" \
    "one more sample window names the heaviest readers"
  session_rbytes_table > "$dir/cgroups.before" || true
  process_io_table > "$dir/procs.before" || true
  if ! disk_read_rate_mb > /dev/null; then
    log "cannot read the root disk's read rate from $DISKSTATS"
    return 1
  fi
  session_rbytes_table > "$dir/cgroups.after" || true
  process_io_table > "$dir/procs.after" || true
  report_heavy_readers "$dir"
}

# wait_again_before_stop: the last reading, between the live runs' second read and the old server's stop, since that
# read can take long on a busy disk. It returns 1 when `some avg60` is below the limit: stop now. Otherwise it waits
# as before the stop and returns 0, so the caller reads the live runs again. It ends the switch once the bound is used
# up, also when each wait passes and the reading after the next read is high again.
wait_again_before_stop() {
  local pressure
  pressure="$(io_pressure_some_avg60)" || fail "cannot read some avg60 from $PROC_ROOT/pressure/io"
  [ "$pressure" -ge "$DISK_PRESSURE_LIMIT" ] || return 1
  log "io pressure some avg60 $pressure after the live runs were read; the stop waits for the root disk again"
  refuse_at_disk_bound
  wait_for_quiet_disk before-stop || fail "disk check failed before the stop"
  DISK_WAITED=1
}

# refuse_at_disk_bound: ends the switch once the shared bound of the disk waits is used up.
refuse_at_disk_bound() {
  local dir
  [ "$SECONDS" -ge "$DISK_WAIT_END" ] || return 0
  dir="$(mktemp -d /dev/shm/charliebot-switch-disk.XXXXXXXX)" || fail "cannot make a work directory for the disk preflight"
  report_disk_timeout "$dir"
  rm -rf "$dir"
  fail "disk check failed before the stop"
}

# With before-stop, also require some avg60 below DISK_PRESSURE_LIMIT. A low read rate can hide stalled I/O.
# wait_for_quiet_disk: samples the root disk's read rate and returns once it is at or below DISK_QUIET_MB, up to the
# switch's shared bound (start_disk_bound). It logs every sample, so the operator sees why a switch waits. The /proc and
# session-cgroup walks serve only the heavy-reader report, so they run on the timeout path alone: a gate that finds the
# disk quiet costs one disk sample and no walk. On timeout it takes one more sample window with the walks around it,
# reports the heaviest session cgroups and processes over that window, and returns 1; no server is touched here.
wait_for_quiet_disk() {
  local dir rate pressure=0 detail
  dir="$(mktemp -d /dev/shm/charliebot-switch-disk.XXXXXXXX)" || {
    log "cannot make a work directory for the disk preflight"
    return 1
  }
  start_disk_bound
  while :; do
    rate="$(disk_read_rate_mb)"
    if [ "$?" -ne 0 ]; then
      log "cannot read the root disk's read rate from $DISKSTATS"
      rm -rf "$dir"
      return 1
    fi
    detail=""
    if [ "${1:-}" = before-stop ]; then
      pressure="$(io_pressure_some_avg60)" || {
        log "cannot read some avg60 from $PROC_ROOT/pressure/io"
        rm -rf "$dir"
        return 1
      }
      detail=", io pressure some avg60 $pressure"
    fi
    if [ "$rate" -le "$DISK_QUIET_MB" ] && [ "$pressure" -lt "$DISK_PRESSURE_LIMIT" ]; then
      log "root disk read ${rate} MB/s over ${DISK_SAMPLE_S}s, at or below ${DISK_QUIET_MB} MB/s${detail}; proceeding"
      rm -rf "$dir"
      return 0
    fi
    DISK_WAITED=1
    if [ -z "$detail" ]; then detail=", above ${DISK_QUIET_MB} MB/s"; fi
    log "waiting for the root disk: ${rate} MB/s read over ${DISK_SAMPLE_S}s${detail};" \
      "up to ${DISK_WAIT_S}s"
    if [ "$SECONDS" -ge "$DISK_WAIT_END" ]; then
      report_disk_timeout "$dir"
      rm -rf "$dir"
      return 1
    fi
  done
}

# dry_run_disk: the disk preflight's readings without a switch: the sampled root-disk read rate and the per-session
# rbytes table. It stops nothing and changes nothing.
dry_run_disk() {
  local rate rc
  rate="$(disk_read_rate_mb)" || {
    log "cannot read the root disk's read rate from $DISKSTATS"
    return 1
  }
  log "root disk read ${rate} MB/s over ${DISK_SAMPLE_S}s; threshold ${DISK_QUIET_MB} MB/s, bound ${DISK_WAIT_S}s"
  session_rbytes_table
  rc=$?
  [ "$rc" -eq 0 ] \
    || log "io.stat is missing for at least one cgroup; each row names the path and the source read instead"
  return "$rc"
}
