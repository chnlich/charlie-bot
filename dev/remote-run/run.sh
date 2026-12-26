#!/usr/bin/env bash
# Sync the current tree to a build host, run one command there, and copy the results back.
#
#   run.sh <command> [args...]
#   run.sh --dry-run
#   run.sh --sweep
#   run.sh --pick-host [PATH]
#   run.sh -h | --help
#
# Called from the directory to run in. Inside a git worktree the sync covers the whole worktree;
# in any other directory it covers the current directory. Before each command the build host's trees are swept
# only when ENABLE_HOURLY_TREE_SWEEP is 0; by default the hourly handler runs --sweep instead. --dry-run runs the
# sweep as a report only, and --sweep runs it alone. The command's exit code comes back unchanged once the
# connectivity check has passed, 255 included; a failed copy-back is printed and does not replace a non-zero code, but
# a login link that stops the copy-back does (86).
# The build host is chosen by remote_run_select_host (build-hosts.sh): the listed host where the run's tree was used
# last, when that host answers, else the first listed host that answers. A command that takes a build slot leaves a host
# whose slots are all held for one with a free slot, except in a pinned or bench run. A command that needs the user
# service manager (module-checks.sh) takes only a host that does not put it in a PID namespace. A command with cargo
# needs room: a host can take the build when, after removing its own build directories, its free space reaches
# remote_run.min_free_gib GiB plus the growth of running builds (build-dirs.sh). A command with cargo also wants 25,000 MiB of MemAvailable: a host below it
# is passed over while another has both (build-hosts.sh). A command without cargo needs none and gets no room check. A
# host that shows a Tailscale login link is skipped at once.
# --pick-host prints the build host that a gate run pins (remote_run_pick_host): the first listed host, in order, that
# answers, has the executable file PATH when one is given (a path the host's shell expands, such as ~/.local/bin/x),
# and can take a build by the same rule, or REMOTE_RUN_BUILD_HOST when it is set. It runs no command, no sweep and no
# sync; a short tried host is cleaned as for a run that needs room.
# Exit 2 is this script's own refusal: an argument, configuration or module check, or a sync check. 86 is the exit
# when no listed host can take the build and one asked for a Tailscale login, and also when a login link stops the sync,
# the command or the copy-back after the host was chosen; 87 is the exit when none can take it otherwise. A pinned run's
# 87 names each other listed host that can take it, and a bench run's names none (remote_run_refuse in build-hosts.sh).
#
# -h or --help, given alone, prints the usage to stdout and exits 0. Any other first argument that
# starts with "-" exits 2 with the usage on stderr, except --dry-run and --sweep given alone, and --pick-host with at most
# one PATH. Both checks run before the config read, the sync, the sweep and every ssh call.
set -euo pipefail

