#!/usr/bin/env bash
# Switch the live CharlieBot server to an installed release and move the runtime clone to that release's commit.
#
#   scripts/switch-server.sh rust <full main commit> [--config FILE] [--pane PANE] [--approve-unaccounted-runs]
#
# The preflight checks the release, clone, runs and config, confirms the user manager answers, then asks
# start-server.sh to test its slices and scope, and checks that every switched-on session-weight switch
# (server.enable_session_cpu_weight, server.enable_session_io_weight, read through the release's `charliebot
# switch-helper`) has its controller in the agents slice's cgroup.controllers. The check runs before the install
# below, so the target's units must already be installed: scripts/release.sh installs them ahead of its install
# stage. The no-model preflight checks finish while the old server still serves. It refuses a clone whose HEAD is a
# branch other than main, a clone with local changes (it names the dirty paths), and a target commit that a fetch does
# not bring. A detached HEAD passes. Its scan refuses a restart while an improve loop's controller still
# runs in the server: the loop's active lock is present and the server pid its state names is live, whatever status the
# state file holds — `charliebot improve stop` writes `stopped` while the current iteration keeps running. Its last
# step runs each release's --check-config on an export of
# the commit that release starts on: the target's own commit, and the old release on OLD_SHA, the clone's commit, since
# the clone holds the old commit until the move. With --config FILE the target checks a home view with FILE as
# config.yaml, while the old release checks the unchanged home. After the stop the switch backs up config.yaml, logs
# the backup path and installs FILE; a switch back restores that backup before checking the old release.
# Before it stops the old server, the target's `switch-helper prewarm-checkpoints` builds the live home's fact
# checkpoints under CHARLIEBOT_SWITCH_PREWARM_WAIT_S (600 s): a timeout or failure is logged and the switch goes on. The
# switch then stops the old server, moves the clone with `git reset --keep <commit>` (forward or back), installs the
# target commit's slice units with scripts/install-slice-units.sh and reloads the user manager, starts the release,
# reads it back, probes a turn and checks a delegation. A refusal changes nothing and exits 1 with the refusing
# release's text, except that a missing helper binary exits 2 (below). The switch
# runs in a transient user unit (`systemd-run --user --wait`), because stopping the old server ends the master turn that
# started this command, and a kill of that command's process group, process tree or cgroup must not stop the switch.
# The command prints the log path, waits for the verdict and exits with it: 0 when the readback, the probe turn and the
# delegation check passed, whatever their cleanup left (the final line names each leftover); 2 when a check failed on
# the server's side and the switch switched back, so the previous
# implementation serves again; 3 when the switch back failed too, and the log ends with the state the server is in, and
# with the old release's refusal text when that is the cause; 4 when the switch completed but a recorded run died
# during it: the new server keeps serving, nothing is switched back, and the log names the run and its outcome; 5 when
# the switch back found that the old release refuses the home while the new release serves: the new release keeps
# serving, and the log names the failed step and the refusal text; 6 when the probe turn or the delegation check failed
# on the model's side after one retry: the new release keeps serving and the log names the check and the model's error;
# 7 when a commit the switch moved across fails its live capture stage (`scripts/live-capture.sh`): a View line the live
# server does not resolve, a capture that is not the app, a `judge` run failure, or a verdict that is not `shows`. The
# new release keeps serving, nothing is switched back, and the log names each failed commit with its reason. Each other
# commit keeps its captures and verdicts. Neither is a server fault. 8 when every commit's captures passed but the live
# judge waits for a live run, because the switch runs under a run that has ended: the live server refuses that run's
# token. The new release keeps serving, nothing is switched back, and the log names the command the waking run runs
# (`pending-judge.txt` in the stage directory). A recorded run that died during the switch exits 4 instead.
#
# The standing switch rule has two checks. Both run in the preflight, after the clone check and before any release is
# selected or the server stops. Check A (the prior switch accounted for every run): the prior switch is the newest
# switch record under CHARLIEBOT_LOG_DIR whose preflight passed, the switch that last moved the server. Each run in its
# `.runs` file must be reattached on the server that served when that switch ended: a task_recovery_resume record for
# it in that server's log, which `launch-has` reads. The readback adopts a run on that same record (`adopted`), so the
# two apply one rule: a refusal, an error or a quota end after the resume does not un-account a reattached run, whatever
# its later end. A run that kept running after the switch completed was reattached the same way. Or the new server
# relaunched it: a worker_spawned record for its thread (the run id) in that server's log. Or it must end with outcome
# success: the switch's own log says so (`readback: run <id> ended during the switch: outcome success`), or the run's
# own record holds success, because the prior readback may have logged the run died before the new server recorded its
# outcome. Or it must end failed on its own quota end, with a
# run of its session that the server started for it as a retry: `own_failure` reads that rule from the run's records,
# and the readback applies the same rule. Or a cancel closed it before the stop: its records name a cancel request,
# show it interrupted, and it ended before the prior switch's last `stopping the old server` line. The readback applies
# that rule too. The server is the first server log that holds a launch at or after the prior
# switch's last server stop, to the millisecond (its `stopping the old server` line, or its `no server listens` line),
# and no later than this check. The prior switch's log may end before that server starts: a switch killed after its
# stop leaves the server's launcher to start it. A prior switch with no stop, or no server log in that span, names the
# gap in its refusal. A run that is neither refuses the switch and is named. No switch record, or a record without its
# runs file, refuses it too.
# `--approve-unaccounted-runs` is the only override: pass it once the user approves the restart over the named runs.
# The `.runs` file holds every run live when the old server stops: the first read writes it, and a second read right
# before SIGTERM appends the runs that started since (`record_live_runs`). A refusal by the second read stops nothing.
# Check B (no concurrent release or switch) is the host release lock. The switch takes it in run_detached before the
# preflight, and scripts/release.sh takes it before its first stage, so a second release or switch exits at once while
# one holds the lock. The preflight therefore scans no processes.
# The cron prompt check (`switch-helper cron-prompts`) runs in the preflight after the target fetch: each prompt_file
# that a cron task file in the home names inside the runtime clone must be a file of the target commit. A missing one
# refuses the switch before anything stops, and the refusal names each missing file.
#
# The checks that need a model run after the readback, on the new server and the production home, so the release path
# ends at server_ready: the probe turn and the delegation check. Each wait is bounded from the measured times (see
# PROBE_WAIT_S and DELEGATION_WAIT_S below). A check that fails because the model service or the gateway failed —
# their error text names a 5xx, a rate limit, exhausted usage quota, an exhausted pool or an overloaded service — is a
# model-side failure. It is retried once, and a second such failure keeps the new release serving and exits 6, which
# leaves the decision to the release's operator. A check that fails any other way is a server-side failure, and the
# switch switches back. A check that hangs fails the same way, on its wait's bound. An unanswered request (HTTP 000) is
# retried until the check's own limit (PROBE_WAIT_S from the probe turn's start, DELEGATION_WAIT_S from the delegation
# check's start) before it counts as a failure; the bootstrap read after a success has OUTPUTS_READ_S of its own. A
# cleanup step after a check's verdict (scripts/switch/cleanup.sh) never changes the verdict: a step that fails or gets
# no answer is retried within PROBE_CANCEL_WAIT_S, and a leftover is named in a warning and in the final line.
#
# After the checks pass and before it reports SWITCH COMPLETE, the forward switch runs the live capture stage,
# `scripts/live-capture.sh`, over OLD_SHA..TARGET_SHA. The stage captures the live page of each `View:` trailer a commit
# carries at every window size, from the new server on 127.0.0.1, and judges each commit whose captures all pass. A
# `View (not-found):` trailer is neither captured nor judged: its commit fails `not-visible` when the live server does
# not know its session. A commit fails on its own: a view the live server does not resolve, a capture that is not the
# app (the access-key login page, for one), or a verdict other than `shows` fails that commit only, and the other
# commits keep their captures and verdicts. The stage names each failed commit with its reason. The switch then keeps
# the new release serving, switches nothing back, and exits 7. The captures stay under
# CHARLIEBOT_LOG_DIR/live-screenshots/<switch log name>/<commit>/. A switch under a run that has ended cannot judge
# (the live server refuses the run's token): the stage keeps the captures, writes the pending record, and the switch
# exits 8. The record's command finishes the judge from a live run (`scripts/live-capture.sh`, "pending command").
#
# The switch back is a switch to the previous release, run by that release's own scripts tree: the forward switch
# restores any --config backup, exports the previous commit's tree and runs its `switch-server.sh rust <previous
# commit>` (scripts/switch/back-run.sh). That run checks, stops, moves and reads back as any switch does. It skips the
# disk-read gate, which guards a cold start's reads, and it refuses the home when the previous release's --check-config
# does, before it stops the new release. The new release then keeps serving on the new config and the switch exits 5.
#
# The switch preflight reads the home, run records and API answers through the target release's `charliebot
# switch-helper` (rust/crates/app/cli/src/commands/switch_helper). A target that lacks its script's reads fails
# preflight with exit 2.
# The transient unit exports the target's scripts tree and the files outside it that the scripts read at run time
# (TARGET_TREE_FILES in scripts/switch/target-tree.sh), and runs its switch script with the runtime clone as its root.
# The caller run-kind gate reads its run from `/runs` through `scripts/release/executor.sh` with the run token.
#
# The probe turn runs after the readback, in a session of its own. That session and every session the delegation check
# opens name the backend `backends.calls.probe` of the home's config, so none falls back to the `new_session` backend
# the server would otherwise give them; the preflight refuses a config that names no such backend before it stops
# anything. The probe session is created with `status_checks` false, so its turn owes no status command. The probe
# passes once its run ends success with an assistant message, within PROBE_WAIT_S of the turn's start. A run
# that records its answer and then ends success closes by itself, so the probe does not stop it. A run that ends
# otherwise, that ends success with no assistant message, or that does not end within the wait, fails the probe. The
# archive then stops every run of the session that has not ended, and repeats the stop and the archive while the server
# answers 409: a follow-up run, such as the web reply nudge, can start after the turn. It reads run states and message
# roles only, so the model's text cannot fail a healthy server.
#
# The delegation check runs after the probe turn. The probe proves that the server answers. The check proves that the
# server creates a worktree on a repository and that the worker's shell runs there and returns output, which the probe
# does not exercise. The check opens a session of its own, then delegates one script-run task on the runtime clone, with
# base branch main and the probe backend. It waits up to CHARLIEBOT_SWITCH_DELEGATION_WAIT_S for its run to end. The
# run's event log gives the first tool result, and the check passes only when the run ends success with an assistant
# message, that first command was a shell command that did not error, printed output and ran in a worktree of the
# runtime clone, and the worktree the record names exists. A run that ends failed fails the check. When the wait ends
# first, the check fails: a backend whose event log holds no first-command cwd or no tool result is named with its
# backend. Pass or fail, its cleanup runs after the verdict: it stops any run that is still open, removes the worktree
# and its branch unless a live run still uses the worktree, and archives its session. A step that fails is retried, then
# left over as the probe's is.
#
# Environment: CHARLIEBOT_REPO_ROOT is the runtime clone this switch moves; unset means the script's parent
# directory, which only holds when the script sits inside the clone. A copy outside a checkout refuses an unset
# variable before any step. CHARLIEBOT_HOME (default ~/.charliebot),
# CHARLIEBOT_RELEASES_DIR (default ~/tools/charliebot-releases),
# CHARLIEBOT_LOG_DIR (default profile logs/server), CHARLIEBOT_TMUX_SOCKET (a tmux -L socket; unset means the default
# server, where the production pane runs). CHARLIEBOT_SWITCH_CTRL_C_WAIT_S, CHARLIEBOT_SWITCH_STOP_WAIT_S and
# CHARLIEBOT_SWITCH_READY_WAIT_S replace the 60 s, 60 s and 15 min waits. CHARLIEBOT_SWITCH_PROBE_WAIT_S and
# CHARLIEBOT_SWITCH_PROBE_CANCEL_WAIT_S replace the 90 s and 60 s probe waits. CHARLIEBOT_SWITCH_PREWARM_WAIT_S
# replaces the 600 s prewarm bound.
# CHARLIEBOT_SWITCH_DELEGATION_WAIT_S replaces the 150 s delegation wait. The tests shorten the stop, ready, probe and
# delegation waits. CHARLIEBOT_SWITCH_OUTCOME_WAIT_S replaces the 180 s readback wait for a run's outcome.
# CHARLIEBOT_SWITCH_DISK_QUIET_MB, CHARLIEBOT_SWITCH_DISK_WAIT_S and
# CHARLIEBOT_SWITCH_DISK_SAMPLE_S replace the disk preflight's 40 MB/s threshold, 15 min bound and 10 s sample window;
# CHARLIEBOT_SWITCH_DISKSTATS, CHARLIEBOT_SWITCH_MOUNTINFO, CHARLIEBOT_SWITCH_CGROUP_ROOT and CHARLIEBOT_SWITCH_PROC
# replace the /proc and /sys/fs/cgroup paths the disk preflight reads, so its tests inject their own.
# CHARLIEBOT_SWITCH_LAB_MARKS=1 logs a lab_mark line at each stage boundary (the preflight, the disk gate, the stop and
# the start) for a lab that times the flow; a switch without the variable logs no such lab_mark line.
# CHARLIEBOT_SYSTEMD_USER_DIR replaces the user manager's unit directory the slice units install into.
#
# The host release lock: one lock file per host, outside the repository, named once by scripts/release/lock.sh. The
# lock covers the switch from its preflight to its exit, including a switch back. The back run (scripts/switch/back-run.sh)
# uses the same lock API at a per-run path while the forward run retains the host lock. A caller that finds the host
# lock held exits 1 at once and prints the holder's record — script, commit, pid and start time — read from beside the
# lock; a holder that died left the lock free, because the lock is `flock` on an open descriptor.
#
# The disk preflight reads files only. It samples the root disk's read rate and waits while the rate stays above the
# threshold, up to the bound, logging why it waits. A quiet disk proceeds at once. On timeout the switch exits 1 with
# the old server untouched, and the log names the heaviest session cgroups and processes over the last sample with
# their bytes. Every switch also logs each charliebot-sess-* cgroup's read bytes before the old server stops and after
# the new server is ready. The threshold and bound are the 40 MB/s and 15 min the switch runbook has used live: the
# findings' 20 MB/s over 60 s sits inside the quiet tail of the 2026-10-29 incident (0.1-25 MB/s), where it would keep
# waiting after the reader ended, while 40 MB/s leaves at least 85 MB/s of the 125 MB/s volume for the boot's reads.
# A switch back skips the gate: the previous release starts from a page cache the new release's start has just filled,
# and the gate's bound would otherwise hold a switch back for up to its 15 minutes.
# A dry run of these readings, with no switch: source this file with any 40-hex commit and call `dry_run_disk`.
set -uo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# The clone this switch moves comes from the input, so a copy outside the clone runs it. Without the variable the
# script's parent directory is the clone, and that default holds only when the script sits inside a checkout. The
# checkout is the script's grandparent: a git directory, or the guide and the Rust workspace of an exported tree.
if [ -z "${CHARLIEBOT_REPO_ROOT:-}" ] && [ ! -e "$SCRIPT_DIR/../.git" ] \
  && { [ ! -f "$SCRIPT_DIR/../AGENTS.md" ] || [ ! -f "$SCRIPT_DIR/../rust/Cargo.toml" ]; }; then
  echo "switch-server.sh: CHARLIEBOT_REPO_ROOT is unset and the script is not inside a charlie-bot checkout:" \
    "$SCRIPT_DIR" >&2
  exit 1
