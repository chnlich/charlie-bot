#!/usr/bin/env bash
# One improve trial side: a serve trial (scripts/release/trial.sh --serve ... -- <command>) run from the trial's
# start to its stop. The round builds its server binaries before it calls this script, so the builds stay outside
# the side.
#
#   dev/improve/trial-side.sh <command> [args...]
#   dev/improve/trial-side.sh --serve [--tree-root <dir>] [--seed-home <dir>] [--in-caller-scope] \
#     [--rewrap-synthetic] <commit> <server binary> -- <command> [args...]
#
# The serve form runs the trial.sh of this revision, on the checkout that CHARLIEBOT_REPO_ROOT names, with the kit's
# charliebot (side_env_kit_cli) as its --helper-cli. No caller names a trial.sh: a serve side's trial.sh is never the
# tree's, so an argument before --serve, a trial.sh included, is refused.
#
# A serve trial side leaves one side record in $CHARLIEBOT_RELEASE_RUN_DIR. Each side run gets its own record, which
# dev/improve/side-record.sh writes, and the record holds these four lines:
#
#   commit=<the full sha that the trial serves: its <commit> argument>
#   binary_sha256=<sha256 of its <server binary>, taken as the trial command starts>
#   output=<the side's raw output directory, new for each side run>
#   exit_status=<the side's exit status: the command's, 75 when the lock wait runs out, 74 when a copy stops below the
#   free-space floor, or 128 plus the signal number
#   when a signal stopped the side>
#
# When the seed holds a usage ledger, the trial writes its week shift to usage-ledger-weeks in the side's output
# directory, and the record holds a fifth line before exit_status: usage_ledger_weeks=<the whole-number week shift>.
#
# A serve side passes the TARGET_FREE_FLOOR_MIB of target-cache.sh to trial.sh as --free-floor-mib. A copy that
# finds less free space on its filesystem than the floor stops the trial with exit 74 before it writes, and the record
# holds 74. The floor comes from target-cache.sh, not from the environment, so a caller cannot lower it with a variable.
#
# The command runs with IMPROVE_SIDE_OUTPUT and CHARLIEBOT_RELEASE_RUN_DIR set to the output directory, and it writes
# its raw output there. The commit and the binary come from the trial's own arguments, so the record names the binary
# that trial.sh serves. A lock timeout has no binary hash because the trial command never starts. A command without
# --serve runs as a side with no record.
#
# A serve side that runs with IMPROVE_MOCK_HOME set in its environment must take --seed-home. The trial seeds only from
# --seed-home, and its driver reads IMPROVE_MOCK_HOME, so a call without --seed-home exits 2 before the lock and the
# record, and starts no trial.
#
# --rewrap-synthetic (trial.sh's flag, with --seed-home) re-wraps the seed's synthetic pages into the trial copy with
# the charliebot beside the server binary, so the copy's pages carry the checkout's template. A serve side with that
# flag and no --seed-home exits 2 before the lock and the record, as the IMPROVE_MOCK_HOME case does.
#
# Before a serve side takes the lock, its <server binary> must be built from a tree that the side's commit matches in
# every file the server embeds at build time. The binary's source commit is in <binary>.source-commit, which
# dev/improve/side-build.sh writes; the embedded files are read from the two commits by dev/improve/embedded-files.mjs.
# A side that fails this check exits 2 with the refusal on stderr, names the embedded files and the remedy, and writes
# no record and starts no trial. side-binary.sh holds the check.
#
# A serve-trial side whose command names perf-side.sh is a page-load/perf measurement side. Before the side takes the
# bench lock, writes its side record or starts any trial, server or browser work, the preload-pair dry run included,
# it reads the second field of the local host's /proc/loadavg, the five-minute load average, through
# dev/improve/side-capacity.sh. At 10.00 or higher the side waits there, reading the load again every 15 s, and goes
# on at the first reading under 10. After IMPROVE_TRIAL_LOAD_WAIT_SECONDS (default 900) of waiting the side exits 10:
# stderr carries `capacity-skip`, the host's hostname, the last load5, the fixed threshold 10, that the measurement side
# was not started and the seconds waited. A load that cannot be read or parsed exits 3 as a preflight failure, distinct
# from the capacity skip. A signal during the wait ends the side with 128 plus its number. The threshold is 10 for
# every direction; no setting names it. A waiting side holds no bench lock, and these exits come before the side
# record, so no record holds them and no trial, server or browser work starts. Below 10 the side proceeds at once, and
# a serve side that is no perf measurement never reads the load.
#
# IMPROVE_TRIAL_USE_LOCK chooses whether the side holds the host's bench lock around its command. 1, the default,
# holds the lock: the side waits at most IMPROVE_TRIAL_LOCK_WAIT_SECONDS (default 900, the round's 15 minutes) for
# it. When the wait runs out, the command does not run: the side prints its stop reason on stderr and exits with
# BENCH_LOCK_TIMEOUT_EXIT. 0 is available only to improve-ux sides, which never wait for the lock and never refuse to
# start because of it. Such a side writes the lock's holder, or none, at its start and at its end to a bench-lock
# record under $CHARLIEBOT_RELEASE_RUN_DIR; when the holder cannot be read, it writes that unreadable holder with the
# reader's reason, and it runs its command anyway. The side serves on a port range the bench's default does not use.
# Either way the side exits with the command's exit code. The lock and its flock call belong to
# dev/poor-network/lock.sh; the poor-network bench's own sides take the same lock with their own wait.
# A command that runs first-screen-side.sh refuses 0: that side's timeline reports milliseconds, so it holds the lock.
#
# Lock-free serve sides in one round share serve-side.lock in the round's marker root, /tmp/improve-<direction>, which
# is outside the round's TMPDIR. A side holds it through the trial command, so the next side starts after the previous
# trial has stopped its server and scope.
#
# A signal stops the side. The trial runs as a process group of its own, and SIGTERM, SIGINT or SIGHUP goes to that
# group in one kill: each process of the trial at that moment gets the signal once, and a process that the trial starts
# after it gets none. The trial's own cleanup runs to its end and removes the trial tree and temp root: once cleanup
# starts, trial.sh ignores a further INT, TERM or HUP, and the cleanup's children inherit the ignore, so the side's own
# TERM does not stop the cleanup. The lock helper, which holds the lock until the trial has ended, gets the signal only
# while no trial runs.
# The side waits IMPROVE_TRIAL_STOP_WAIT_SECONDS (default 120) for the trial's processes to end, then SIGKILLs them.
# Once the job has ended, the side stops the trial's serve unit and removes the trial's tree and temp root, which the
# SIGKILL left. The helper ends after its trial and releases the lock. The side records exit_status as 128 plus the
# signal number, prints one line that names the signal, the trial pid (none when no pid was recorded) and what became of
# each path of a serve trial's tree and temp root (removed, or named with its reason when it stays), and exits with that
# status: 143 for SIGTERM. A signal that lands between the launcher's fork of the trial and its write of the trial pid
# still prints "none", since no pid was recorded. SIGKILL cannot be caught, so a SIGKILL to this script leaves its trial
# running, and trial.sh then refuses the next side for the same commit until the trial's paths are gone. landing.md's
# "A side past one tool call" section names the form that runs a side past one tool call.
#
# The side's marker lives in /tmp/improve-<IMPROVE_DIRECTION>, the round's own scratch directory, which the round runner
# exports as IMPROVE_DIRECTION. IMPROVE_SCRATCH_ROOT names the directory that holds it in place of /tmp, as it does for
# the runner. The marker is not under TMPDIR: the round's TMPDIR lost a side's marker while the side waited for the
# lock (improve-ux 20261120T1726Z), and a side outside a round has no direction to name. A lockless side's trial-pid
# file is a mktemp file under TMPDIR, where its trial tree also goes, so the marker root holds for a lockless side only
# the lock that the round's lockless sides share. A locked side keeps its trial-pid file in its marker directory.
set -uo pipefail