# The usage lists the forms, when the sweep runs, and the exit codes. A refused argument prints it to stderr with
# `usage >&2`.
usage() {
  cat <<EOF
usage: $0 <command> [args...]
       $0 --dry-run
       $0 --sweep
       $0 --pick-host [PATH]
       $0 -h | --help

Syncs the current tree to a listed build host, runs <command> there, and copies the results back. A command with
cargo in one of its words needs room: a host can take the build when its free space reaches
remote_run.min_free_gib (default 100) GiB plus 120 GiB for the growth of running builds. A tried host removes its own
build directories, least recently used first, to reach that level. The host where the run's tree was used last is tried
first, then the listed hosts in order. A command with cargo also wants 25,000 MiB of MemAvailable: a host
below it is passed over, with nothing removed there, for one that has both the memory and the disk floor. When none has
both, the disk rule alone chooses, so memory never ends a run. A pinned or bench run stays and reports low memory. A
command without cargo needs no room: it goes to the host where
its tree was used last, else to the first listed host that answers, with no room check, even when that host is below
the floor.
A command that takes a build slot (cargo other than cargo fmt, uv run, uv sync, or a --cargo-build word) goes to the
host these rules pick when that host has a free slot, else to the next one that has room and a free slot; when none has
a free slot, the rules above stand. A pinned run, a bench run, --pick-host and a command that needs the user service
manager keep their host.
A command that needs a scope from the user service manager (a module check reports it) takes, under these rules, only a
host whose runs are not put in a PID namespace.
Before each command the run sweeps every listed build host's trees unless ENABLE_HOURLY_TREE_SWEEP is 1, which
leaves the sweep to the hourly handler. The pin is REMOTE_RUN_BUILD_HOST=<listed host> with ENABLE_BUILD_HOST_FAILOVER=0:
the command then goes to that host alone, and a refusal there names the other listed host that can take it. Without
the failover switch off, REMOTE_RUN_BUILD_HOST alone only puts that host first in the order.
The sweep removes a tree whose local directory is gone, a tree whose task is closed, and a tree unused for longer
than the retention age. Immediate removal keeps a tree with an untracked or uncommitted file that exists nowhere
else in its local directory; a gone directory cannot supply a matching copy. The retention age is 3 days unless
REMOTE_RUN_TREE_RETENTION_DAYS sets it. A tree in use or locked is kept, and an aged tree with uncommitted changes
is kept. After its trees, each listed host removes the build directories of the finished trees (closed task or gone local
directory) and then the least recently used ones until it has room, for --sweep, --dry-run, and a command that needs
room; a command without cargo removes none in that step.
--dry-run reports the trees the sweep would remove and the build directories each host would remove, and deletes
nothing. --sweep runs the sweep alone and prints how many trees it removed and kept. --pick-host prints the
build host that a gate run pins: the first listed host, in order, that answers, has the executable file PATH when one
is given, and can take a build (memory included, as above), or the host that REMOTE_RUN_BUILD_HOST names. It runs no other
step, but a short tried host is cleaned as for a run that needs room.

Exit codes: the command's own code, unchanged once a build host has answered, 255 included, and kept when the
copy-back of its changes fails (a login link that stops the copy-back gives 86 instead); 2 for this script's own
refusal: an argument, configuration or module check, or a sync check; 86 when no listed build host can take the build
and one asked for a Tailscale login link, or when a login link stops the sync, the command or the copy-back after the
host was chosen; 87 when none can take it otherwise, and a pinned run's 87 names the other listed host that can, and a
bench run's names none.
EOF
}

