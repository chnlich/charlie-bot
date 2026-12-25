#!/usr/bin/env bash
# The host's bench lock orders each bench step against the improve sides: a poor-network step, the remote-wake bench's
# container run and each improve trial side that holds the lock hold this one file while they measure. The run lock
# below excludes another poor-network run. No other file but the cleaner below names either file or calls flock on it.
#
# The holders of the bench lock are the poor-network bench (bench.mjs, which takes the lock for one step at a time), the
# remote-wake bench's container run (dev/remote-wake/lock.sh) and each improve trial side that holds the lock
# (dev/improve/trial-side.sh). The build host's cleaner (dev/remote-run/remote-exec.room.pl) takes it too, for each
# build directory or tree it removes; it is synced without this file, so it names the lock file a second time.
#
# A holder that owns its descriptor (bench.mjs) takes the lock with bench_lock_fd_take and releases it with
# bench_lock_fd_release. It finds the waiters with bench_lock_waiter_pids and the holder with bench_lock_hold_pid. A
# holder with a fixed hold (the improve sides) runs its command under bench_lock_within, which is the same lock. A
# poor-network run holds the run lock, a second file, through bench_run_lock_run.
#
# A side attempt that cannot take the lock within its wait exits with BENCH_LOCK_TIMEOUT_EXIT, the status flock uses when
# its wait runs out.
#
# Sourced by run.sh, bench.mjs and the other holders; a test sources it to drive the lock on its own.

# The host's lock file, under the user's home from the passwd entry. A trial replaces HOME for the bench it runs, so a
# lock named under HOME would be a private file that no other holder shares. An explicit BENCH_LOCK_FILE names another
# file: the tests' scratch lock.
readonly BENCH_USER_HOME="$(getent passwd "$(id -un)" | cut -d: -f6)"
readonly BENCH_LOCK_FILE="${BENCH_LOCK_FILE:-$BENCH_USER_HOME/pn-runs/.bench.lock}"
# The run lock: one poor-network run holds it from its start to its end, so no two runs overlap. It is the host's file
# whatever BENCH_LOCK_FILE names, so a caller that moves the bench lock to a scratch file keeps the host's run lock. A
# test that runs a poor-network run names its own run lock here, next to its scratch bench lock.
readonly BENCH_RUN_LOCK_FILE="${BENCH_RUN_LOCK_FILE:-$BENCH_USER_HOME/pn-runs/.bench-run.lock}"
# The bench's own wait. A holder with another wait passes it to bench_lock_within.
readonly BENCH_LOCK_WAIT_SECONDS=7200
# The status flock uses when the wait runs out.
readonly BENCH_LOCK_TIMEOUT_EXIT=75
# The lookups bench_lock_holder makes when the holder it finds exits while its /proc files are read and the lock stays
# held. Each lookup names the process that holds the lock by then; the last lookup's failure is the one reported.
readonly BENCH_LOCK_HOLDER_ATTEMPTS=3

# bench_lock_within <wait seconds> <command> [args...]: exec the command under the bench lock, waiting up to the wait.
bench_lock_within() {
  local wait_seconds=$1
  shift
  # The bench creates the lock's directory, so the lock is the bench's own and no caller prepares it.
  mkdir -p "$(dirname "$BENCH_LOCK_FILE")" || return $?
  # -o keeps the lock in flock's own process, so no process of the command holds it past the command's end.
  exec flock -o -w "$wait_seconds" -E "$BENCH_LOCK_TIMEOUT_EXIT" "$BENCH_LOCK_FILE" "$@"
}

# bench_lock <command> [args...]: exec the command under the bench lock, waiting up to BENCH_LOCK_WAIT_SECONDS for it.
bench_lock() {
  bench_lock_within "$BENCH_LOCK_WAIT_SECONDS" "$@"
}

# bench_run_lock_run <wait seconds> <command> [args...]: run the command under the run lock and return its status.
# flock holds the lock in its own process. -o closes the lock's descriptor in the command, so a child the command
# leaves running (a leftover Chrome, say) does not hold the run lock. flock forwards no signal, so this shell passes a
# TERM, INT or HUP on to the command and returns only after the command has ended. A signal that arrives before the
# command starts ends flock, so the command never starts. flock exits BENCH_LOCK_TIMEOUT_EXIT, without a message, when
# the wait runs out.
bench_run_lock_run() {
  local wait_seconds=$1 signal flock_pid status=0
  shift
  mkdir -p "$(dirname "$BENCH_RUN_LOCK_FILE")" || return $?
  # The subshell restores the default INT: a background job starts with it ignored, and the command must get it as a
  # signal it can trap.
  (trap - INT; exec flock -o -w "$wait_seconds" -E "$BENCH_LOCK_TIMEOUT_EXIT" "$BENCH_RUN_LOCK_FILE" "$@") &
  flock_pid=$!
  for signal in TERM INT HUP; do
    # flock's only child is the command. With no child yet, flock itself gets the signal, and the command never starts.
    trap "pkill -$signal -P $flock_pid || kill -$signal $flock_pid 2>/dev/null || :" "$signal"
  done
  # A signal interrupts wait, so the loop waits again until flock has exited and holds no lock.
  while :; do
    status=0
    wait "$flock_pid" || status=$?
    kill -0 "$flock_pid" 2>/dev/null || break
  done
  trap - TERM INT HUP
  return "$status"
}