readonly SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
source "$SCRIPT_DIR/../poor-network/lock.sh"
source "$SCRIPT_DIR/side-record.sh"
source "$SCRIPT_DIR/side-binary.sh"
source "$SCRIPT_DIR/trial-serve-units.sh"
source "$SCRIPT_DIR/side-env.sh"
source "$SCRIPT_DIR/target-cache.sh"
source "$SCRIPT_DIR/side-capacity.sh"
# The variables let the tests shorten the two waits and switch the lock; a round leaves the waits unset.
readonly IMPROVE_TRIAL_LOAD_WAIT_SECONDS=${IMPROVE_TRIAL_LOAD_WAIT_SECONDS:-900}
readonly IMPROVE_TRIAL_LOCK_WAIT_SECONDS=${IMPROVE_TRIAL_LOCK_WAIT_SECONDS:-900}
readonly IMPROVE_TRIAL_USE_LOCK=${IMPROVE_TRIAL_USE_LOCK-1}
# A stop waits this long for the trial's processes to end after its signal, then SIGKILLs them. The stop test shortens
# it.
readonly IMPROVE_TRIAL_STOP_WAIT_SECONDS=${IMPROVE_TRIAL_STOP_WAIT_SECONDS:-120}
# trial.sh's default port range is the bench's. A side that runs beside the bench serves on this range instead, unless
# its caller names a range of its own.
readonly BESIDE_BENCH_PORT_MIN=18670
readonly BESIDE_BENCH_PORT_MAX=18689
# The trial.sh that a serve side runs: this revision's, under the kit root that the script's directory names. The root
# is normalized by cd, so the path names the kit's own file when the kit's dev/ tree is a link.
readonly SIDE_TRIAL_SCRIPT="$(cd "$SCRIPT_DIR/../.." && pwd)/scripts/release/trial.sh"
# The serve trial's commit, server binary and --tree-root (side_parse_serve) and the side record's paths
# (side_record_open). Each stays empty for a command that is not a serve trial.
SIDE_COMMIT=
SIDE_BINARY=
SIDE_TREE_ROOT=
SIDE_RECORD=
SIDE_OUTPUT=
# The trial-pid file: the launcher writes the trial's pid in the path that its first argument names, and
# side_trial_pid reads the same file. Empty until the side sets it: a lockless side before its launch, a locked side in
# its marker directory.
SIDE_TRIAL_PID_FILE=
# The bench-lock record of a side that runs beside the lock (IMPROVE_TRIAL_USE_LOCK=0). Empty for a locked side.
SIDE_LOCKLESS_RECORD=
# SIDE_JOB is the background job that runs the side's command. It heads a session of its own, so its pid is the session
# id of every process of the side and the process group id of the job's own processes. The job is a helper: the flock
# helper of a locked or serve side, or the launcher of a side without the lock or a record. The launcher starts the
# command, the trial, as a process group of its own in that session, so the stop signals the trial apart from the job.
SIDE_JOB=
# The launcher: a shell that starts its command as a process group of its own (job control on for that one start),
# writes the command's pid in the pid file that its first argument names, waits for it and exits with its status, or
# with 128 plus the signal number when a signal ended it, as flock reports it. Its remaining arguments are the command,
# which keeps the side's stdin, stdout and stderr. The wait's stderr is dropped: the shell reports a job that a signal
# ended there.
readonly TRIAL_GROUP_LAUNCH='set -m; "${@:2}" & printf "%s\n" "$!" >"$1"; set +m; wait "$!" 2>/dev/null'