fi
REPO_ROOT="${CHARLIEBOT_REPO_ROOT:-$SCRIPT_DIR/..}"
[ -d "$REPO_ROOT" ] || {
  echo "switch-server.sh: CHARLIEBOT_REPO_ROOT is not a directory: $REPO_ROOT" >&2
  exit 1
}
REPO_ROOT="$(cd "$REPO_ROOT" && pwd)"
export CHARLIEBOT_REPO_ROOT="$REPO_ROOT"
# The host release lock comes from scripts/release/lock.sh, the one definition: the detached run below takes the
# lock, and a sourced copy reaches none of it.
. "$SCRIPT_DIR/home-paths.sh"
. "$SCRIPT_DIR/release/lock.sh"
if ! . "$SCRIPT_DIR/release/executor.sh" || ! declare -F release_executor_check >/dev/null; then
  echo "switch-server.sh: cannot load release executor check from $SCRIPT_DIR/release/executor.sh" >&2
  exit 1
fi
# The config views and backup the switch moves, the live-run recorder, and the delegation check's removal step: each
# reads the switch's globals and calls the target release's `switch-helper` for its file and git steps.
. "$SCRIPT_DIR/switch/config.sh" || { echo "cannot load $SCRIPT_DIR/switch/config.sh" >&2; exit 1; }
. "$SCRIPT_DIR/switch/live-runs.sh"
# The readback's adoption of the runs the stop left, which waits for each one's outcome within OUTCOME_WAIT_S.
. "$SCRIPT_DIR/switch/readback.sh"
. "$SCRIPT_DIR/switch/delegation-removal.sh"
# The checks' requests (check_api retries an unanswered one until the check's limit) and their cleanup after their
# verdicts: each step is retried, and a leftover is named for the final line.
. "$SCRIPT_DIR/switch/check-request.sh"
. "$SCRIPT_DIR/switch/cleanup.sh"
# The switch back's hand-off to the previous release's own scripts tree.
. "$SCRIPT_DIR/switch/back-run.sh"
# The target scripts tree remains outside the checkout while the clone moves.
SLICE_INSTALL="$SCRIPT_DIR/install-slice-units.sh"
SYSTEMD_USER="$SCRIPT_DIR/systemd-user.sh"
HOME_DIR="$CHARLIEBOT_PROFILE_HOME"
TARGET_HOME="$HOME_DIR"
RELEASES_DIR="${CHARLIEBOT_RELEASES_DIR:-$CHARLIEBOT_RELEASES_HOME}"
LOG_DIR="${CHARLIEBOT_LOG_DIR:-$CHARLIEBOT_SERVER_LOG_HOME}"
CURRENT="$RELEASES_DIR/current"
CTRL_C_WAIT_S="${CHARLIEBOT_SWITCH_CTRL_C_WAIT_S:-60}"
STOP_WAIT_S="${CHARLIEBOT_SWITCH_STOP_WAIT_S:-60}"
READY_WAIT_S="${CHARLIEBOT_SWITCH_READY_WAIT_S:-900}"
# The prewarm's bound (prewarm_checkpoints). A timeout only costs the new server's boot its time, so the switch goes on.
PREWARM_WAIT_S="${CHARLIEBOT_SWITCH_PREWARM_WAIT_S:-600}"
# The probe turn's wait for its run to end success, from its message. The probe session turns its status checks off, so
# its turn ends after its reply. A full turn that still owes its status work ended 30.4 s after its message in a
# measured probe run (replay: test_probe_passes_the_measured_turn_end_under_the_default_wait). The default is 90 s, about
# three times that end, so a slow model call passes and a hung turn fails at the bound. A run that ends in error fails
# at once.
PROBE_WAIT_S="${CHARLIEBOT_SWITCH_PROBE_WAIT_S:-90}"
PROBE_CANCEL_WAIT_S="${CHARLIEBOT_SWITCH_PROBE_CANCEL_WAIT_S:-60}"
# Dispatch persists a failed run before it appends the assistant_error event to the session. Give that event one second
# to land before classifying a failure whose run log is empty.
SESSION_ERROR_WAIT_S=1
# The delegation check's wait for its run to end. It was 300 s, which held a switch on a hung check for five minutes.
# The measured checks since 2026-10-30 took 9.3 s at the median, 13.4 s at p90 and 65.6 s at their longest, measured to
# the first command (findings.md §1). The check now waits for the run to end, and the end is not in findings.md: runs of
# this task that ended on their own took 7.7 s at the median, 16.3 s at p95, and one of 92 took 112 s. 150 s leaves that
# longest run 38 s of room. With the probe's bound, a release whose checks both hang is switched back about 4 minutes
# after server_ready: 90 s + 150 s of waits and the switch back's stop, start and readback.
DELEGATION_WAIT_S="${CHARLIEBOT_SWITCH_DELEGATION_WAIT_S:-150}"
# The readback's wait, from its start, for the outcome of each run that ended during the switch with none recorded yet.
# The new server records those outcomes in its post-port launch pass, which can run after the readback. The wait ends at
# the first outcome, at a relaunch of the run, or at this bound (scripts/switch/readback.sh).
OUTCOME_WAIT_S="${CHARLIEBOT_SWITCH_OUTCOME_WAIT_S:-180}"
# The bootstrap read after a run's success runs to the wait's end or this many seconds from its own start, whichever
# is later. A success just before a wait's end still needs its read, and a read with time left keeps the wait's end.
OUTPUTS_READ_S=5
# The disk preflight. The threshold and bound are the values the switch runbook has used live; the sample window
# follows one boot's cold-read burst, about 36 s, so a sample responds within it.
DISK_QUIET_MB="${CHARLIEBOT_SWITCH_DISK_QUIET_MB:-40}"
DISK_WAIT_S="${CHARLIEBOT_SWITCH_DISK_WAIT_S:-900}"
DISK_SAMPLE_S="${CHARLIEBOT_SWITCH_DISK_SAMPLE_S:-10}"
DISK_REPORT_TOP="${CHARLIEBOT_SWITCH_DISK_REPORT_TOP:-10}"
DISKSTATS="${CHARLIEBOT_SWITCH_DISKSTATS:-/proc/diskstats}"
MOUNTINFO="${CHARLIEBOT_SWITCH_MOUNTINFO:-/proc/self/mountinfo}"
CGROUP_ROOT="${CHARLIEBOT_SWITCH_CGROUP_ROOT:-/sys/fs/cgroup}"
PROC_ROOT="${CHARLIEBOT_SWITCH_PROC:-/proc}"
ROOT_DISK_NAME=""
ROOT_PART_DEV=""
ROOT_DISK_DEV=""
usage() {
  echo "usage: switch-server.sh rust <full main commit> [--config FILE] [--pane PANE] [--approve-unaccounted-runs]" >&2
  exit 1
}

ARGS=("$@")
[ $# -ge 1 ] || usage
MODE=$1
shift
case "$MODE" in
  rust)
    [ $# -ge 1 ] || usage
    TARGET_SHA=$1
    shift
    [[ "$TARGET_SHA" =~ ^[0-9a-f]{40}$ ]] || usage
    ;;
  *) usage ;;