# bench_lock_hold <wait seconds>: hold the bench lock on this shell's file descriptor 9 until the shell exits, so every
# process the shell starts lives under it. Returns flock's status: BENCH_LOCK_TIMEOUT_EXIT when the wait runs out.
bench_lock_hold() {
  mkdir -p "$(dirname "$BENCH_LOCK_FILE")" || return $?
  exec 9>"$BENCH_LOCK_FILE"
  bench_lock_fd_take 9 "$1"
}

# bench_lock_path: print the lock file's path, creating its directory. A holder that opens the file itself (bench.mjs)
# takes the path from here, so it never names the file.
bench_lock_path() {
  mkdir -p "$(dirname "$BENCH_LOCK_FILE")" || return $?
  printf '%s\n' "$BENCH_LOCK_FILE"
}

# bench_lock_fd_take <fd> <wait seconds>: wait for the bench lock on an open descriptor. The lock belongs to the open file
# description, not to this flock process, so it stays held after flock exits, until the holder releases it or closes the
# descriptor's last copy. Returns BENCH_LOCK_TIMEOUT_EXIT when the wait runs out.
bench_lock_fd_take() {
  # 4026531836 is the inode the kernel gives the host's own PID namespace.
  if [[ $(readlink /proc/self/ns/pid) == 'pid:[4026531836]' ]]; then
    flock -w "$2" -E "$BENCH_LOCK_TIMEOUT_EXIT" "$1"
    return
  fi
  # Inside a PID namespace (remote-run starts a command in one on a kernel below Landlock ABI 6), /proc/locks omits a
  # lock, and the queue behind it, once the process that took it has exited. The taker there stays alive: it closes its
  # copy of the descriptor, so it holds nothing, and it ends when /proc/locks no longer lists its lock.
  local status
  read -r status < <(exec perl -MTime::HiRes=alarm -e '
    my ($fd, $wait, $timeout_status) = @ARGV;
    open my $lock, "+<&=", $fd or die "bench lock: cannot open descriptor $fd: $!\n";
    $SIG{ALRM} = sub { print "$timeout_status\n"; exit };
    alarm $wait if $wait > 0;
    flock $lock, $wait > 0 ? 2 : 6 or do { print $wait > 0 ? "1\n" : "$timeout_status\n"; exit };
    alarm 0;
    close $lock;
    print "0\n";
    open STDOUT, ">", "/dev/null";
    open STDERR, ">", "/dev/null";
    while (1) {
      open my $locks, "<", "/proc/locks" or last;
      grep(/ FLOCK .* $$ /, <$locks>) or last;
      select undef, undef, undef, 0.05;
    }
  ' "$1" "$2" "$BENCH_LOCK_TIMEOUT_EXIT")
  return "${status:-1}"
}

# bench_lock_fd_release <fd>: release the bench lock held through an open descriptor.
bench_lock_fd_release() {
  flock -u "$1"
}

# _bench_lock_dev_inode [file]: print the device and inode of a lock file (the bench lock when no file is named) as
# /proc/locks and fdinfo write them, `<major>:<minor>:<inode>`, with the device numbers in hex. The file is read for its
# device and inode only.
_bench_lock_dev_inode() {
  local file=${1:-$BENCH_LOCK_FILE} device inode major minor
  device=$(stat -c '%D' -- "$file") || return $?
  inode=$(stat -c '%i' -- "$file") || return $?
  # st_dev packs the major and minor the way glibc's makedev does; the kernel prints both in hex.
  device=$((16#$device))
  major=$(( ((device >> 8) & 0xfff) | ((device >> 32) & ~0xfff) ))
  minor=$(( (device & 0xff) | ((device >> 12) & ~0xff) ))
  printf '%02x:%02x:%s\n' "$major" "$minor" "$inode"
}

# _bench_lock_entries [file]: print `hold <pid>` and `wait <pid>` for each FLOCK entry on a lock file's inode (the bench
# lock when no file is named) in /proc/locks. A blocked request is listed with `->` first, so its line names the waiter
# that has not taken the lock. The file is read for its device and inode only; the lock is never taken or released here.
#
# /proc/locks is read by one read call, through cat. A seq_file resumes its walk at a record index on each read call, so
# a read loop over the file drops or repeats records when another process takes or releases a lock while the loop runs.
_bench_lock_entries() {
  local file=${1:-$BENCH_LOCK_FILE}
  [[ -e $file ]] || return 0
  local wanted snapshot _id kind rest state pid _advisory _mode device_inode
  wanted=$(_bench_lock_dev_inode "$file") || return $?
  snapshot=$(cat /proc/locks) || return $?
  while read -r _id kind rest; do
    state=hold
    if [[ $kind == -\> ]]; then
      state=wait
      read -r kind rest <<<"$rest"
    fi
    [[ $kind == FLOCK ]] || continue
    read -r _advisory _mode pid device_inode _ <<<"$rest"
    if [[ $device_inode == "$wanted" ]]; then
      printf '%s %s\n' "$state" "$pid"
    fi
  done <<<"$snapshot"
  return 0
}

# _bench_lock_fd_holders <device:inode>: print the pid of each process that holds the bench lock through a
# descriptor, one per line, from the `lock:` lines of /proc/<pid>/fdinfo. The kernel lists a held lock in every
# descriptor that shares its open file description, so a process that inherited the descriptor is listed too. The pid
# inside the line is the flock helper's and may have exited, so each process is named from the fdinfo path its line
# came from. grep exits 2 when it cannot read a process that another user owns and still prints every match, so that
# status is not checked; a holder it cannot read leaves no candidate, and bench_lock_holder then fails.
_bench_lock_fd_holders() {
  local file
  while read -r file; do
    file=${file#/proc/}
    printf '%s\n' "${file%%/*}"
  done < <(grep -rlsE "^lock:.* FLOCK .* $1 " /proc/[0-9]*/fdinfo)
}

# _bench_lock_stat_fields <pid>: print the parent pid and the start time of a process, which are fields 4 and 22 of
# /proc/<pid>/stat. The start time is in clock ticks since boot. It prints nothing and exits 1 when the process is gone.
_bench_lock_stat_fields() {
  local stat fields
  if ! stat=$(exec 2>/dev/null; cat "/proc/$1/stat"); then
    return 1
  fi
  # The command name in field 2 is in parentheses and may hold spaces, so the fields start after its last ")". The first
  # of them is field 3, the state.
  read -r -a fields <<<"${stat##*) }"
  printf '%s %s\n' "${fields[1]}" "${fields[19]}"
}

# bench_lock_waiter_pids: print the pid of each process queued for the bench lock and not yet holding it, one per line.
bench_lock_waiter_pids() {
  local state pid
  while read -r state pid; do
    if [[ $state == wait ]]; then
      printf '%s\n' "$pid"
    fi
  done < <(_bench_lock_entries) || return $?
  return 0
}

# bench_lock_hold_pid [file]: print a pid that /proc/locks lists as holding a lock file (the bench lock when no file is
# named), or nothing when free. The step gate reads it while a process queued at its release waits, to tell a held lock
# from a free one.
bench_lock_hold_pid() {
  local file=${1:-$BENCH_LOCK_FILE} state pid holder_pid=''
  while read -r state pid; do
    if [[ $state == hold ]]; then
      holder_pid=$pid
    fi
  done < <(_bench_lock_entries "$file") || return $?
  if [[ -n $holder_pid ]]; then
    printf '%s\n' "$holder_pid"
  fi
}

# bench_lock_holder [file]: print the holder of a lock file (the bench lock when no file is named) as
# `<pid> start=<ticks> <command line>`, or print nothing when no process holds it. The holder is the process that opened
# the lock's descriptor, so it lives for the whole hold. The flock helper that took the lock exits at once, and
# /proc/locks names that helper, so the helper is never the holder; nor is a process that only inherited the descriptor.
# ticks is field 22 of /proc/<pid>/stat, the holder's start time in clock ticks since boot: a live process at <pid> with
# another start time is a reused pid. A waiting process is not the holder. The file is read for its device and inode
# only, and the lock is never taken or released here.
#
# A holder that exits while its /proc files are read has released the lock, or the lock passed to another process: one
# that inherited its descriptor, or one the scan passed before it took the lock. The lookup then checks the lock again:
# a free lock prints nothing, and a held lock is looked up anew, at most BENCH_LOCK_HOLDER_ATTEMPTS times.
bench_lock_holder() {
  local file=${1:-$BENCH_LOCK_FILE} attempt status
  for ((attempt = 1; attempt <= BENCH_LOCK_HOLDER_ATTEMPTS; attempt++)); do
    status=0
    _bench_lock_holder_attempt "$file" "$attempt" || status=$?
    if ((status != 2)); then
      return "$status"
    fi
  done
}

# bench_lock_holder_text [file]: the holder as a caller writes it into a message or a record: bench_lock_holder's line,
# nothing when no process holds the lock, or `unreadable: <reason>` on one line when the holder cannot be read, as when
# a signal scope hides another process's /proc files. The status is 0 in all three cases, so a failed lookup never ends
# a caller that only names the holder.
bench_lock_holder_text() {
  local holder reason
  if holder=$(bench_lock_holder "$@" 2>&1); then
    printf '%s\n' "$holder"
    return 0
  fi
  reason=${holder//$'\n'/ }
  printf 'unreadable: %s\n' "${reason:-the holder read failed without a message}"
}

# _bench_lock_holder_attempt <file> <attempt>: one lookup for bench_lock_holder. It prints the holder and returns 0, or
# prints nothing and returns 0 when the lock is free. It returns 2 when the lock stays held and this lookup names no
# holder, because the holder exited while its /proc files were read or the lock passed to a process the scan had
# passed; bench_lock_holder looks up again. On the last attempt it prints a message and returns 1.
_bench_lock_holder_attempt() {
  local file=$1 attempt=$2 cand ppid ticks cmdline dev_inode holder_pid vanished=''
  local best='' best_ticks=0
  local -a candidates=()
  local -A started=() parent=()
  holder_pid=$(bench_lock_hold_pid "$file") || return $?
  [[ -n $holder_pid ]] || return 0
  dev_inode=$(_bench_lock_dev_inode "$file") || return $?
  mapfile -t candidates < <(_bench_lock_fd_holders "$dev_inode")
  for cand in "${candidates[@]}"; do
    # A candidate that exits before its stat is read no longer holds the lock, so it is not named.
    if ! read -r ppid ticks < <(_bench_lock_stat_fields "$cand"); then
      vanished=$cand
      continue
    fi
    started[$cand]=$ticks
    parent[$cand]=$ppid
  done
  for cand in "${!started[@]}"; do
    # A process whose parent holds the descriptor too inherited it. A parent and the child it forks can share a clock
    # tick, so the parent test decides before the start time does.
    ppid=${parent[$cand]}
    if [[ -n ${started[$ppid]:-} ]]; then
      continue
    fi
    ticks=${started[$cand]}
    if [[ -z $best ]] || (( ticks < best_ticks )); then
      best=$cand
      best_ticks=$ticks
    fi
  done
  if [[ -z $best ]]; then
    # The fdinfo scan takes about a second; a lock released during the scan is now free, not unreadable. A lock still
    # held after a scan that named no holder was handed to a process the scan had passed, so a later scan names it.
    holder_pid=$(bench_lock_hold_pid "$file") || return $?
    [[ -n $holder_pid ]] || return 0
    if [[ -n $vanished ]]; then
      _bench_lock_holder_vanished "$attempt" "$vanished" stat
      return $?
    fi
    if ((attempt < BENCH_LOCK_HOLDER_ATTEMPTS)); then
      return 2
    fi
    printf 'bench lock: /proc/locks lists pid %s as the holder, but no process holds the descriptor of %s\n' \
      "$holder_pid" "$file" >&2
    return 1
  fi
  if ! cmdline=$(exec 2>/dev/null; tr '\0' ' ' <"/proc/$best/cmdline"); then
    holder_pid=$(bench_lock_hold_pid "$file") || return $?
    [[ -n $holder_pid ]] || return 0
    _bench_lock_holder_vanished "$attempt" "$best" 'command line'
    return $?
  fi
  printf '%s start=%s %s\n' "$best" "$best_ticks" "${cmdline% }"
}

# _bench_lock_holder_vanished <attempt> <pid> <what>: the lock stays held after the holder at <pid> exited
# while its <what> was read. Every attempt before the last returns 2, so bench_lock_holder looks up again.
# The last attempt prints the failure and returns 1.
_bench_lock_holder_vanished() {
  if (($1 < BENCH_LOCK_HOLDER_ATTEMPTS)); then
    return 2
  fi
  printf 'bench lock: holder pid %s exited while its %s was read\n' "$2" "$3" >&2
  return 1
}