# The argument check runs first, so help and a refused argument read no config and make no ssh call.
if (( $# == 1 )) && [[ "$1" == -h || "$1" == --help ]]; then
  usage
  exit 0
fi
dry_run=0
sweep_only=0
pick_host=0
pick_executable=''
if (( $# == 0 )); then
  usage >&2
  exit 2
fi
if [[ "$1" == --pick-host ]] && (( $# <= 2 )); then
  pick_host=1
  pick_executable=${2-}
  if (( $# == 2 )) && [[ -z "$pick_executable" ]]; then
    usage >&2
    exit 2
  fi
  set --
elif [[ "$1" == -* ]]; then
  if (( $# != 1 )) || [[ "$1" != --dry-run && "$1" != --sweep ]]; then
    usage >&2
    exit 2
  fi
  case "$1" in
    --dry-run) dry_run=1 ;;
    --sweep) sweep_only=1 ;;
  esac
  set --
fi

SCRIPT_DIR=$(cd -- "$(dirname -- "$0")" && pwd -P)
source "$SCRIPT_DIR/common.sh"
source "$SCRIPT_DIR/browser.sh"
source "$SCRIPT_DIR/build-slots.sh"
source "$SCRIPT_DIR/build-hosts.sh"
source "$SCRIPT_DIR/build-dirs.sh"
source "$SCRIPT_DIR/closed-trees.sh"
source "$SCRIPT_DIR/sweep-shares.sh"
source "$SCRIPT_DIR/sweep.sh"
source "$SCRIPT_DIR/module-checks.sh"
source "$SCRIPT_DIR/base-commit.sh"

tree_retention_days=${REMOTE_RUN_TREE_RETENTION_DAYS-3}
if [[ ! "$tree_retention_days" =~ ^[1-9][0-9]*$ ]]; then
  printf 'remote-run: REMOTE_RUN_TREE_RETENTION_DAYS must be a positive whole number of days: %q\n' \
    "$tree_retention_days" >&2
  exit 2
fi

# ENABLE_HOURLY_TREE_SWEEP: 1 (or true, the default) leaves the sweep of a command's call to the hourly handler, which
# runs --sweep. 0 (or false) sweeps before each command, as the runner did before the hourly handler existed.
hourly_tree_sweep=${ENABLE_HOURLY_TREE_SWEEP-1}
case "$hourly_tree_sweep" in
  1|true) hourly_tree_sweep=1 ;;
  0|false) hourly_tree_sweep=0 ;;
  *)
    printf 'remote-run: ENABLE_HOURLY_TREE_SWEEP must be 1, true, 0 or false: %q\n' "$hourly_tree_sweep" >&2
    exit 2
    ;;
esac

remote_run_read_failover
remote_run_read_config
remote_run_validate_base
remote_run_local_preflight
remote_run_read_caller_host
if (( dry_run == 0 && sweep_only == 0 )); then
  remote_run_resolve_root
  sync_root=$REMOTE_RUN_WORKTREE_ROOT
  remote_run_tree_name
  tree_name=$REMOTE_RUN_TREE_NAME
else
  sync_root=''
  tree_name=''
fi

# --pick-host prints the build host that a gate run pins, and makes no other call: no module check, sweep or sync.
if (( pick_host )); then
  remote_run_pick_host "$pick_executable"
  printf '%s\n' "$REMOTE_RUN_HOST"
  exit 0
fi

# A tree without pyproject.toml has no Python project: its payload carries an empty Python version.
python_version=''
if (( dry_run == 0 && sweep_only == 0 )) && remote_run_has_python_project "$sync_root"; then
  remote_run_read_local_python_version "$sync_root"
  python_version=$REMOTE_RUN_LOCAL_PYTHON_VERSION
fi

# The module checks run before any remote call, so a refused run makes none. The connectivity checks come after the
# sweep, in remote_run_select_host: every later step needs the build host that they choose, and their stop text is what
# an agent follows when no listed host answers.
if (( dry_run == 0 && sweep_only == 0 )); then
  remote_run_module_checks "$sync_root" "$REMOTE_RUN_RELATIVE_DIR" "$@"
fi
handle_signal() {
  local status=$1 wait_status
  trap - TERM INT HUP
  if [[ -n "${REMOTE_RUN_SSH_PID:-}" ]] && kill -0 "$REMOTE_RUN_SSH_PID" 2>/dev/null; then
    kill -TERM "$REMOTE_RUN_SSH_PID"
    if wait "$REMOTE_RUN_SSH_PID"; then
      :
    else
      wait_status=$?
      printf 'run.sh: ssh guard stopped after signal (status %s)\n' "$wait_status" >&2
    fi
    REMOTE_RUN_SSH_PID=''
    if ! remote_run_capture "$(remote_run_stop_command "$base/tree-locks/$tree_name.lock")"; then
      printf 'run.sh: the command may still run on build host %s and hold tree %s\n' \
        "$REMOTE_RUN_HOST" "$tree_name" >&2
    fi
  fi
  exit "$status"
}
REMOTE_RUN_SSH_PID=''
trap 'handle_signal 143' TERM
trap 'handle_signal 130' INT
trap 'handle_signal 129' HUP

base=$(remote_run_base_path)

# REMOTE_RUN_SWEEP_BUDGET_SECS bounds a sweep from its start. Its listing and batch stop at their shares of the time
# after the closed roots read, and each host's room gets its part of what is left (sweep.sh). The hourly handler sets it
# below its own cap; a sweep from the shell or a command's sweep takes the default.
REMOTE_RUN_SWEEP_BUDGET_SECS=${REMOTE_RUN_SWEEP_BUDGET_SECS-570}
if [[ ! "$REMOTE_RUN_SWEEP_BUDGET_SECS" =~ ^[1-9][0-9]*$ ]]; then
  printf 'remote-run: REMOTE_RUN_SWEEP_BUDGET_SECS must be a positive whole number of seconds: %q\n' \
    "$REMOTE_RUN_SWEEP_BUDGET_SECS" >&2
  exit 2
fi
if [[ ! "$REMOTE_RUN_CLOSED_READ_LIMIT_SECS" =~ ^[1-9][0-9]*$ ]]; then
  printf 'remote-run: REMOTE_RUN_CLOSED_READ_LIMIT_SECS must be a positive whole number of seconds: %q\n' \
    "$REMOTE_RUN_CLOSED_READ_LIMIT_SECS" >&2
  exit 2
fi

# The sweep covers every listed build host. --dry-run and --sweep always sweep and then exit. A command's call sweeps
# only when ENABLE_HOURLY_TREE_SWEEP is 0; then a host that does not answer does not stop the command, and a failed
# sweep does. A command's call runs the cleaning pass on the hosts only when the command needs room there, so a command
# without cargo starts no cleaning pass; its call's sweep still removes trees (see the usage).
sweep_make_room=1
if (( dry_run == 0 && sweep_only == 0 )) && ! remote_run_command_needs_room "$@"; then
  sweep_make_room=0
fi
sweep_status=0
if (( dry_run || sweep_only || hourly_tree_sweep == 0 )); then
  remote_run_sweep_hosts "$dry_run" "$tree_retention_days" "$sync_root" "$tree_name" "$sweep_make_room" \
    || sweep_status=$?
fi
# A dry run ends here, with the sweep's status, as --sweep does.
if (( dry_run )); then
  remote_run_exit_after_sweep "$sweep_status"
fi
if (( sweep_only )); then
  sweep_cut_short=no
  sweep_closed_clause=''
  if (( REMOTE_RUN_SWEEP_UNDECIDED > 0 || REMOTE_RUN_SWEEP_ROOM_CUT == 1 || REMOTE_RUN_CLOSED_CUT == 1 )); then
    sweep_cut_short=yes
  fi
  if (( REMOTE_RUN_CLOSED_CUT == 1 )); then
    sweep_closed_clause=', closed task roots read cut short'
  fi
  sweep_lock_clause=''
  if [[ -n "$REMOTE_RUN_SWEEP_LOCK_HOST" ]]; then
    sweep_lock_clause=", the tree owner lock stayed held on $REMOTE_RUN_SWEEP_LOCK_HOST"
  fi
  printf 'sweep: removed %s trees, kept %s trees, not reached %s trees, room: %s, cut short: %s%s%s\n' \
    "$REMOTE_RUN_SWEEP_REMOVED" "$REMOTE_RUN_SWEEP_KEPT" "$REMOTE_RUN_SWEEP_UNDECIDED" \
    "${REMOTE_RUN_SWEEP_ROOM:-none}" "$sweep_cut_short" "$sweep_closed_clause" "$sweep_lock_clause"
  remote_run_exit_after_sweep "$sweep_status"
fi
if (( sweep_status != 0 )); then
  exit "$sweep_status"
fi

# The command goes to the build host that remote_run_select_host chooses; its name and free space go to stderr with the
# run's output. The command's words decide whether the run needs room on its host.
remote_run_select_host "$@"
remote_run_refresh_remote_exec || remote_run_exit_step "$?"
remote_run_toolchain_preflight || remote_run_exit_step "$?"
if [[ -n "$python_version" ]]; then
  remote_run_python_preflight "$python_version" || remote_run_exit_step "$?"
fi

exclude_args=(
  --exclude=/.git
  --exclude=/.venv/
  --exclude=__pycache__/
  --exclude=/rust/target/
  --filter=:-\ .gitignore
)
# rsync expands a leading ~ on the remote path itself; a $HOME would reach it unexpanded.
remote_tree="$REMOTE_RUN_HOST:~/$REMOTE_RUN_REMOTE_BASE/trees/$tree_name/"

marker_query=$(remote_run_owner_record_query "$base/tree-owners/$tree_name")
if remote_run_capture "$marker_query"; then
  existing_record=$REMOTE_RUN_OUTPUT
else
  status=$?
  printf 'sync: cannot inspect build host tree ownership (status %s): %s\n' "$status" "$REMOTE_RUN_OUTPUT" >&2
  remote_run_exit_step "$status"
fi
encoded_root=$(printf '%s' "$sync_root" | base64 -w0)
if [[ "$existing_record" != '__NO_LOCAL_ROOT_RECORD__' ]]; then
  if ! remote_run_parse_owner_record "$existing_record"; then
    printf 'sync: build host tree %s has an invalid owner record: %q\n' "$tree_name" "$existing_record" >&2
    exit 2
  fi
  if [[ "$REMOTE_RUN_OWNER_FORMAT" == legacy ]]; then
    if [[ "$REMOTE_RUN_OWNER_ROOT" != "$sync_root" ]]; then
      printf 'sync: build host tree %s belongs to legacy local directory %s, not %s\n' \
        "$tree_name" "$REMOTE_RUN_OWNER_ROOT" "$sync_root" >&2
      exit 2
    fi
  fi
  if [[ "$REMOTE_RUN_OWNER_FORMAT" == current && \
      ( "$REMOTE_RUN_OWNER_HOST" != "$REMOTE_RUN_CALLER_HOST" || "$REMOTE_RUN_OWNER_ROOT" != "$sync_root" ) ]]; then
    printf 'sync: build host tree %s belongs to caller host %s at %s; this run is caller host %s at %s\n' \
      "$tree_name" "$REMOTE_RUN_OWNER_HOST" "$REMOTE_RUN_OWNER_ROOT" "$REMOTE_RUN_CALLER_HOST" "$sync_root" >&2
    exit 2
  fi
  remote_check=$(remote_run_check_tree_command \
    "$REMOTE_RUN_CALLER_HOST" "$base/trees/$tree_name" "$encoded_root")
  if remote_run_capture "$remote_check"; then
    case "$REMOTE_RUN_OUTPUT" in
      ready|absent)
        ;;
      kept-locked)
        printf 'sync: kept build host tree %s because its activity lock is held\n' "$tree_name" >&2
        exit 2
        ;;
      kept-in-use:*)
        printf 'sync: kept build host tree %s because process %s uses it\n' \
          "$tree_name" "${REMOTE_RUN_OUTPUT#kept-in-use:}" >&2
        exit 2
        ;;
      *)
        printf 'sync: build host tree %s returned an unknown pre-sync check outcome: %q\n' \
          "$tree_name" "$REMOTE_RUN_OUTPUT" >&2
        exit 2
        ;;
    esac
  else
    status=$?
    printf 'sync: failed to check build host tree %s before replacing it (status %s): %s\n' \
      "$tree_name" "$status" "$REMOTE_RUN_OUTPUT" >&2
    remote_run_exit_step "$status"
  fi
fi

# The claim writes the owner record and creates the tree together, under the build host's owner lock. A claim that
# fails leaves neither, and one that stops after its record leaves a record the next sweep drops.
remote_claim=$(remote_run_claim_tree_command "$REMOTE_RUN_CALLER_HOST" "$base/trees/$tree_name" "$encoded_root")
if remote_run_capture "$remote_claim"; then
  :
else
  status=$?
  printf 'sync: cannot claim build host tree %s (status %s): %s\n' "$tree_name" "$status" "$REMOTE_RUN_OUTPUT" >&2
  remote_run_exit_step "$status"
fi

# The ignore rules reach rsync through one file, which the upload and the copy-back both read. As arguments, one per
# ignored path, they would pass the argument limit once the tree's build directory holds many files.
ignored_rules=$(mktemp)
trap 'rm -f -- "$ignored_rules"' EXIT
remote_run_collect_ignored_filters "$sync_root" "$tree_name" "$ignored_rules" || remote_run_exit_step "$?"
ignored_filter_args=(--filter=". $ignored_rules" "${REMOTE_RUN_IGNORED_FILTERS[@]}")

# Do not queue an upload behind a sweep lock: it could otherwise recreate the tree after that sweep removes it.
remote_rsync_path=$(printf 'flock -n -x -- "$HOME/%s/tree-locks/%s.lock" rsync' \
  "$REMOTE_RUN_REMOTE_BASE" "$tree_name")
if remote_run_rsync_capture --archive --delete "${exclude_args[@]}" "${ignored_filter_args[@]}" \
  --rsync-path="$remote_rsync_path" \
  --rsh "$REMOTE_RUN_RSYNC_RSH" "$sync_root/" "$remote_tree"; then
  :
else
  status=$?
  if (( status == REMOTE_RUN_TAILSCALE_STATUS )); then
    remote_run_exit_step "$status"
  fi
  printf 'sync: the local upload failed (status %s)\n' "$status" >&2
  exit "$status"
fi

# The upload excludes .git, so the remote tree has no history, and release tests that read git
# history fail with 128. Keep a synthetic commit and an origin/main ref in every synced tree, and
# refresh them after each upload so HEAD matches the uploaded files. A commit that finds nothing
# to commit exits 1, which is fine. The same command records the caller's origin commit and its tree in the synced
# repository's git config (remote_run_origin_command), so the bench host can name the commit this tree came from.
# A run that names origin/main instead points origin/main at the caller's merge base with origin/main, with the upload
# on top of it (base-commit.sh), so a base-relative check compares against the real base.
remote_run_read_origin
origin_command=$(remote_run_origin_command)
base_relative=0
if remote_run_names_origin_main "$@"; then
  base_relative=1
fi
if (( base_relative )); then
  remote_run_read_base_tree "$sync_root" || exit 2
  remote_run_ship_tree "$sync_root" "$base/trees/$tree_name" "$REMOTE_RUN_BASE_TREE" || remote_run_exit_step "$?"
  remote_commit_command=$(remote_run_base_commit_command "$base/trees/$tree_name" "$REMOTE_RUN_BASE_TREE" \
    "$origin_command")
else
  remote_commit_command="cd \"$base/trees/$tree_name\" || exit 2; if [[ ! -e .git ]]; then git init -q -b main || exit 2; fi; git add -A || exit 2; git -c user.name=remote-run -c user.email=remote-run@localhost commit -q -m 'remote-run sync' || [[ \$? -eq 1 ]]; git update-ref refs/remotes/origin/main HEAD; $origin_command"
fi
if remote_run_holds_fixture_tree "$sync_root"; then
  remote_run_ship_tree "$sync_root" "$base/trees/$tree_name" "$REMOTE_RUN_FIXTURE_TREE" || remote_run_exit_step "$?"
  remote_commit_command=$(remote_run_keep_fixture_command "$remote_commit_command")
fi
if remote_run_capture "$remote_commit_command"; then
  :
else
  status=$?
  if (( status == REMOTE_RUN_TAILSCALE_STATUS )); then
    remote_run_exit_step "$status"
  fi
  printf 'sync: the remote tree git history could not be prepared (status %s): %s\n' \
    "$status" "$REMOTE_RUN_OUTPUT" >&2
  exit "$status"
fi

# The build host owns the build outputs: keep rust/target there and drop the local copy after a
# successful upload, so a cargo command never leaves a second target tree on this host.
command_name=$1
if [[ "$command_name" == cargo ]]; then
  rm -rf -- "$sync_root/rust/target" || {
    printf 'cleanup: failed to delete the local rust/target after successful sync\n' >&2
    exit 2
  }
fi

# The payload's tree root carries a leading ~, which remote-exec.pl expands with its own $HOME.
remote_root="~/$REMOTE_RUN_REMOTE_BASE/trees/$tree_name"
relative_dir=$REMOTE_RUN_RELATIVE_DIR
shift
# Names this run's processes on the build host, for the stop of a signalled run.
REMOTE_RUN_ID=$$.$EPOCHSECONDS.$RANDOM$RANDOM
payload=$(remote_run_remote_payload "$remote_root" "$relative_dir" "$python_version" "$command_name" "$@")
remote_command=$(remote_run_remote_command "$payload" "$base/trees/$tree_name")
# ssh-guard runs as this shell's direct child. Backgrounding the stream would make a subshell the
# parent instead, and that subshell outlives a SIGKILLed run.sh, which keeps the remote command
# attached.
"$REMOTE_RUN_SCRIPT_DIR/ssh-guard.pl" --server-alive 3 "$REMOTE_RUN_HOST" "$remote_command" &
REMOTE_RUN_SSH_PID=$!
command_status=0
wait "$REMOTE_RUN_SSH_PID" || command_status=$?
REMOTE_RUN_SSH_PID=''

if (( command_status == REMOTE_RUN_TAILSCALE_STATUS )); then
  remote_run_exit_step "$command_status"
fi

# The command's changes come back to the caller's tree. A failed copy-back is printed, then the exit below decides the
# status: a command that exited non-zero keeps its own code, so a caller gates on the failure the command reported.
# A login link (86) from the copy-back wins over either, and then the command's changes stay on the build host, which the
# message says. A command that succeeded takes the copy-back's status.
copy_back_status=0
remote_run_collect_ignored_filters "$sync_root" "$tree_name" "$ignored_rules" || copy_back_status=$?
if (( copy_back_status == 0 )); then
  ignored_filter_args=(--filter=". $ignored_rules" "${REMOTE_RUN_IGNORED_FILTERS[@]}")
  remote_run_rsync_capture --archive --update "${exclude_args[@]}" "${ignored_filter_args[@]}" \
    --rsync-path="$remote_rsync_path" \
    --rsh "$REMOTE_RUN_RSYNC_RSH" "$remote_tree" "$sync_root/" || copy_back_status=$?
fi
if (( copy_back_status == REMOTE_RUN_TAILSCALE_STATUS )); then
  printf 'sync: the command finished on build host %s with status %s; its changes were not copied back\n' \
    "$REMOTE_RUN_HOST" "$command_status" >&2
  remote_run_exit_step "$copy_back_status"
fi
if (( copy_back_status != 0 )); then
  printf 'sync: the build host changes could not be copied back (status %s)\n' "$copy_back_status" >&2
fi
if (( command_status == 0 )); then
  exit "$copy_back_status"
fi
exit "$command_status"