esac
PANE=""
CONFIG_FILE=""
CONFIG_INSTALLED=0
CONFIG_BACKUP=""
DETACHED_LOG=""
CHECK_BACKEND="" # the backend every check session the switch creates names, read by the preflight and the checks
APPROVE_UNACCOUNTED_RUNS=0 # 1 when the user approved a restart over runs that check A cannot account for
DIED_RUNS=0   # no switch back can recover an ended run, so keep count until the switch exits 4
OLD_STOPPED=0 # the server that served the port before the switch has stopped
BACK=0        # the switch is running its switch-back path
while [ $# -gt 0 ]; do
  case "$1" in
    --pane) [ $# -ge 2 ] || usage; PANE=$2; shift 2 ;;
    --config) [ $# -ge 2 ] && [ -n "$2" ] && [ -z "$CONFIG_FILE" ] || usage; CONFIG_FILE=$2; shift 2 ;;
    --approve-unaccounted-runs) APPROVE_UNACCOUNTED_RUNS=1; shift ;;
    --detached) [ $# -ge 2 ] || usage; DETACHED_LOG=$2; shift 2 ;;   # internal: the detached run's log
    *) usage ;;
  esac
done

log() { echo "$(date '+%Y-%m-%d %H:%M:%S.%3N') switch: $*"; }
fail() { log "preflight failed: $*"; exit 1; }

# lab_mark NAME: one timestamped stage boundary for the release lab, which sets CHARLIEBOT_SWITCH_LAB_MARKS to time the
# lab_mark points: the preflight, the disk gate, the stop and the start. A switch without the variable logs no lab_mark.
lab_mark() {
  [ "${CHARLIEBOT_SWITCH_LAB_MARKS:-0}" = 1 ] || return 0
  log "lab_mark=$1 at=$(date +%s%3N)"
}

RELEASE_DIR="$RELEASES_DIR/$TARGET_SHA"
# TARGET_RELEASE names the release directory of the target. A forward switch's target is its own commit; a switch back
# targets the directory `current` named before the switch, whose name need not be the commit it starts on.
TARGET_RELEASE="$TARGET_SHA"
HELPER_BIN=""   # the release's `charliebot`, chosen by helper_binary below

# probe_verb BIN VERB ARG...: runs one switch-helper verb with the arguments the switch passes it, on paths that do not
# exist, so the run writes nothing. A binary that has the verb exits with a read's code (0 or 1) there; one that lacks
# it answers the unknown name with the usage exit 2.
probe_verb() {
  local bin=$1
  shift
  "$bin" switch-helper "$@" < /dev/null > /dev/null 2>&1
  [ "$?" -ne 2 ]
}

# supports_switch_helper BIN: the binary exists and carries the subcommand group and every verb the script calls.
supports_switch_helper() {
  [ -x "$1" ] || return 1
  "$1" switch-helper --help > /dev/null 2>&1 || return 1
  local home="$1.probe-home" key="$1.probe-key"
  probe_verb "$1" run-first-command "$home" probe probe || return 1
  probe_verb "$1" home-helper own-failure "$home" probe probe || return 1
  probe_verb "$1" home-helper cancelled-before-stop "$home" probe probe probe || return 1
  probe_verb "$1" home-helper access-key "$home" "$key" || return 1
  probe_verb "$1" runs-missing "$home" || return 1
  probe_verb "$1" prior-stop-line "$home" || return 1
  probe_verb "$1" new-server-log "$home" 0 || return 1
  probe_verb "$1" cron-prompts "$home" "$home" 0 || return 1
  probe_verb "$1" config-check "$home" 0 "$home" "$home" || return 1
  probe_verb "$1" config-backup "$home" || return 1
  probe_verb "$1" config-replace "$home" "$home" || return 1
  probe_verb "$1" config-view "$home" "$home" "$home" || return 1
  probe_verb "$1" delegation-remove "$home" "" "" || return 1
  probe_verb "$1" prewarm-checkpoints "$home" || return 1
  probe_verb "$1" probe-backend "$home"
}

# helper_binary: choose the target's binary once, and exit 2 when it lacks the reads.
helper_binary() {
  if [ -n "$HELPER_BIN" ]; then return 0; fi
  if supports_switch_helper "$RELEASE_DIR/charliebot"; then
    HELPER_BIN="$RELEASE_DIR/charliebot"
    return 0
  fi
  log "preflight failed: target release $TARGET_SHA lacks the switch-helper reads this script calls"
  exit 2
}

# helper NAME ARG...: one `charliebot switch-helper` subcommand of the chosen binary.
helper() {
  helper_binary || return 1
  "$HELPER_BIN" switch-helper "$@"
}

# prewarm_checkpoints: the target builds the live home's current-version fact checkpoints while the old server still
# serves, so the new boot reads only each log's tail. A timeout or failure changes only the boot's time.
prewarm_checkpoints() {
  helper_binary
  local out rc=0
  out="$(timeout "$PREWARM_WAIT_S" "$HELPER_BIN" switch-helper prewarm-checkpoints "$HOME_DIR" 2>&1)" || rc=$?
  case "$rc" in
    0) log "prewarm checkpoints: $out" ;;
    124) log "prewarm checkpoints: no finish within ${PREWARM_WAIT_S}s; the switch goes on" ;;
    *) log "prewarm checkpoints: exit $rc, the switch goes on: $out" ;;
  esac
}

# The home is read, never written, by this helper. `config` prints the port; `access-key FILE` writes the access key to
# FILE, created mode 0600, and prints nothing, so no output of the helper carries the key. `scan` takes the running
# implementation (`rust <sha>`) and prints one line per live Run (live) and one per refusal (block); `alive` prints
# alive or ended for a recorded (pid, pid start); `outcome` reads the terminal fact so readback can distinguish a
# completed run from one the stop killed; `own-failure` and `cancelled-before-stop` read the rules of adopted.
home_helper() {
  local mode=$1
  shift
  case "$mode" in
    config) helper home-helper config "$HOME_DIR" ;;
    access-key) helper home-helper access-key "$HOME_DIR" "$1" ;;
    scan) helper home-helper scan "$HOME_DIR" "$REPO_ROOT" "$1" "$TARGET_SHA" ;;
    alive) helper home-helper alive "$1" "$2" ;;
    outcome) helper home-helper outcome "$HOME_DIR" "$1" "$2" ;;
    own-failure) helper home-helper own-failure "$HOME_DIR" "$1" "$2" ;;
    cancelled-before-stop) helper home-helper cancelled-before-stop "$HOME_DIR" "$1" "$2" "$3" ;;
    *)
      log "unknown home helper mode $mode"
      return 1
      ;;
  esac
}

# scan_home writes the live runs to $RUNS_FILE and leaves the refusals in BLOCKERS. A live line is the session, the run,
# its backend, its pid and that pid's start time. It reads each live run's re-attachment declaration from the running
# build ($OLD_IMPL) and the target build, so the caller runs it only once both builds are known.
scan_home() {
  local scan
  scan="$(home_helper scan "$OLD_IMPL")" || return 1
  awk -F'\t' '$1 == "live"' <<<"$scan" > "$RUNS_FILE"
  BLOCKERS="$(awk -F'\t' '$1 == "block" { print $2 }' <<<"$scan")"
}

# tm runs tmux on the switch's server: the named private socket, or the default server.
tm() {
  if [ -n "${CHARLIEBOT_TMUX_SOCKET:-}" ]; then tmux -L "$CHARLIEBOT_TMUX_SOCKET" "$@"; else tmux "$@"; fi
}

pane_busy() { [ -n "$PANE_PID" ] && pgrep -P "$PANE_PID" > /dev/null; }

# poll SECONDS COMMAND...: succeeds as soon as COMMAND does, and fails once SECONDS have passed.
poll() {
  local end=$((SECONDS + $1))
  shift
  until "$@"; do
    [ "$SECONDS" -lt "$end" ] || return 1
    sleep 0.2
  done
}

pane_idle() { ! pane_busy; }
wait_pane_idle() { poll "$1" pane_idle; }

process_gone() { ! kill -0 "$1" 2> /dev/null; }

# wait_gone PID SECONDS: succeeds once PID has exited.
wait_gone() { poll "$2" process_gone "$1"; }

# The tmux pane whose process is an ancestor of PID: the launcher runs under the pane's shell.
pane_of_pid() {
  local pid=$1 panes pane
  panes="$(tm list-panes -a -F '#{pane_pid} #{pane_id}' 2> /dev/null)"
  while [ "${pid:-0}" -gt 1 ]; do
    pane="$(awk -v p="$pid" '$1 == p { print $2 }' <<<"$panes")"
    if [ -n "$pane" ]; then
      echo "$pane"
      return 0
    fi
    pid="$(ps -o ppid= -p "$pid" | tr -d ' ')"
  done
  return 1
}