if [[ ! $IMPROVE_TRIAL_LOCK_WAIT_SECONDS =~ ^[1-9][0-9]*$ ]]; then
  printf 'improve trial side: IMPROVE_TRIAL_LOCK_WAIT_SECONDS must be a positive number of seconds, got %s\n' \
    "$IMPROVE_TRIAL_LOCK_WAIT_SECONDS" >&2
  exit 2
fi
if [[ ! $IMPROVE_TRIAL_LOAD_WAIT_SECONDS =~ ^[1-9][0-9]*$ ]]; then
  printf 'improve trial side: IMPROVE_TRIAL_LOAD_WAIT_SECONDS must be a positive number of seconds, got %s\n' \
    "$IMPROVE_TRIAL_LOAD_WAIT_SECONDS" >&2
  exit 2
fi
if [[ ! $IMPROVE_TRIAL_STOP_WAIT_SECONDS =~ ^[1-9][0-9]*$ ]]; then
  printf 'improve trial side: IMPROVE_TRIAL_STOP_WAIT_SECONDS must be a positive number of seconds, got %s\n' \
    "$IMPROVE_TRIAL_STOP_WAIT_SECONDS" >&2
  exit 2
fi
if [[ ! $IMPROVE_TRIAL_USE_LOCK =~ ^[01]$ ]]; then
  printf 'improve trial side: IMPROVE_TRIAL_USE_LOCK must be 1 (hold the bench lock) or 0 (run beside it), got %s\n' \
    "$IMPROVE_TRIAL_USE_LOCK" >&2
  exit 2
fi
if (( $# == 0 )); then
  printf 'improve trial side: name the trial command to run under the bench lock\n' >&2
  exit 2
fi
# side_marker_root: name the round's marker root and make it: /tmp/improve-<IMPROVE_DIRECTION>, under IMPROVE_SCRATCH_ROOT
# when a test names one in place of /tmp. The marker root holds the side's marker, or for a lockless side the lock that
# the round's lockless sides share. Both lock modes call it after their own checks, so the direction check keeps its place.
side_marker_root() {
  if [[ ! ${IMPROVE_DIRECTION:-} =~ ^[a-z][a-z0-9_]*$ ]]; then
    printf 'improve trial side: IMPROVE_DIRECTION names the round direction, got %s\n' "${IMPROVE_DIRECTION:-}" >&2
    return 1
  fi
  if [[ ${IMPROVE_SCRATCH_ROOT-/tmp} != /?* ]]; then
    printf 'improve trial side: IMPROVE_SCRATCH_ROOT is not an absolute path: %s\n' "$IMPROVE_SCRATCH_ROOT" >&2
    return 1
  fi
  MARKER_ROOT="${IMPROVE_SCRATCH_ROOT-/tmp}/improve-$IMPROVE_DIRECTION"
  mkdir -p -- "$MARKER_ROOT" || return 1
}

# side_parse_serve <command args...>: for a serve trial, set SIDE_COMMIT and SIDE_BINARY from the arguments after its
# --serve: [--tree-root <dir>] [--seed-home <dir>] [--in-caller-scope] [--rewrap-synthetic] <commit> <server binary>
# -- <command>. A command without --serve leaves both empty. --serve must be the first argument: any argument before it,
# a trial.sh included, exits 2. Arguments of any other shape exit 2 before the side takes the lock, since trial.sh
# would refuse them.
side_parse_serve() {
  local -a args=("$@")
  local i=0 count=${#args[@]} commit binary seed_given= rewrap_given=
  while (( i < count )) && [[ ${args[i]} != --serve ]]; do
    i=$((i + 1))
  done
  (( i < count )) || return 0
  if (( i > 0 )); then
    printf 'improve trial side: --serve must be the first argument: the side runs the kit'\''s trial.sh,\n' >&2
    printf 'improve trial side: so no argument may come before it, a trial.sh included\n' >&2
    exit 2
  fi
  i=$((i + 1))
  while (( i < count )); do
    case ${args[i]} in
      --tree-root)
        SIDE_TREE_ROOT=${args[i + 1]:-}
        i=$((i + 2))
        ;;
      --seed-home)
        [[ -n ${args[i + 1]:-} ]] && seed_given=1
        i=$((i + 2))
        ;;
      --in-caller-scope) i=$((i + 1)) ;;
      --rewrap-synthetic) rewrap_given=1; i=$((i + 1)) ;;
      *) break ;;
    esac
  done
  commit=${args[i]:-}
  binary=${args[i + 1]:-}
  if (( i + 3 >= count )) || [[ ${args[i + 2]} != -- ]] \
    || [[ ! $commit =~ ^[0-9a-fA-F]{40}$ ]] || [[ -z $binary ]]; then
    printf 'improve trial side: a serve trial takes --serve [--tree-root <dir>] [--seed-home <dir>]' >&2
    printf ' [--in-caller-scope] [--rewrap-synthetic] <commit> <server binary> -- <command>\n' >&2
    exit 2
  fi
  if [[ -n ${IMPROVE_MOCK_HOME-} && -z $seed_given ]]; then
    printf 'improve trial side: IMPROVE_MOCK_HOME is set (%s), but --seed-home is not: pass --seed-home "$IMPROVE_MOCK_HOME"\n' \
      "$IMPROVE_MOCK_HOME" >&2
    exit 2
  fi
  if [[ -n $rewrap_given && -z $seed_given ]]; then
    printf 'improve trial side: --rewrap-synthetic re-wraps the seed pages, but --seed-home is not given\n' >&2
    printf 'improve trial side: pass --seed-home <dir>\n' >&2
    exit 2
  fi
  SIDE_COMMIT=${commit,,}
  SIDE_BINARY=$binary
}
side_parse_serve "$@"