# impl_of_pid PID: rust <sha> or unknown, from the argv of the process. A release binary is named by its
# real path under the release root, so the current link resolves to the sha directory.
impl_of_pid() {
  local arg real
  while IFS= read -r -d '' arg; do
    real="$(readlink -f "$arg")"
    case "$real" in
      "$RELEASES_REAL"/*/charliebot-server)
        real="${real#"$RELEASES_REAL"/}"
        echo "rust ${real%/charliebot-server}"
        return 0
        ;;
    esac
  done 2> /dev/null < "/proc/$1/cmdline"
  echo unknown
}

listener_pids() { ss -Hltnp "sport = :$PORT" | grep -o 'pid=[0-9]*' | cut -d= -f2 | sort -u; }

# listener_impl: what serves the port: rust <sha>, unknown, several, or none.
listener_impl() {
  local pids
  pids="$(listener_pids)"
  if [ -z "$pids" ]; then
    echo none
  elif [ "$(grep -c . <<<"$pids")" -ne 1 ]; then
    echo several
  else
    impl_of_pid "$pids"
  fi
}

listener_is() { [ "$(listener_impl)" = "$1" ]; }

# api METHOD PATH [JSON] [TIMEOUT_S]: the body lands in $WORK/body, the HTTP status in API_STATUS. curl's exit status
# lands in API_CURL_EXIT and its error text (stderr without the "curl: (N) " prefix) in API_CURL_ERROR. The key reaches
# curl through a file descriptor, so it stays out of argv.
api() {
  local timeout_s=15 with_body=0
  if [ "$#" -ge 3 ]; then with_body=1; fi
  if [ "$#" -ge 4 ]; then timeout_s=$4; fi
  if [ "$#" -ge 4 ] && [ -z "$3" ]; then with_body=0; fi
  if [ "$with_body" = 1 ]; then
    API_STATUS="$(curl -sS -m "$timeout_s" -X "$1" -H @<(printf 'Authorization: Bearer %s\n' "$KEY") \
      -H 'Content-Type: application/json' --data-binary "$3" -o "$WORK/body" -w '%{http_code}' \
      "http://127.0.0.1:$PORT$2" 2>"$WORK/curl-error")"
  else
    API_STATUS="$(curl -sS -m "$timeout_s" -X "$1" -H @<(printf 'Authorization: Bearer %s\n' "$KEY") \
      -o "$WORK/body" -w '%{http_code}' "http://127.0.0.1:$PORT$2" 2>"$WORK/curl-error")"
  fi
  API_CURL_EXIT=$?
  API_CURL_ERROR="$(<"$WORK/curl-error")"
  API_CURL_ERROR=${API_CURL_ERROR#*) }
}

version_ok() {
  api GET /api/internal/version
  [ "$API_STATUS" = 200 ]
}

# json_field NAME: a top-level field of the response body in $WORK/body.
json_field() {
  helper json-field "$WORK/body" "$1"
}

# newest_run_fields FIELD...: the named fields of the newest Run in the runs response in $WORK/body (read with
# order=desc&limit=1), joined by the unit separator (0x1f). read splits on that separator without collapsing empty
# fields. A field is empty while the session has no run, and when the record holds it as null. One call reads all the
# fields.
newest_run_fields() {
  helper newest-run-fields "$WORK/body" "$@"
}

# launch_command: the pane's command. The pane's shell does not inherit this switch's environment, so the three
# paths the launcher reads travel in the command itself.
launch_command() {
  printf 'cd %s && env CHARLIEBOT_HOME=%s CHARLIEBOT_RELEASES_DIR=%s CHARLIEBOT_LOG_DIR=%s ./scripts/start-server.sh' \
    "$(printf %q "$REPO_ROOT")" "$(printf %q "$HOME_DIR")" "$(printf %q "$RELEASES_DIR")" "$(printf %q "$LOG_DIR")"
}

# start_in_pane types the launcher into the pane. Output written after this point belongs to this launch.
start_in_pane() {
  OLD_LOG="$(readlink "$LOG_DIR/server-latest.log" 2> /dev/null || true)"
  OLD_SIZE="$(stat -c %s "$OLD_LOG" 2> /dev/null || echo 0)"
  tm send-keys -t "$PANE" -X cancel 2> /dev/null || true   # copy mode would swallow the command
  tm send-keys -t "$PANE" C-u "$(launch_command)" Enter || return 1
}

# new_output: this launch's output so far.
new_output() { tail -c "+$((NEW_OFFSET + 1))" "$NEW_LOG"; }

# launch_has EVENT [KEY=VALUE...]: this launch's output has an EVENT line whose fields include each KEY=VALUE. It reads
# the server's log in either form `launch-has` reads; a line of another event never matches.
launch_has() {
  new_output > "$WORK/launch.log"
  helper launch-has "$WORK/launch.log" "$@"
}

new_launch_ready() {
  NEW_LOG="$(readlink "$LOG_DIR/server-latest.log" 2> /dev/null || true)"
  [ -n "$NEW_LOG" ] || return 1
  if [ "$NEW_LOG" = "$OLD_LOG" ]; then NEW_OFFSET=$OLD_SIZE; else NEW_OFFSET=0; fi
  launch_has server_ready
}

# wait_ready: server_ready in this launch. A launcher that exits first (a failed --check-config, a crash) fails now.
wait_ready() {
  local ready_end=$((SECONDS + READY_WAIT_S)) start_end=$((SECONDS + 30)) started=0
  while :; do
    if new_launch_ready; then
      return 0
    fi
    if pane_busy; then
      started=1
    elif [ "$started" = 1 ]; then
      log "the launcher exited before server_ready"
      return 1
    elif [ "$SECONDS" -ge "$start_end" ]; then
      log "the launcher did not start in pane $PANE"
      return 1
    fi
    if [ "$SECONDS" -ge "$ready_end" ]; then
      log "no server_ready within ${READY_WAIT_S}s"
      return 1
    fi
    sleep 0.2
  done
}

# own_failure SESSION RUN: `quota SUCCESSOR` when the run ended failed on its own quota end and its session continued in
# the run the server started for it, as `home-helper own-failure` states the rule; empty for any other run. The readback
# and check A both call it, so the two apply one rule.
own_failure() {
  home_helper own-failure "$1" "$2"
}

# serving IMPL: the listener on the port is IMPL and answers /api/internal/version with the key.
serving() {
  poll 15 listener_is "$1" || {
    log "readback: the listener is $(listener_impl), want $1"
    return 1
  }
  poll 15 version_ok || {
    log "readback: /api/internal/version did not answer 200 (got $API_STATUS$(api_failure_note))"
    return 1
  }
}

# check_clock: the wall clock in microseconds. The waits use it, because SECONDS is too coarse for the
# one-second waits the tests use.
check_clock() { echo "${EPOCHREALTIME/[.,]/}"; }

# check_sleep END: sleeps for one poll interval, shortened to the time left before END.
check_sleep() {
  local end=$1 remaining_us sleep_s
  remaining_us=$((end - $(check_clock)))
  [ "$remaining_us" -gt 0 ] || return 0
  if [ "$remaining_us" -gt 200000 ]; then
    sleep 0.2
  else
    printf -v sleep_s '%d.%06d' "$((remaining_us / 1000000))" "$((remaining_us % 1000000))"
    sleep "$sleep_s"
  fi
}

# check_log STAGE: one line for a stage of the check named by CHECK_LABEL, with the session, the run ("-" until one
# exists) and the elapsed seconds.
check_log() {
  log "$CHECK_LABEL: $1 session=$CHECK_SESSION run=${CHECK_RUN:--}" \
    "elapsed=$((($(check_clock) - CHECK_START) / 1000000))s"
}

# check_note_model_error STATE: a check's run ended with STATE. When it failed and its last error names a model service
# failure, the check's failure is a model-side one: it records the error text in CHECK_ERROR and the class in
# CHECK_MODEL_ERROR, which run_check reads to retry the check once. The text comes from the run's event log, and when
# the run never wrote one — a dispatch-layer refusal — from the session's chat events. Any other end leaves the failure
# to the server.
check_note_model_error() {
  [ "$1" = failed ] || return 0
  CHECK_ERROR="$(check_error "$CHECK_SESSION")" || {
    log "$CHECK_LABEL: could not read error text for run $CHECK_RUN"
    return 1
  }
  model_side_error "$CHECK_ERROR" && CHECK_MODEL_ERROR=1
  return 0
}

# check_settle_failed STUCK: the report the archive step gives when its wait ends before the session settles. The run
# the step last waited for is named when one is known; with none, the archive itself is what did not finish.
check_settle_failed() {
  if [ -n "$1" ]; then
    CHECK_RUN=$1
    check_log "run did not settle within ${PROBE_CANCEL_WAIT_S}s"
  else
    CHECK_RUN=""
    check_log "archive did not finish within ${PROBE_CANCEL_WAIT_S}s"
  fi
}

# check_read_run: the session's newest Run into CHECK_RUN and CHECK_STATE; both are empty while the session has no run.
# It returns 2 when END passed before the listing got an answer, so the caller reports the wait's end, and 1 when the
# listing is not a readable answer.
check_read_run() {
  check_api "$CHECK_END" GET "/api/sessions/$CHECK_SESSION/runs?order=desc&limit=1" ""
  [ "$API_STATUS" = 000 ] && return 2
  [ "$API_STATUS" = 200 ] || {
    log "$CHECK_LABEL: listing the runs answered $API_STATUS"
    return 1
  }
  local fields
  fields="$(newest_run_fields id state)" || return 1
  IFS=$'\x1f' read -r CHECK_RUN CHECK_STATE <<<"$fields"
}

# run_ended STATE: the run has ended. A stopped run never launched, so it never will.
run_ended() {
  case "$1" in
    success | failed | interrupted | stopped) return 0 ;;
    *) return 1 ;;
  esac
}

# assistant_messages: how many assistant messages the bootstrap in $WORK/body holds, the open draft included. A tool
# call is part of its turn's assistant message, so a tool call counts here too.
assistant_messages() {
  helper assistant-messages "$WORK/body"
}

# check_read_outputs: sets CHECK_OUTPUTS to the assistant messages the check's session holds, from its bootstrap. It
# returns 2 when the wait's end passed before the read got an answer, so the caller reports that end, and 1 when the
# bootstrap does not answer 200. A run still open is read with the wait's end as the read's limit, so a read with no
# answer means that end passed; check_api logs curl's error at its first miss. After a run's success the read runs
# until the later of the wait's end and OUTPUTS_READ_S from its start, so a success that lands at the wait's end still
# gets its read and is never stopped by that end; a read with no answer there keeps "the bootstrap answered 000".
check_read_outputs() {
  local end=$CHECK_END floor
  if [ "$CHECK_STATE" = success ]; then
    floor=$(($(check_clock) + OUTPUTS_READ_S * 1000000))
    if [ "$floor" -gt "$end" ]; then
      end=$floor
    fi
  fi
  check_api "$end" GET "/api/sessions/$CHECK_SESSION/bootstrap" "" || return 2
  # check_api returns 000 only once its limit has passed, so for a run still open this is the wait's end. A run that
  # has ended keeps its verdict: its state is known, and the wait's end is not what stopped its read.
  if [ "$API_STATUS" = 000 ] && ! run_ended "$CHECK_STATE"; then
    return 2
  fi
  [ "$API_STATUS" = 200 ] || {
    log "$CHECK_LABEL: the bootstrap answered $API_STATUS"
    return 1
  }
  CHECK_OUTPUTS="$(assistant_messages)" || return 1
}

# probe_wait_output: succeeds once the run ends success with an assistant message. It fails when the run ends otherwise,
# or ends success with none, or when the probe's limit (CHECK_END, PROBE_WAIT_S from the turn's start) passes first. The
# run is read before the messages, so output recorded before a failure still counts. The wait does not stop the run: a
# run that answers and then ends success closes by itself. A run still open at the bound fails the probe, and the log
# names its assistant message count.
probe_wait_output() {
  while :; do
    # A read starts only before the wait's end, but it can still be unanswered at that end: it then returns 2, and this
    # check reports the end.
    if [ "$(check_clock)" -ge "$CHECK_END" ]; then
      check_log "run did not end success within ${PROBE_WAIT_S}s, with $CHECK_OUTPUTS assistant message(s)"
      return 1
    fi
    check_read_run
    case $? in
      0) ;;
      2) continue ;;   # the wait ended during the listing; the loop's top check reports it
      *) return 1 ;;
    esac
    check_read_outputs
    case $? in
      0) ;;
      2) continue ;;   # the wait ended before the bootstrap read's answer; the loop's top check reports it
      *) return 1 ;;
    esac
    if [ "$CHECK_STATE" = success ]; then
      [ "$CHECK_OUTPUTS" -gt 0 ] || {
        check_log "run ended success with no assistant message"
        return 1
      }
      check_log "run ended success, with $CHECK_OUTPUTS assistant message(s)"
      return 0
    fi
    if run_ended "$CHECK_STATE"; then
      check_log "run ended $CHECK_STATE before success, with $CHECK_OUTPUTS assistant message(s)"
      check_note_model_error "$CHECK_STATE" || return 1
      return 1
    fi
    sleep 0.2
  done
}

# probe_run_stages: sends the message and waits for the run to end success. check_archive stops the run if it is open.
probe_run_stages() {
  local message="Reply with the single word HELLO. This turn ends after that one reply."
  check_api "$CHECK_END" POST "/api/chat/$CHECK_SESSION/message" \
    "{\"content\":\"$message\",\"request_id\":\"switch-server-probe:$CHECK_SESSION\"}"
  [ "$API_STATUS" = 202 ] || {
    log "probe: the message answered $API_STATUS"
    return 1
  }
  probe_wait_output
}

# run_states: one "RUN_ID STATE" line per run in the runs page in $WORK/body. The page asks for 500 runs, the largest
# page both servers serve; a next cursor means runs the stop would miss, so it is an error.
run_states() {
  helper run-states "$WORK/body"
}

# check_cancel RUN END: asks RUN to stop. The request id names the run, so a repeated request is the same request. A
# wait that ends during the request reports the settle timeout; an answer the server gave before END reports its status.
check_cancel() {
  CHECK_RUN=$1
  check_api "$2" POST "/api/sessions/$CHECK_SESSION/runs/$CHECK_RUN/cancel" \
    "{\"request_id\":\"switch-stop-$CHECK_RUN\"}"
  if [ "$API_STATUS" != 200 ] && [ "$(check_clock)" -ge "$2" ]; then
    check_settle_failed "$CHECK_RUN"   # the wait ended during the stop request
    return 1
  fi
  [ "$API_STATUS" = 200 ] || {
    log "$CHECK_LABEL: the cancel answered $API_STATUS"
    return 1
  }
  check_log "stop requested"
}

# check_clear_runs END: stops each run of CHECK_SESSION that has not ended, then waits until none is left or the
# clock passes END. A run that starts meanwhile is stopped the same way. A request the wait ends during reports the
# settle timeout through check_settle_failed, as the clock check at the top of a pass does; an answer the server gave
# before END reports its status.
check_clear_runs() {
  local end=$1 requested=" " runs run_id state stuck="" issued
  while :; do
    if [ "$(check_clock)" -ge "$end" ]; then
      check_settle_failed "$stuck"
      return 1
    fi
    check_api "$end" GET "/api/sessions/$CHECK_SESSION/runs?limit=500" ""
    if [ "$API_STATUS" != 200 ] && [ "$(check_clock)" -ge "$end" ]; then
      check_settle_failed "$stuck"   # the wait ended during the listing; no answer came before END
      return 1
    fi
    [ "$API_STATUS" = 200 ] || {
      log "$CHECK_LABEL: listing the runs answered $API_STATUS"
      return 1
    }
    runs="$(run_states)" || return 1
    if [ -z "$runs" ]; then
      if [ "$(check_clock)" -ge "$end" ]; then
        check_settle_failed ""
        return 1
      fi
      return 0
    fi
    stuck=""
    issued=0
    while read -r run_id state; do
      run_ended "$state" && continue
      [ -n "$stuck" ] || stuck=$run_id
      case "$requested" in
        *" $run_id "*) ;;
        *)
          requested+="$run_id "
          issued=1
          check_cancel "$run_id" "$end" || return 1
          ;;
      esac
    done <<<"$runs"
    [ -n "$stuck" ] || return 0
    if [ "$(check_clock)" -ge "$end" ]; then
      check_settle_failed "$stuck"
      return 1
    fi
    # A pass that just requested a stop reads the runs again at once; a pass that only waits sleeps one poll interval.
    [ "$issued" = 1 ] || check_sleep "$end"
  done
}

# check_archive END: archives CHECK_SESSION before END, as a cleanup step (cleanup_step). Each attempt first stops the
# session's open runs, because the server refuses an archive while a run is unfinished. A 409 means a run started after
# that stop, so the stop and the archive repeat until END passes. A request the wait ends during reports the settle
# timeout; an answer the server gave before END reports its status.
check_archive() {
  local end=$1
  while :; do
    check_clear_runs "$end" || return 1
    check_api "$end" POST "/api/sessions/$CHECK_SESSION/archive" \
      "{\"request_id\":\"switch-archive:$CHECK_SESSION\"}"
    if [ "$API_STATUS" = 200 ]; then
      check_log "archived"
      return 0
    fi
    if [ "$(check_clock)" -ge "$end" ]; then
      check_settle_failed ""   # the wait ended during the archive request
      return 1
    fi
    check_log "archive answered $API_STATUS"
    [ "$API_STATUS" = 409 ] || return 1
    check_sleep "$end"
  done
}

# json_quote TEXT: TEXT as one JSON string literal. The fields this script puts in a request body hold ids and names
# the config and the script write, so the escape covers the quote and the backslash.
json_quote() {
  local text=${1//\\/\\\\}
  printf '"%s"' "${text//\"/\\\"}"
}

# require_probe_backend: CHECK_BACKEND, the backend every check session the switch creates names. The preflight reads
# it first, so a switch reaches its checks only with the key set; a check that runs without it fails here, before it
# creates a session.
require_probe_backend() {
  [ -n "$CHECK_BACKEND" ] && return 0
  local backend
  backend="$(helper probe-backend "$TARGET_HOME")" || {
    check_log "no check backend: $backend"
    return 1
  }
  CHECK_BACKEND="$backend"
}

# probe_turn: runs the stages in a session of its own and archives that session whatever the stages found, so the live
# home keeps no open probe session.
probe_turn() {
  local verdict=0
  CHECK_LABEL=probe
  CHECK_START="$(check_clock)"
  CHECK_END=$((CHECK_START + PROBE_WAIT_S * 1000000))
  CHECK_SESSION=""
  CHECK_RUN=""
  CHECK_STATE=""
  require_probe_backend || return 1
  # The probe session turns its status checks off: the switch archives it after its one reply.
  check_api "$CHECK_END" POST /api/sessions/ \
    "{\"name\":\"switch probe\",\"backend\":$(json_quote "$CHECK_BACKEND"),\"status_checks\":false}"
  [ "$API_STATUS" = 200 ] || {
    log "probe: creating a session answered $API_STATUS"
    return 1
  }
  CHECK_SESSION="$(json_field id)" || return 1
  check_log "created"
  probe_run_stages || verdict=1
  cleanup_step archive "$CHECK_SESSION" check_archive
  return "$verdict"
}

# The goal of the check's task. The worker reads it, so each sentence states one instruction or the purpose of one.
DELEGATION_TASK='Run `git rev-parse --short HEAD` once in your worktree and reply with its output. This reads the '\
'checked-out commit and changes no file. Do not change or commit any file. The check needs the worktree as the server '\
'created it.'
# The server's delegate route refuses a spec without this section; `- (none)` declares that the check produces no file.
DELEGATION_TASK+=$'\n\n## Expected Outputs\n- (none)'

# delegation_fail STEP MESSAGE: logs the step of the check that failed, with the server's words. The caller returns 1
# after it.
delegation_fail() {
  check_log "step $1 failed: $2"
}

# delegation_body: the delegate request that starts the task in CHECK_SESSION, as JSON. The base branch is main, the
# backend is the probe backend the child session's run takes, and
# keep_worktree keeps the worktree after the run so the judgment can find it.
delegation_body() {
  local body
  body="$(helper delegation-body "$CHECK_SESSION" "$REPO_ROOT" "$DELEGATION_TASK")" || return 1
  printf '%s\n' "${body%\}},\"backend\":$(json_quote "$CHECK_BACKEND")}"
}

# run_error SESSION: the message of the last error event in the check's run, read from the run's event log. Each line of
# that log is one JSON object. Empty when the run logged no error.
run_error() {
  helper run-error "$HOME_DIR" "$1" "$CHECK_RUN"
}

# session_error SESSION: the message of the session's last assistant_error chat event. The dispatch layer records a
# turn-level failure only there — a run the pool refuses never launches, so its run event log holds nothing. It marks
# the run failed before appending assistant_error, so this read waits briefly for the event after a terminal run state.
# Each line of the chat log is one JSON object; a line that is not one yet reads as no error. Empty when the session
# holds no such event after the wait.
session_error() {
  local events="$HOME_DIR/sessions/$1/data/chat_events.jsonl" line end
  end=$(($(check_clock) + SESSION_ERROR_WAIT_S * 1000000))
  while :; do
    if [ -f "$events" ]; then
      tac "$events" > "$WORK/chat-events" || return 1
      while IFS= read -r line; do
        printf '%s\n' "$line" > "$WORK/chat-event"
        [ "$(helper json-field "$WORK/chat-event" type 2> /dev/null)" = assistant_error ] || continue
        helper json-field "$WORK/chat-event" content || return 1
        return 0
      done < "$WORK/chat-events"
    fi
    [ "$(check_clock)" -ge "$end" ] && return 0
    sleep 0.05
  done
}

# check_error SESSION: the failed run's error text for the classifier: the run's event log first, the session's chat
# events second, where the dispatch layer writes what the run never did. Empty when neither holds an error.
check_error() {
  local text
  text="$(run_error "$1")" || return 1
  if [ -n "$text" ]; then
    printf '%s\n' "$text"
    return 0
  fi
  session_error "$1"
}

# ascii_lower TEXT: sets LOWER_TEXT to TEXT with its ASCII letters lowercased. The shell's own case map does it
# under the C locale, so no process starts per call and the caller's locale is unchanged after it.
ascii_lower() {
  local LC_ALL=C
  LOWER_TEXT=${1,,}
}

# model_side_error TEXT: TEXT, a run's error message, names a failure of the model service rather than of the server.
# The measured false alarms since 2026-10-30 were the gateway's 5xx and the model service's errors (a BadGatewayError
# and Error code: 520, findings.md §2a), and the class the release decision keeps without a switch back is a gateway
# 5xx, a rate limit, exhausted usage quota or resources, an exhausted backend pool, or a model-call error. The pool's
# own exhaustion text is plain "quota exhausted" ("pool '<id>' has no selectable member: - <member>: quota exhausted,
# resets at …") or "quota_error, recovers at …", so the plain wordings classify model-side too. A spawn failure, a
# cgroup failure, a disk quota failure and a git timeout read as the server's.
model_side_error() {
  ascii_lower "$1"
  local text=$LOWER_TEXT
  case "$text" in
    *badgatewayerror* | *"bad gateway"* | *internalservererror* | *"internal server error"* | \
      *ratelimiterror* | *"rate limit"* | *"too many requests"* | *"error code: 429"* | *"error code: 5"* | \
      *"service unavailable"* | *overloaded*)
      return 0
      ;;
  esac
  case "$text" in
    *disk* | *edquot* | *cgroup* | *spawn*) ;;
    *resource_exhausted* | *"usage quota"*exhausted* | *"usage quota"*exceeded* | \
      *"usage-quota"*exhausted* | *"usage-quota"*exceeded* | *"quota exhausted"* | *quota_error*)
      [[ "$text" =~ (^|[^[:alnum:]_])git([^[:alnum:]_]|$) ]] || return 0
      ;;
  esac
  return 1
}

# delegation_read_first_command: reads the check's run first command from its event log into FIRST_CWD (the first
# command's cwd), FIRST_RESULT (command-ok, command-no-output, command-failed, not-command, or empty while the log
# holds no tool result) and RUN_BACKEND. A log or record that cannot be read fails the check.
delegation_read_first_command() {
  local fields
  fields="$(helper run-first-command "$HOME_DIR" "$DELEG_CHILD" "$DELEG_RUN")" || {
    delegation_fail first-command "cannot read the event log of run $DELEG_RUN"
    return 1
  }
  IFS=$'\x1f' read -r FIRST_CWD FIRST_RESULT RUN_BACKEND <<<"$fields"
}

# delegation_first_command_passed: the first tool result is a shell command that did not error and printed output, and
# it ran in a worktree of the runtime clone. The clone's own directory is not a worktree the server made, so it does
# not pass. The grep reads the whole listing and does not quit at its first match: under pipefail (line 141), a grep
# that quits early kills git with SIGPIPE on a listing longer than a pipe buffer (71 KB for 450 worktrees), and the
# check then fails on a worktree that is listed.
delegation_first_command_passed() {
  [ "$FIRST_RESULT" = command-ok ] && [ -n "$FIRST_CWD" ] && [ "$FIRST_CWD" != "$REPO_ROOT" ] \
    && git -C "$REPO_ROOT" worktree list --porcelain | grep -Fx "worktree $FIRST_CWD" > /dev/null
}

# delegation_no_pass WHEN: the first command did not pass, and the run is at WHEN (the wait ended, or the run ended). A
# log that holds no first-command cwd or no tool result is named with its backend, since the check can read no first
# command from it. Otherwise the log names the first tool result and its cwd.
delegation_no_pass() {
  if [ -z "$FIRST_CWD" ] || [ -z "$FIRST_RESULT" ]; then
    delegation_fail run "run $CHECK_RUN $1; backend $RUN_BACKEND's event log holds no first-command cwd or no tool "\
"result, so no first command was read"
  else
    delegation_fail run "run $CHECK_RUN $1; its first tool result was $FIRST_RESULT in $FIRST_CWD"
  fi
}

# delegation_open: creates the session that holds the task. The archive closes the session.
delegation_open() {
  check_api "$CHECK_END" POST /api/sessions/ \
    "{\"name\":\"switch delegation\",\"backend\":$(json_quote "$CHECK_BACKEND")}"
  [ "$API_STATUS" = 200 ] || {
    delegation_fail session "creating a session answered $API_STATUS"
    return 1
  }
  DELEG_PARENT="$(json_field id)" || return 1
  CHECK_SESSION=$DELEG_PARENT
  check_log "created"
}

# delegation_run: delegates the task, waits for its run to end within DELEGATION_WAIT_S, then judges the run. A run that
# ends failed reports the error text its event log holds.
delegation_run() {
  local body error fields repo worktree
  body="$(delegation_body)" || return 1
  check_api "$CHECK_END" POST /api/internal/delegate "$body"
  if [ "$API_STATUS" != 200 ] && [ "$(check_clock)" -ge "$CHECK_END" ]; then
    # The wait ended during the delegate request, so the answer that names the run never arrived.
    delegation_fail delegate "the run did not start within ${DELEGATION_WAIT_S}s"
    return 1
  fi
  [ "$API_STATUS" = 200 ] || {
    delegation_fail delegate "the server answered $API_STATUS: $(cat "$WORK/body")"
    return 1
  }
  DELEG_CHILD="$(json_field session_id)" || return 1
  CHECK_RUN="$(json_field run_id)" || return 1
  DELEG_RUN=$CHECK_RUN
  CHECK_SESSION=$DELEG_CHILD
  check_log "delegated the task to $REPO_ROOT"
  while :; do
    # A read starts only before the wait's end, so its request has time to answer within the wait.
    if [ "$(check_clock)" -ge "$CHECK_END" ]; then
      delegation_no_pass "did not end within ${DELEGATION_WAIT_S}s"
      return 1
    fi
    check_read_run
    case $? in
      0) ;;
      2) continue ;;   # the wait ended during the listing; the loop's top check reports it
      *) return 1 ;;
    esac
    delegation_read_first_command || return 1
    run_ended "$CHECK_STATE" && break
    check_sleep "$CHECK_END"
  done
  fields="$(newest_run_fields worktree_path repo_path)" || return 1
  IFS=$'\x1f' read -r worktree repo <<<"$fields"
  if [ "$CHECK_STATE" != success ]; then
    if [ "$CHECK_STATE" = failed ]; then
      check_note_model_error "$CHECK_STATE" || return 1
      error="$CHECK_ERROR"
    else
      error="$(check_error "$CHECK_SESSION")" || {
        delegation_fail run "could not read error text for run $CHECK_RUN"
        return 1
      }
    fi
    delegation_fail run "run $CHECK_RUN ended $CHECK_STATE; the server's error: ${error:-none recorded}"
    return 1
  fi
  check_read_outputs || return 1
  [ "$CHECK_OUTPUTS" -gt 0 ] || {
    delegation_fail run "run $CHECK_RUN ended success with no assistant message"
    return 1
  }
  delegation_first_command_passed || {
    delegation_no_pass "ended success"
    return 1
  }
  [ "$repo" = "$REPO_ROOT" ] || {
    delegation_fail record "run $CHECK_RUN names the repository $repo, want $REPO_ROOT"
    return 1
  }
  [ -n "$worktree" ] && [ -d "$worktree" ] || {
    delegation_fail worktree "run $CHECK_RUN ended success, but no worktree exists at '$worktree'"
    return 1
  }
  check_log "passed: run $CHECK_RUN ended success; worktree $worktree exists"
}

# delegation_cleanup: the check's cleanup after its verdict. It stops the task's run, removes its worktree and branch
# unless a live run keeps them (delegation_clear_and_remove), and archives the check's session. Each step runs whatever
# the verdict was, and a step that fails is retried, then left over (cleanup_step); it never changes the verdict. A kept
# worktree is not a leftover: its live run owns it, and the kept line names both.
delegation_cleanup() {
  if [ -n "$DELEG_CHILD" ]; then
    CHECK_SESSION=$DELEG_CHILD
    cleanup_step "stop and worktree removal" "$DELEG_CHILD" delegation_clear_and_remove
  fi
  if [ -n "$DELEG_PARENT" ]; then
    CHECK_SESSION=$DELEG_PARENT
    CHECK_RUN=""
    cleanup_step archive "$DELEG_PARENT" check_archive
  fi
}

# delegation_check: delegates one script-run task on the runtime clone, from a session of its own, and judges the task
# by its run's event log and record. The check passes when the run ends success with an assistant message, its first
# command succeeded in a worktree of the clone, and its record names the runtime clone and the worktree it names exists.
# keep_worktree keeps that directory past the run, so its presence afterwards shows that it existed during the run. A
# run that answers is left to end on its own; a run still open at the wait's bound fails the check. Its verdict is the
# run's alone: the cleanup after it (delegation_cleanup) runs pass or fail, and a leftover it names never fails the
# check.
delegation_check() {
  local verdict=0
  CHECK_LABEL=delegation
  CHECK_START="$(check_clock)"
  CHECK_END=$((CHECK_START + DELEGATION_WAIT_S * 1000000))
  CHECK_SESSION=""
  CHECK_RUN=""
  CHECK_STATE=""
  DELEG_PARENT=""
  DELEG_CHILD=""
  DELEG_RUN=""
  FIRST_CWD=""
  FIRST_RESULT=""
  RUN_BACKEND=""
  require_probe_backend || return 1
  delegation_open && delegation_run || verdict=1
  delegation_cleanup
  return "$verdict"
}

# set_current RELEASE: point current at a release with one rename; with no release, remove it.
set_current() {
  if [ -n "$1" ]; then
    ln -sfn "$1" "$CURRENT.tmp" && mv -T "$CURRENT.tmp" "$CURRENT"
  else
    rm -f "$CURRENT"
  fi
}

stop_old() {
  record_live_runs || die "cannot refresh the run records in $HOME_DIR before the old server stops"
  [ -z "$BLOCKERS" ] || die "live work appeared before the old server stopped: ${BLOCKERS//$'\n'/; }"
  log "stopping the old server, pid $LISTENER ($OLD_IMPL): SIGTERM, ${STOP_WAIT_S}s budget"
  kill -TERM "$LISTENER" 2> /dev/null
  if ! wait_gone "$LISTENER" "$STOP_WAIT_S"; then
    log "pid $LISTENER survived SIGTERM; SIGKILL"
    kill -KILL "$LISTENER" 2> /dev/null
    wait_gone "$LISTENER" 10 || return 1
  fi
  OLD_STOPPED=1
  wait_pane_idle 30 || return 1
  log "old server stopped; pane $PANE is free"
}

# stop_serving: the step both directions start with. It stops the one server on the port, and a port with no server has
# nothing to stop: a new release that never bound leaves none, and the switch back still has to start the previous one.
# The pane must then be free, because the next launch types into it; a launcher that outlives its server gets Ctrl-C.
stop_serving() {
  local pids
  pids="$(listener_pids)"
  if [ -z "$pids" ]; then
    log "no server listens on port $PORT; nothing to stop"
    OLD_STOPPED=1
  else
    [ "$(grep -c . <<<"$pids")" -eq 1 ] || die "expected one server listening on port $PORT, found: $(tr '\n' ' ' <<<"$pids")"
    LISTENER=$pids
    OLD_IMPL="$(impl_of_pid "$LISTENER")"
    stop_old || die "the server on port $PORT did not stop"
  fi
  if pane_busy; then
    log "pane $PANE still runs a launcher; Ctrl-C, ${CTRL_C_WAIT_S}s budget"
    tm send-keys -t "$PANE" C-c
    wait_pane_idle "$CTRL_C_WAIT_S" || die "the pane's launcher did not exit"
  fi
}

# ---- disk preflight: a bounded wait for a quiet root disk, and per-session read records -----------------------------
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

# wait_for_quiet_disk: samples the root disk's read rate and returns once it is at or below DISK_QUIET_MB, up to
# DISK_WAIT_S. It logs every sample, so the operator sees why a switch waits. The /proc and session-cgroup walks serve
# only the heavy-reader report, so they run on the timeout path alone: a gate that finds the disk quiet costs one disk
# sample and no walk. On timeout it takes one more sample window with the walks around it, reports the heaviest session
# cgroups and processes over that window, and returns 1; no server is touched here.
wait_for_quiet_disk() {
  local dir end rate
  dir="$(mktemp -d)" || {
    log "cannot make a work directory for the disk preflight"
    return 1
  }
  end=$((SECONDS + DISK_WAIT_S))
  while :; do
    rate="$(disk_read_rate_mb)"
    if [ "$?" -ne 0 ]; then
      log "cannot read the root disk's read rate from $DISKSTATS"
      rm -rf "$dir"
      return 1
    fi
    if [ "$rate" -le "$DISK_QUIET_MB" ]; then
      log "root disk read ${rate} MB/s over ${DISK_SAMPLE_S}s, at or below ${DISK_QUIET_MB} MB/s; proceeding"
      rm -rf "$dir"
      return 0
    fi
    log "waiting for the root disk: ${rate} MB/s read over ${DISK_SAMPLE_S}s, above ${DISK_QUIET_MB} MB/s;" \
      "up to ${DISK_WAIT_S}s"
    if [ "$SECONDS" -ge "$end" ]; then
      log "the root disk read above ${DISK_QUIET_MB} MB/s for ${DISK_WAIT_S}s;" \
        "one more sample window names the heaviest readers"
      session_rbytes_table > "$dir/cgroups.before" || true
      process_io_table > "$dir/procs.before" || true
      if ! disk_read_rate_mb > /dev/null; then
        log "cannot read the root disk's read rate from $DISKSTATS"
        rm -rf "$dir"
        return 1
      fi
      session_rbytes_table > "$dir/cgroups.after" || true
      process_io_table > "$dir/procs.after" || true
      report_heavy_readers "$dir"
      rm -rf "$dir"
      return 1
    fi
  done
}

# record_session_reads LABEL: logs each charliebot-sess-* cgroup's read bytes at one moment of the switch. A cgroup
# without io.stat is logged with the missing path and its source instead, and the final line says the accounting was
# degraded. The return status reports that degradation; a caller records it without failing the switch.
record_session_reads() {
  local label=$1 dir name source bytes detail rc=0
  dir="$(mktemp -d)" || {
    log "session reads $label: cannot make a work directory"
    return 1
  }
  session_rbytes_table > "$dir/table" || rc=1
  if [ -s "$dir/table" ]; then
    while IFS=$'\t' read -r name source bytes detail; do
      if [ -n "$detail" ]; then
        log "session reads $label: $name $bytes bytes from $source ($detail)"
      else
        log "session reads $label: $name $bytes bytes from $source"
      fi
    done < "$dir/table"
  else
    log "session reads $label: no charliebot-sess-* cgroups"
  fi
  [ "$rc" -eq 0 ] \
    || log "session reads $label:" \
      "io.stat is missing for at least one cgroup; each row names the path and the source read instead"
  rm -rf "$dir"
  return "$rc"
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

# install_slice_units COMMIT: installs COMMIT's slice units through install-slice-units.sh, the one owner of the
# install. The launcher's start, which runs after this install, compares the running slice with the unit files it
# reads from its own tree, so the installed copy must be the new server's text before the new server starts. The
# preflight before the stop reads the installed copy for CPUWeight only (see preflight). The target tree stays
# available while the clone moves.
install_slice_units() {
  "$SLICE_INSTALL" "$REPO_ROOT" "$1"
}

# weight_controller_check: each switched-on session-weight switch names a controller that must have reached the
# agents slice by switch time, because the new server writes that controller's weight into every session cgroup and
# a slice without the controller fails every spawn. The target release's `charliebot switch-helper` reads the switches.
# A missing controller stops the switch before the old server does anything.
weight_controller_check() {
  local slice_dir controllers switches
  slice_dir="$CGROUP_ROOT/user.slice/user-$(id -u).slice/user@$(id -u).service/charliebot.slice/charliebot-agents.slice"
  controllers="$(cat "$slice_dir/cgroup.controllers" 2> /dev/null)" \
    || fail "cannot read $slice_dir/cgroup.controllers; run scripts/setup.sh"
  switches="$(helper home-helper switches "$TARGET_HOME")" \
    || fail "cannot read the session-weight switches from $TARGET_HOME"
  local controller switch
  for pair in "cpu enable_session_cpu_weight" "io enable_session_io_weight"; do
    set -- $pair
    controller=$1
    switch=$2
    case "$switches" in
      *"$controller=true"*) ;;
      *) continue ;;
    esac
    case " $controllers " in
      *" $controller "*) ;;
      *)
        if [ "$controller" = io ]; then
          fail "the io weight cannot reach the sessions: 'io' is missing from" \
            "$slice_dir/cgroup.controllers (have: $controllers). Give io to the user manager with" \
            "scripts/systemd/setup-io-share.sh, install the release's slice units with" \
            "scripts/install-slice-units.sh $REPO_ROOT $TARGET_SHA," \
            "or set server.$switch = false to turn the io weight off"
        else
          fail "the cpu weight cannot reach the sessions: 'cpu' is missing from" \
            "$slice_dir/cgroup.controllers (have: $controllers). Install the release's slice units with" \
            "scripts/install-slice-units.sh $REPO_ROOT $TARGET_SHA," \
            "or set server.$switch = false to turn the cpu weight off"
        fi
        ;;
    esac
  done
  log "weight controllers ready: controllers='$controllers' switches='$(tr '\n' ' ' <<<"$switches")'"
}

# prior_switch_log: the newest switch record under LOG_DIR whose preflight passed, the record of the switch that
# last moved the server. A refused switch moves nothing, so its record is skipped. Prints the record's path.
prior_switch_log() {
  local log
  while IFS= read -r log; do
    if grep -Fq "switch: preflight passed: " "$log"; then
      echo "$log"
      return 0
    fi
  done < <(find "$LOG_DIR" -maxdepth 1 -name 'switch_*.log' | sort -r)
  return 1
}

# check_prior_switch: check A of the standing switch rule. Each run that the prior switch recorded must be reattached on
# the server that served when it ended, or relaunched by the server that followed it (worker_spawned), end with outcome
# success in its own record (the prior readback may have logged it died before the new server recorded that outcome),
# end failed on its own quota end with the run its session continued in (own_failure), or be cancelled before the stop.
# A run that is neither refuses the switch and is named. --approve-unaccounted-runs lets the switch proceed over the
# named runs, and nothing else does.
check_prior_switch() {
  local prior runs stop stop_stamp server run session outcome facts kind successor cancelled why gap="" unaccounted=""
  if ! prior="$(prior_switch_log)"; then
    why="no switch record under $LOG_DIR passed its preflight"
  elif [ ! -f "${prior%.log}.runs" ]; then
    why="the prior switch $(basename "$prior") has no runs file"
  else
    runs="${prior%.log}.runs"
    server=""
    stop="$(helper prior-stop-line "$prior")"
    if [ -z "$stop" ]; then
      gap="the prior switch stopped no server, so none of its runs was reattached on a server it started"
    else
      stop_stamp="$(cut -c1-23 <<<"$stop" | tr -dc '0-9')"
      server="$(helper new-server-log "$LOG_DIR" "$stop_stamp")"
      if [ -z "$server" ]; then
        gap="no server log in $LOG_DIR started after the prior switch's last server stop at ${stop:0:23}"
      fi
    fi
    while IFS=$'\t' read -r _state session run _rest; do
      if [ -n "$server" ] && helper launch-has "$server" task_recovery_resume "run_id=$run"; then continue; fi
      if [ -n "$server" ] && helper launch-has "$server" worker_spawned "thread=$run"; then
        log "check A: run $run was relaunched by the new server"
        continue
      fi
      if grep -Fq "readback: run $run ended during the switch: outcome success" "$prior"; then continue; fi
      outcome="$(home_helper outcome "$session" "$run")" || fail "cannot read the outcome of run $run"
      if [ "$outcome" = success ]; then
        log "check A: run $run ended with outcome success in its own record"
        continue
      fi
      cancelled="$(home_helper cancelled-before-stop "$session" "$run" "$prior")" \
        || fail "cannot read the records of run $run"
      if [ "$cancelled" = cancelled ]; then
        log "check A: run $run was cancelled before the prior switch's last server stop"
        continue
      fi
      facts="$(own_failure "$session" "$run")" || fail "cannot read the records of run $run"
      if [ -n "$facts" ]; then
        read -r kind successor <<< "$facts"
        log "check A: run $run ended on its own failure, failure kind $kind, successor run $successor"
        continue
      fi
      unaccounted="$unaccounted $run"
    done < "$runs"
    if [ -z "$unaccounted" ]; then
      log "check A: every run of the prior switch $(basename "$prior") is accounted for"
      return 0
    fi
    why="the prior switch $(basename "$prior") left run(s) unaccounted:$unaccounted"
    [ -z "$gap" ] || why="$why; $gap"
  fi
  [ "$APPROVE_UNACCOUNTED_RUNS" = 1 ] \
    || fail "$why; after the user approves the restart, rerun with --approve-unaccounted-runs"
  log "check A: proceeding on --approve-unaccounted-runs: $why"
}

preflight() {
  # The reset below moves the branch that HEAD names, so a commit that exists only on another branch drops out of the
  # clone. A detached HEAD names no branch; main is the one branch the switch may move.
  local head_ref dirty
  if head_ref="$(git -C "$REPO_ROOT" symbolic-ref -q HEAD)" && [ "$head_ref" != refs/heads/main ]; then
    fail "runtime clone $REPO_ROOT has branch ${head_ref#refs/heads/} checked out; check out main or detach HEAD first"
  fi
  dirty="$(git -C "$REPO_ROOT" status --porcelain --untracked-files=all)"
  [ -z "$dirty" ] || fail "runtime clone $REPO_ROOT has local changes: ${dirty//$'\n'/; }"
  # The target's release is verified and its binary chosen before the first read through that binary: config_prepare
  # and check A call it. A target that lacks the reads exits 2 here, in this shell, with its reason. The refusals above
  # come first, so a refused switch never runs the target's binary.
  [ -d "$RELEASE_DIR" ] || fail "no release $TARGET_SHA in $RELEASES_DIR"
  (cd "$RELEASE_DIR" && sha256sum -c sha256sums.txt) || fail "$RELEASE_DIR does not match its sha256sums.txt"
  helper_binary
  config_prepare || fail "cannot prepare --config $CONFIG_FILE"
  # A back run continues the forward switch that it reverts, whose runs its own readback adopts: check A reads that
  # switch's runs as a prior switch's, which the forward switch's failed readback left unaccounted.
  if [ "${CHARLIEBOT_SWITCH_BACK_RUN:-0}" != 1 ]; then
    check_prior_switch
  fi

  PREV_CURRENT="$(readlink "$CURRENT" 2> /dev/null || true)"
  "$SYSTEMD_USER" --check || fail "the user manager did not answer"
  OLD_SHA="$(git -C "$REPO_ROOT" rev-parse HEAD)"
  git -C "$REPO_ROOT" fetch --quiet origin || fail "cannot fetch origin in $REPO_ROOT"
  git -C "$REPO_ROOT" cat-file -e "$TARGET_SHA^{commit}" 2> /dev/null \
    || fail "target commit $TARGET_SHA is not in the runtime clone after fetching origin"
  local cron_missing
  cron_missing="$(helper cron-prompts "$HOME_DIR/config.d/cron.d" "$REPO_ROOT" "$TARGET_SHA")" \
    || fail "cron task files name prompt files that $TARGET_SHA lacks: ${cron_missing//$'\n'/; }"
  log "cron prompt check: every prompt file the cron tasks name is in $TARGET_SHA"
  PORT="$(home_helper config)" || fail "cannot read $HOME_DIR/config.yaml"
  # The access key reaches this shell through a file in a private directory: the helper writes it, the read takes it,
  # and the directory is removed before anything else runs.
  KEY_DIR="$(mktemp -d)" || fail "cannot make a temporary directory for the access key"
  home_helper access-key "$KEY_DIR/access-key" \
    && IFS= read -r KEY < "$KEY_DIR/access-key"
  read_rc=$?
  rm -rf "$KEY_DIR"
  [ "$read_rc" -eq 0 ] || fail "cannot read the access key in $HOME_DIR/credentials.yaml"
  # The check sessions' backend must resolve before the switch stops anything: a probe turn without it would run on the
  # server's new_session fallback, whose pool can sit exhausted while the switch reads an empty error and switches back.
  CHECK_BACKEND="$(helper probe-backend "$TARGET_HOME")" || fail "$CHECK_BACKEND"
  log "check backend: backends.calls.probe names $CHECK_BACKEND"
  if [ "${CHARLIEBOT_SWITCH_BACK_RUN:-0}" = 1 ] && [ -z "$(listener_pids)" ]; then
    # A back run after the forward switch's new server exited before it took the port. The clone holds the commit that
    # server ran, so that commit names the implementation whose runs the scan reads.
    LISTENER=""
    OLD_IMPL="rust $OLD_SHA"
  else
    [ "$(listener_pids | grep -c .)" -eq 1 ] || fail "expected one server listening on port $PORT"
    LISTENER="$(listener_pids)"
    OLD_IMPL="$(impl_of_pid "$LISTENER")"
    [ "$OLD_IMPL" != unknown ] || fail "pid $LISTENER on port $PORT is not a release binary"
  fi
  scan_home || fail "cannot read the run records in $HOME_DIR"
  [ -z "$BLOCKERS" ] || fail "a restart would lose live work: ${BLOCKERS//$'\n'/; }"
  # The live CPUWeight must match the installed agents slice. A release's units stage installs the target's units before
  # a switch, and this check runs before the switch installs them, so the target's file is not the reference here. The
  # target's launcher still reads the rest of its slice (the other limits and the target's file) before the stop.
  "$SCRIPT_DIR/start-server.sh" --preflight \
    --installed-units "${CHARLIEBOT_SYSTEMD_USER_DIR:-$HOME/.config/systemd/user}" \
    || fail "launcher preflight failed"
  weight_controller_check
  if [ -z "$PANE" ]; then
    PANE="$(pane_of_pid "$LISTENER")" || fail "no tmux pane runs the server on port $PORT; pass --pane"
  fi
  PANE_PID="$(tm display-message -p -t "$PANE" '#{pane_pid}' 2> /dev/null)" || fail "no tmux pane $PANE"
  WANT="rust $TARGET_RELEASE"
  if [ "${CHARLIEBOT_SWITCH_BACK_RUN:-0}" != 1 ]; then
    lab_mark gate_start
    wait_for_quiet_disk \
      || fail "the root disk read stayed above ${DISK_QUIET_MB} MB/s within ${DISK_WAIT_S}s;" \
        "the heaviest readers are the lines above"
    lab_mark gate_end
  fi
  # Each release checks its own config and source tree before the old server stops.
  local refusal
  refusal="$(helper config-check "$REPO_ROOT" "$TARGET_SHA" "$TARGET_HOME" "$RELEASE_DIR/charliebot-server")" \
    || fail "--check-config of $TARGET_SHA rejects the home $HOME_DIR: ${refusal//$'\n'/; }"
  log "config check: rust $TARGET_SHA accepts $HOME_DIR"
  # A back run's old release is the one it stops only to fail over, so the serving release's check of the home is the
  # forward switch's check, not the back run's: the forward switch restored the backup this run reads.
  if [ "${CHARLIEBOT_SWITCH_BACK_RUN:-0}" != 1 ]; then
    refusal="$(helper config-check "$REPO_ROOT" "$OLD_SHA" "$HOME_DIR" \
      "$RELEASES_DIR/$PREV_CURRENT/charliebot-server")" \
      || fail "$OLD_IMPL --check-config of $OLD_SHA rejects the home $HOME_DIR: ${refusal//$'\n'/; }"
    log "config check: $OLD_IMPL accepts $HOME_DIR at $OLD_SHA"
  fi
  log "preflight passed: $OLD_IMPL -> $WANT; clone at $OLD_SHA; pane $PANE; port $PORT"
}

# back_failed: the switch back failed: the state the server is in, then exit 3.
back_failed() {
  local head
  head="$(git -C "$REPO_ROOT" rev-parse --short HEAD 2> /dev/null)"
  log "SWITCH BACK FAILED: $*"
  log "state: listener on port $PORT is $(listener_impl); pane $PANE busy: $(pane_busy && echo yes || echo no)"
  log "state: current -> $(readlink "$CURRENT" 2> /dev/null || echo none); clone HEAD $head"
  log "state: newest server log, last lines:"
  tail -n 12 "$(readlink "$LOG_DIR/server-latest.log" 2> /dev/null)" 2> /dev/null
  exit 3
}

# new_serving: the new release is the listener on the port and answers the version route. It does not poll: the switch
# back decides from the state the switch left.
new_serving() {
  listener_is "$WANT" && version_ok
}

# keep_new CHECK: the model side failed the check on both attempts. The new release keeps serving and the switch exits
# 6: only the release's operator can tell a bad release from a bad gateway, and a switch back on a false alarm costs a
# second restart of every live session.
keep_new() {
  log "SWITCH KEPT, MODEL CHECK FAILED: $1 failed on both attempts (${CHECK_ERROR:-no error text});" \
    "$WANT serves port $PORT; clone at $(git -C "$REPO_ROOT" rev-parse --short HEAD)"
  exit 6
}

# run_check CHECK: one post-ready check, retried once when its failure is a model-side error. It returns 0 on a pass,
# and 1 when the check failed on the server's side, which the caller answers with a switch back. A model-side failure
# gets one retry: the check runs again, and when the retry fails the same way the new release keeps serving (exit 6).
run_check() {
  local check=$1 attempt=1
  while :; do
    CHECK_MODEL_ERROR=0
    CHECK_ERROR=""
    if "$check"; then
      return 0
    fi
    if [ "$CHECK_MODEL_ERROR" != 1 ]; then
      log "$check: the failure is not a model-side error, so the switch switches back"
      return 1
    fi
    if [ "$attempt" -ge 2 ]; then
      keep_new "$check"
    fi
    log "$check: model-side error on attempt $attempt: ${CHECK_ERROR:-no error text}; retrying it once"
    attempt=$((attempt + 1))
  done
}

# post_ready_checks: the checks that need a model, after the readback and so after the release path's end. Each failure
# the server owns switches back here; a model-side failure that survives its retry keeps the new release.
post_ready_checks() {
  run_check probe_turn || switch_back "the probe turn failed"
  run_check delegation_check || switch_back "the delegation check failed"
}

# live_capture_stage: capture and judge the View commits of OLD_SHA..TARGET_SHA against the new server. The stage is
# `scripts/live-capture.sh`, which a rerun runs too, so the switch and a rerun share one code path. Its output goes to
# this switch's log. It exits 7 when a commit failed and 8 when its judge waits for a live run; the caller keeps the new
# release serving either way.
live_capture_stage() {
  CHARLIEBOT_REPO_ROOT="$REPO_ROOT" CHARLIEBOT_HOME="$HOME_DIR" CHARLIEBOT_LOG_DIR="$LOG_DIR" \
    "$SCRIPT_DIR/live-capture.sh" --release "$RELEASE_DIR" --name "$(basename "${LOG%.log}")" "$OLD_SHA" "$TARGET_SHA"
}

# switch_move: the steps from a serving server to the target release at a ready server. The forward switch runs them in
# this process, and a switch back runs them in its own run (scripts/switch/back-run.sh): stop the serving server, move
# the clone and `current`, install the target commit's slice units, start it and wait for server_ready. The target's
# commit is TARGET_SHA and the release directory it starts from is TARGET_RELEASE.
switch_move() {
  lab_mark stop_start
  stop_serving
  lab_mark stop_end
  if [ "$BACK" = 0 ] && [ -n "$CONFIG_FILE" ]; then
    config_install || die "could not back up and install config.yaml"
  fi
  git -C "$REPO_ROOT" reset --keep -q "$TARGET_SHA" || die "git reset --keep $TARGET_SHA failed"
  set_current "$TARGET_RELEASE" || die "could not point current at $TARGET_RELEASE"
  install_slice_units "$TARGET_SHA" || die "the slice units of $TARGET_SHA did not install"
  lab_mark start_start
  start_in_pane || die "could not type the launcher into pane $PANE"
  wait_ready || die "the new server did not reach server_ready"
  lab_mark start_end
}

# die: a step after the switch began failed. The switch back is the answer, except inside a switch back, whose own
# failure the switch back reports.
die() {
  FAILURE="$*"
  log "step failed: $*"
  if [ "$BACK" = 1 ]; then
    back_failed "$*"
  fi
  switch_back "$*"
}

# switch_back STEP: the failure path. Once the old server has stopped, the forward switch restores any --config backup,
# and the previous release's scripts tree runs the switch back (switch_back_run). Before the old server stops, nothing
# changed and the old release keeps serving.
switch_back() {
  local step=$*
  BACK=1
  FAILURE=$step
  log "switch back: $step"
  if [ "${CHARLIEBOT_SWITCH_BACK_RUN:-0}" = 1 ]; then
    back_failed "the switch back's own run failed: $step"
  fi
  if [ "$OLD_STOPPED" = 0 ]; then
    # The new release never took the port, so the previous one still serves and nothing is switched.
    log "switch back: nothing changed; $OLD_IMPL still serves port $PORT"
    exit 2
  fi
  [ -n "$PREV_CURRENT" ] || back_failed "no release current named before the switch, so there is no release to switch back to"
  config_restore || back_failed "could not restore the config backup $CONFIG_BACKUP"
  switch_back_run "$OLD_SHA"
}

switch_forward() {
  scan_home || die "cannot read the run records in $HOME_DIR"
  [ -z "$BLOCKERS" ] || die "live work appeared after the preflight: ${BLOCKERS//$'\n'/; }"
  log "recorded $(wc -l < "$RUNS_FILE") live run(s) in $RUNS_FILE"
  record_session_reads "before the old server stops" || true
  prewarm_checkpoints
  switch_move
  record_session_reads "after the new server is ready" || true
  serving "$WANT" || die "the new server failed its readback"
  adopted || die "a live run was not adopted"
  post_ready_checks
  live_capture_stage
  local capture_rc=$?
  if [ "$capture_rc" -ne 0 ] && [ "$capture_rc" -ne 8 ]; then
    log "live capture stage failed; the new release keeps serving, nothing is switched back; $(cleanup_summary)"
    exit 7
  fi
  local head
  head="$(git -C "$REPO_ROOT" rev-parse --short HEAD)"
  if [ "$DIED_RUNS" -gt 0 ]; then
    log "SWITCH COMPLETE, BUT A RECORDED RUN DIED DURING THE SWITCH: $WANT serves port $PORT; clone at $head;" \
      "$(cleanup_summary)"
    exit 4
  fi
  if [ "$capture_rc" -eq 8 ]; then
    log "SWITCH COMPLETE, LIVE JUDGE PENDING: $WANT serves port $PORT; clone at $head;" \
      "the judge waits for a live run; $(cleanup_summary)"
    exit 8
  fi
  log "SWITCH COMPLETE: $WANT serves port $PORT; clone at $head; $(cleanup_summary)"
  exit 0
}

run_detached() {
  LOG=$DETACHED_LOG
  RUNS_FILE="${LOG%.log}.runs"
  WORK="$(mktemp -d)"
  trap 'rm -rf "$WORK"; release_lock_release' EXIT
  release_lock_take switch-server.sh "$TARGET_SHA" || exit 1
  RELEASES_REAL="$(readlink -f "$RELEASES_DIR")"
  lab_mark switch_start
  preflight
  lab_mark preflight_end
  switch_forward
}

# The switch tests (rust/crates/app/script-tests/tests/switch_server/) source this file for the probe functions. A
# sourced copy stops here and runs no switch.
if [ "${BASH_SOURCE[0]}" != "$0" ]; then
  return 0
fi

release_executor_check "$CURRENT/charliebot" "$HOME_DIR" || exit 1

if [ -n "$DETACHED_LOG" ]; then
  [ -L "$SCRIPT_DIR" ] || { echo "switch: detached execution requires the exported target scripts tree" >&2; exit 1; }
  run_detached
fi

# Foreground: run the switch in a transient user unit, and return its verdict if this process survives to see it. The
# user manager parents the unit and gives it a cgroup of its own, so no kill of this process's group, tree or cgroup
# reaches it. `--wait` exits with the unit's exit status. The environment goes over as `--setenv`, because a unit starts
# from the user manager's environment, not the caller's.
mkdir -p "$LOG_DIR"
LOG="$LOG_DIR/switch_$(date +%Y%m%d_%H%M%S).log"
echo "switch log: $LOG"
ENVIRONMENT_ARGS=()
while IFS= read -r -d '' entry; do
  ENVIRONMENT_ARGS+=("--setenv=$entry")
done < <(env -0)
TARGET_TREE_LAUNCHER="$(cat "$SCRIPT_DIR/switch/target-tree.sh")" || exit 1
# The launcher is shell text. systemd expands the ${...} forms of a service's command line before bash reads it, and
# that blanks the launcher's array and suffix forms, so the call passes --expand-environment=no.
"$SCRIPT_DIR/systemd-user.sh" systemd-run --wait --collect --quiet --expand-environment=no \
  --unit="charliebot-switch-$(date +%Y%m%d%H%M%S)-$$" --working-directory="$PWD" "${ENVIRONMENT_ARGS[@]}" -- \
  bash -c 'log=$1; shift; exec "$@" >> "$log" 2>&1 < /dev/null' bash "$LOG" \
  bash -c "$TARGET_TREE_LAUNCHER" bash "$REPO_ROOT" "$TARGET_SHA" "$LOG" "${ARGS[@]}" \
  >> "$LOG" 2>&1 < /dev/null
RC=$?
tail -n 40 "$LOG"
exit "$RC"