# A serve-trial side whose command names perf-side.sh is a page-load/perf measurement. Its capacity gate runs before
# the preload dry run, the bench lock, the side record and any trial, server or browser work: at a load5 of 10.00 or
# more the side waits for a lower one and exits 10 as a capacity skip when the wait runs out, and a load that cannot be
# read exits 3 (dev/improve/side-capacity.sh).
if [[ -n $SIDE_COMMIT ]] && side_runs_perf_side "$@"; then
  side_capacity_gate "$IMPROVE_TRIAL_LOAD_WAIT_SECONDS"
fi

# side_preload_pair_row <args...>: print the row that a preload-pair side measures, and succeed, when the command is
# perf-side.sh with --preload-pair. Such a side runs its setup dry run (page-load/setup-check.mjs) before the bench
# lock; any other command runs none.
side_preload_pair_row() {
  local arg prev= is_perf=0 is_pair=0 row=
  for arg in "$@"; do
    [[ ${arg##*/} == perf-side.sh ]] && is_perf=1
    [[ $arg == --preload-pair ]] && is_pair=1
    [[ $prev == --only-row ]] && row=$arg
    prev=$arg
  done
  (( is_perf && is_pair )) || return 1
  printf '%s\n' "$row"
}
if preload_row=$(side_preload_pair_row "$@"); then
  # The dry run's HOME is a new empty directory, as the trial's replaced HOME is when the trial starts: the Chrome rule
  # then finds the bench build under it, or the POOR_NETWORK_CHROME that the environment names.
  setup_home=$(mktemp -d "${TMPDIR:-/tmp}/preload-setup.$$.XXXXXX") || exit 1
  if ! HOME=$setup_home node "$SCRIPT_DIR/page-load/setup-check.mjs" --only-row "$preload_row"; then
    rm -rf -- "$setup_home"
    printf 'improve trial side stopped: the setup dry run failed; the bench lock was not taken\n' >&2
    exit 1
  fi
  rm -rf -- "$setup_home"
fi
if [[ -n $SIDE_COMMIT ]]; then
  # The serve command is the kit's trial.sh with the served checkout and the kit's charliebot named first; the caller's
  # arguments follow unchanged. An unset CHARLIEBOT_REPO_ROOT or IMPROVE_KIT_DIR stops the side here, by name.
  side_kit_cli=$(side_env_kit_cli) || exit 1
  set -- "$SIDE_TRIAL_SCRIPT" --serve --source-repo "$CHARLIEBOT_REPO_ROOT" --helper-cli "$side_kit_cli" \
    --free-floor-mib "$TARGET_FREE_FLOOR_MIB" "${@:2}"
fi
if [[ -n $SIDE_COMMIT && -z ${CHARLIEBOT_RELEASE_RUN_DIR:-} ]]; then
  printf 'improve trial side: a serve trial needs CHARLIEBOT_RELEASE_RUN_DIR for its side record\n' >&2
  exit 2
fi
# The server binary's source must match the side's commit in every file the binary embeds (side-binary.sh). The check
# runs before the lock and the record, so a refused side takes no screenshot.
if [[ -n $SIDE_COMMIT ]] && ! side_binary_check "$SIDE_COMMIT" "$SIDE_BINARY"; then
  exit 2
fi

# bench_lock_record <record file> <point>: append the bench lock's holder at one point of the side, start or end. An
# unreadable holder is recorded with the reader's reason, and the side goes on: a side beside the bench lock never waits
# for the lock and never refuses to run because of its holder.
bench_lock_record() {
  local holder
  holder=$(bench_lock_holder_text)
  if [[ $holder == unreadable:* ]]; then
    printf 'improve trial side: the bench lock holder at the side %s is unreadable; recorded with its reason\n' "$2" >&2
  fi
  printf '%s side %s: bench lock holder %s\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "$2" "${holder:-none}" >>"$1" \
    || return 1
  # The status is explicit: a bare return in a function that a trap handler calls returns the status of the command
  # that the trap interrupted, which a stop's interrupted wait makes 128 plus the signal number.
  return 0
}

# open_side_record: for a serve trial, create its side record and export its output directory to the command.
open_side_record() {
  [[ -n $SIDE_COMMIT ]] || return 0
  side_record_open "$CHARLIEBOT_RELEASE_RUN_DIR" "$SIDE_COMMIT" || exit 1
  export IMPROVE_SIDE_OUTPUT=$SIDE_OUTPUT
}

# close_side_record <exit status>: end a serve trial's side record with the side's exit status.
close_side_record() {
  [[ -n $SIDE_RECORD ]] || return 0
  side_record_take_ledger_weeks "$SIDE_RECORD" "$SIDE_OUTPUT" || exit 1
  side_record_close "$SIDE_RECORD" "$1" || exit 1
}

# side_procs: print `<pid> <parent pid> <process group> <session>` for each live process, one per line. A zombie is not
# live. The scan reads /proc only, so it neither starts a process nor takes a lock.
side_procs() {
  local stat_path stat pid state ppid pgrp sid rest
  for stat_path in /proc/[0-9]*/stat; do
    # A process that exits during the scan has no stat file left, so its read fails and the scan skips it.
    read -r stat 2>/dev/null <"$stat_path" || continue
    pid=${stat_path#/proc/}
    pid=${pid%/stat}
    # The command name in field 2 is in parentheses, so the fields start after its last ")".
    rest=${stat##*\) }
    read -r state ppid pgrp sid _ <<<"$rest"
    if [[ $state == [ZX] ]]; then
      continue
    fi
    printf '%s %s %s %s\n' "$pid" "$ppid" "$pgrp" "$sid"
  done
}

# side_session_pids: print the pid of each live process of the side's session: the job, its launcher and the trial's
# processes. The job is listed by its pid as well, for the moment before its setsid makes it the session's leader. A
# process that leaves the session (setsid) is not listed.
side_session_pids() {
  local pid ppid pgrp sid
  while read -r pid ppid pgrp sid; do
    if [[ $sid == "$SIDE_JOB" || $pid == "$SIDE_JOB" ]]; then
      printf '%s\n' "$pid"
    fi
  done < <(side_procs)
}

# side_trial_groups: print each process group of the side's session other than the job's: the trial's group, and any
# group that a process of the trial started.
side_trial_groups() {
  local pid ppid pgrp sid
  local -A seen=()
  while read -r pid ppid pgrp sid; do
    if [[ $sid == "$SIDE_JOB" && $pgrp != "$SIDE_JOB" && -z ${seen[$pgrp]-} ]]; then
      seen[$pgrp]=1
      printf '%s\n' "$pgrp"
    fi
  done < <(side_procs)
}

# side_trial_pid: print the trial's pid. The launcher writes it in the side's pid file as the trial starts, and the
# file holds it after a signal has reached the whole tree first: the job and the launcher are then gone, and the
# trial's leader is a child of init, so no leader's parent is a process of the job's group. When the file holds no
# pid, the trial's start and the write have not both happened, and the scan decides: it finds the leader of the group
# that the launcher started while the launcher runs, and nothing before the trial starts.
side_trial_pid() {
  local recorded
  recorded=$(cat -- "$SIDE_TRIAL_PID_FILE" 2>/dev/null)
  if [[ $recorded =~ ^[0-9]+$ ]]; then
    printf '%s\n' "$recorded"
    return 0
  fi
  local pid ppid pgrp sid
  local -A job_group=() leader_parent=()
  while read -r pid ppid pgrp sid; do
    [[ $sid == "$SIDE_JOB" ]] || continue
    if [[ $pgrp == "$SIDE_JOB" ]]; then
      job_group[$pid]=1
    elif [[ $pid == "$pgrp" ]]; then
      leader_parent[$pid]=$ppid
    fi
  done < <(side_procs)
  for pid in "${!leader_parent[@]}"; do
    if [[ -n ${job_group[${leader_parent[$pid]}]-} ]]; then
      printf '%s\n' "$pid"
    fi
  done
}

# side_wait_session <seconds>: wait until no process of the side's session is left. The job holds the lock until it
# ends, so an empty session means the lock is free. It fails when processes remain at the bound.
side_wait_session() {
  local deadline=$((SECONDS + $1))
  while [[ -n $(side_session_pids) ]]; do
    if (( SECONDS >= deadline )); then
      return 1
    fi
    sleep 0.1
  done
}

# side_remaining_paths: print each path of a serve trial's tree and temp root that exists, one per line. The names are
# the ones that the header of scripts/release/trial.sh gives them from the commit, --tree-root and TMPDIR: with
# --tree-root the temp root is inside the tree, and without it the temp root is the tree's sibling
# t-<first 12 hex of the SHA-256 of "<uid> <commit>">. A side that is not a serve trial has no such path.
side_remaining_paths() {
  local tree temp_root= key path
  [[ -n $SIDE_COMMIT ]] || return 0
  if [[ -n $SIDE_TREE_ROOT ]]; then
    tree="${SIDE_TREE_ROOT%/}/trial-${SIDE_COMMIT:0:12}"
  else
    tree="${TMPDIR:-/tmp}/charliebot-release-trial-$(id -u)-${SIDE_COMMIT:0:12}"
    key=$(printf '%s %s\n' "$(id -u)" "$SIDE_COMMIT" | sha256sum) || return 1
    temp_root="${TMPDIR:-/tmp}/t-${key:0:12}"
  fi
  for path in "$tree" "$temp_root"; do
    if [[ -n $path && -e $path ]]; then
      printf '%s\n' "$path"
    fi
  done
}

# side_finish <exit status>: write the side's bench-lock end record, end its side record with the status, and exit.
side_finish() {
  local status=$1
  if [[ -n $SIDE_LOCKLESS_RECORD ]]; then
    bench_lock_record "$SIDE_LOCKLESS_RECORD" end || status=1
  fi
  close_side_record "$status"
  exit "$status"
}

# side_clear_killed_trial <trial pid>: clear what a SIGKILL left of a serve trial, once the job has ended. The trial's
# serve unit is stopped by the trial's pid, and then each path of the trial's tree and temp root that exists is removed.
# Prints one phrase on stdout that says what became of the unit and of each path. Returns 1 when the unit or a path
# stays, and prints that failure on stderr with its reason.
side_clear_killed_trial() {
  local trial=$1 unit_failure='' path removal failed=0 joined
  local remaining
  local -a removed=() kept=()
  if [[ -n $trial ]] && ! unit_failure=$(stop_trial_serve_units "$trial" 2>&1); then
    unit_failure=${unit_failure//$'\n'/ }
    failed=1
  fi
  if ! remaining=$(side_remaining_paths); then
    printf 'improve trial side: the temp root of the trial cannot be named: sha256sum failed\n' >&2
    return 1
  fi
  while IFS= read -r path; do
    [[ -n $path ]] || continue
    if removal=$(rm -rf -- "$path" 2>&1); then
      removed+=("$path")
    else
      printf 'improve trial side: cannot remove the trial path %s: %s\n' "$path" "${removal//$'\n'/ }" >&2
      kept+=("$path ($removal)")
      failed=1
    fi
  done <<<"$remaining"
  if [[ -n $unit_failure ]]; then
    printf 'the trial serve unit did not stop (%s); ' "$unit_failure"
  else
    printf 'the trial serve unit, if it had one, is stopped; '
  fi
  if (( ${#kept[@]} > 0 )); then
    joined=$(IFS=', '; printf '%s' "${kept[*]}")
    printf 'these trial paths remain: %s' "$joined"
  elif (( ${#removed[@]} > 0 )); then
    joined=$(IFS=', '; printf '%s' "${removed[*]}")
    printf 'these trial paths were removed: %s' "$joined"
  else
    printf 'no trial path remained'
  fi
  return $(( failed ))
}

# side_stop <signal name> <signal number>: stop the side for a signal. The signal goes to each of the trial's groups in
# one kill, and to the job's group once while no trial group runs. A group that appears after the trial's groups got it
# comes from a process of the trial, and it gets none. The side watches the session until it is empty; at the bound, it
# SIGKILLs every process of the session but the job, which ends after its trial and frees the lock. Once the job has
# ended after a SIGKILL, the side clears the trial's serve unit and paths. The stop line names the trial pid and what
# became of each trial path, and the side records the stop with its exit status.
side_stop() {
  local name=$1 status=$(( 128 + $2 )) trial detail group pid adopted deadline remaining escalated=0
  local trial_signalled=0 job_signalled=0 cleared=0 killed_detail refreshed
  local -a groups=() members=()
  # A stop runs to its end: a second signal during it does not restart the sequence or interrupt its teardown.
  trap '' INT TERM HUP
  if [[ -z $SIDE_JOB ]]; then
    # A signal can land between the job's start and the assignment of its pid. The side starts no other background
    # process, so the side's only child is then the job.
    adopted=$(pgrep -P "$$") || adopted=
    SIDE_JOB=${adopted%%$'\n'*}
  fi
  if [[ -z $SIDE_JOB ]]; then
    printf 'improve trial side stopped by %s: trial pid none; the side had no job to stop\n' "$name" >&2
    side_finish "$status"
  fi
  trial=$(side_trial_pid)
  detail='the trial ended after the signal'
  if [[ -z $trial ]]; then
    detail='the trial had not started'
  fi
  deadline=$((SECONDS + IMPROVE_TRIAL_STOP_WAIT_SECONDS))
  while :; do
    if (( trial_signalled == 0 )); then
      mapfile -t groups < <(side_trial_groups)
      if (( ${#groups[@]} > 0 )); then
        trial_signalled=1
        for group in "${groups[@]}"; do
          # One kill reaches every process of the group at once, a process that forks during it included. A group that
          # ended since the scan needs no signal, so the kill's failure is not an error.
          kill -s "$name" -- "-$group" 2>/dev/null
        done
      elif (( job_signalled == 0 )); then
        job_signalled=1
        # Until its setsid runs, the job heads no group, and its pid takes the signal.
        kill -s "$name" -- "-$SIDE_JOB" 2>/dev/null || kill -s "$name" -- "$SIDE_JOB" 2>/dev/null
      fi
    fi
    if [[ -z $(side_session_pids) ]]; then
      break
    fi
    if (( SECONDS >= deadline )); then
      escalated=1
      break
    fi
    sleep 0.1
  done
  if (( escalated == 1 )); then
    detail="the trial did not end within $IMPROVE_TRIAL_STOP_WAIT_SECONDS s, so SIGKILL ended its processes"
    # The trial's pid file is written as the trial starts, so a trial that started after the first look is named now.
    refreshed=$(side_trial_pid)
    if [[ -n $refreshed ]]; then
      trial=$refreshed
    fi
    mapfile -t groups < <(side_trial_groups)
    for group in "${groups[@]}"; do
      # A group or a process that ended since the scan needs no KILL, as in the signal loop above.
      kill -s KILL -- "-$group" 2>/dev/null
    done
    mapfile -t members < <(side_session_pids)
    for pid in "${members[@]}"; do
      if [[ $pid != "$SIDE_JOB" ]]; then
        kill -s KILL -- "$pid" 2>/dev/null
      fi
    done
  fi
  if ! side_wait_session 10; then
    printf 'improve trial side: processes of the job %s remain after the stop\n' "$SIDE_JOB" >&2
    status=1
  elif (( escalated == 1 )); then
    # The job has ended, so the trial's processes are gone and the lock is free: the side clears what the SIGKILL left.
    if ! killed_detail=$(side_clear_killed_trial "$trial"); then
      status=1
    fi
    detail+="; $killed_detail"
    cleared=1
  fi
  if (( cleared == 0 )); then
    if ! remaining=$(side_remaining_paths); then
      printf 'improve trial side: the temp root of the trial cannot be named: sha256sum failed\n' >&2
      status=1
    fi
    if [[ -n $remaining ]]; then
      detail+="; these trial paths remain: ${remaining//$'\n'/, }"
    fi
  fi
  printf 'improve trial side stopped by %s: trial pid %s; %s\n' "$name" "${trial:-none}" "$detail" >&2
  side_finish "$status"
}

# The stop traps are set before any side work, so a signal from the first line of the side reaches side_stop.
trap 'side_stop TERM 15' TERM
trap 'side_stop INT 2' INT
trap 'side_stop HUP 1' HUP

# side_runs_first_screen <args...>: succeed when an argument names first-screen-side.sh, the first-screen side's driver.
# That side's timeline reports milliseconds, so it holds the bench lock (landing.md's "The lock of a side").
side_runs_first_screen() {
  local arg
  for arg in "$@"; do
    if [[ ${arg##*/} == first-screen-side.sh ]]; then
      return 0
    fi
  done
  return 1
}

if (( IMPROVE_TRIAL_USE_LOCK == 0 )); then
  if [[ ${IMPROVE_DIRECTION:-} != ux ]]; then
    printf 'improve trial side: IMPROVE_TRIAL_USE_LOCK=0 requires IMPROVE_DIRECTION=ux\n' >&2
    exit 2
  fi
  if side_runs_first_screen "$@"; then
    printf 'improve trial side: first-screen-side.sh holds the bench lock; IMPROVE_TRIAL_USE_LOCK=0 is refused\n' >&2
    exit 2
  fi
  if [[ -z ${CHARLIEBOT_RELEASE_RUN_DIR:-} ]]; then
    printf 'improve trial side: IMPROVE_TRIAL_USE_LOCK=0 needs CHARLIEBOT_RELEASE_RUN_DIR for its record\n' >&2
    exit 2
  fi
  export TRIAL_PORT_MIN=${TRIAL_PORT_MIN:-$BESIDE_BENCH_PORT_MIN}
  export TRIAL_PORT_MAX=${TRIAL_PORT_MAX:-$BESIDE_BENCH_PORT_MAX}
  mkdir -p -- "$CHARLIEBOT_RELEASE_RUN_DIR" || exit 1
  SIDE_LOCKLESS_RECORD=$(mktemp "$CHARLIEBOT_RELEASE_RUN_DIR/bench-lock-$(date -u +%Y%m%dT%H%M%SZ).XXXXXX") || exit 1
  bench_lock_record "$SIDE_LOCKLESS_RECORD" start || exit 1
  # The launcher writes the trial's pid here as the trial starts. The file lives under TMPDIR, not the marker root, and
  # goes when the side exits.
  SIDE_TRIAL_PID_FILE=$(mktemp "${TMPDIR:-/tmp}/trial-side.$$.XXXXXX") || exit 1
  trap 'rm -f -- "$SIDE_TRIAL_PID_FILE"' EXIT
  # The side's command under its launcher, which every job runs in place of the bare command. The launcher takes the pid
  # file as its first argument, so the trial and its server keep the side's environment.
  readonly -a TRIAL_LAUNCH=(bash -c "$TRIAL_GROUP_LAUNCH" improve-trial-side "$SIDE_TRIAL_PID_FILE" "$@")
  # Only a serve side takes the round's lock, in the marker root, so a side that runs no serve trial touches no marker.
  if [[ -n $SIDE_COMMIT ]]; then
    side_marker_root || exit 2
  fi
  open_side_record
  status=0
  if [[ -n $SIDE_RECORD ]]; then
    side_record_take_binary "$SIDE_RECORD" "$SIDE_BINARY" || status=$?
    if (( status == 0 )); then
      # Keep the lock in flock so a server left by failed cleanup cannot hold it from an inherited descriptor; the next
      # side must reach trial.sh's port-holder check and name the teardown defect.
      serve_lock="$MARKER_ROOT/serve-side.lock"
      (
        trap - INT
        CHARLIEBOT_RELEASE_RUN_DIR=$SIDE_OUTPUT exec setsid flock -o -x "$serve_lock" "${TRIAL_LAUNCH[@]}"
      ) &
      SIDE_JOB=$!
      wait "$SIDE_JOB" || status=$?
    fi
  else
    (
      trap - INT
      exec setsid "${TRIAL_LAUNCH[@]}"
    ) &
    SIDE_JOB=$!
    wait "$SIDE_JOB" || status=$?
  fi
  side_finish "$status"
fi

side_marker_root || exit 2
# A side that ends without its EXIT trap (a SIGKILL, a stopped scope) leaves its marker behind. The marker's name
# carries the side's pid, so a marker whose pid has no process is a dead side's: the side names it and removes it. Each
# side reads only its own marker, so a dead side's marker never counts as this side's start.
for stale_marker in "$MARKER_ROOT"/trial-side.*; do
  [[ -d $stale_marker ]] || continue
  stale_pid=${stale_marker##*/trial-side.}
  stale_pid=${stale_pid%%.*}
  [[ $stale_pid =~ ^[0-9]+$ && ! -d /proc/$stale_pid ]] || continue
  printf 'improve trial side: removed the marker of dead side %s: %s\n' "$stale_pid" "$stale_marker" >&2
  rm -rf -- "$stale_marker" || exit 1
done

if ! marker_dir=$(mktemp -d "$MARKER_ROOT/trial-side.$$.XXXXXX"); then
  exit 1
fi
started_marker="$marker_dir/started"
cleanup_marker() {
  rm -f -- "$SIDE_TRIAL_PID_FILE"
  if [[ -e $started_marker ]]; then
    rm -- "$started_marker"
  fi
  rmdir -- "$marker_dir"
}
trap cleanup_marker EXIT
# A locked side's trial-pid file sits in its marker directory, so cleanup_marker and the dead-side sweep remove it with
# the marker. The launcher takes the path as its first argument, as the lockless side's does.
SIDE_TRIAL_PID_FILE=$marker_dir/trial-pid
readonly -a TRIAL_LAUNCH=(bash -c "$TRIAL_GROUP_LAUNCH" improve-trial-side "$SIDE_TRIAL_PID_FILE" "$@")

open_side_record

status=0
# The job heads a session of its own: setsid runs a bash that loads lock.sh and calls bench_lock_within, which execs
# flock in its place, so the lock's helper is the job. The helper's child takes the record's binary line once the lock
# is held, just before the command starts, so the hash names the binary that the trial starts with, not one from before
# the wait. The child then execs the launcher, which starts the trial.
(
  trap - INT
  exec setsid bash -c '. "$1"; shift; bench_lock_within "$@"' improve-trial-side-lock \
    "$SCRIPT_DIR/../poor-network/lock.sh" "$IMPROVE_TRIAL_LOCK_WAIT_SECONDS" bash -c \
    'started=$1; module=$2; record=$3; binary=$4; shift 4; : > "$started" || exit $?
     if [[ -n $record ]]; then
       source "$module" || exit $?
       side_record_take_binary "$record" "$binary" || exit $?
       export CHARLIEBOT_RELEASE_RUN_DIR=$IMPROVE_SIDE_OUTPUT
     fi
     exec "$@"' improve-trial-side "$started_marker" "$SCRIPT_DIR/side-record.sh" "$SIDE_RECORD" "$SIDE_BINARY" \
    "${TRIAL_LAUNCH[@]}"
) &
SIDE_JOB=$!
wait "$SIDE_JOB" || status=$?
if (( status == BENCH_LOCK_TIMEOUT_EXIT )) && [[ ! -e $started_marker ]]; then
  printf 'improve trial side stopped: the bench lock stayed held for %s s\n' "$IMPROVE_TRIAL_LOCK_WAIT_SECONDS" >&2
fi
side_finish "$status"
