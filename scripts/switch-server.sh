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
# not bring. A detached HEAD passes. The live-run scan decides whether the switch can proceed with a running
# improve loop. If it refuses, it names the loop. A loop marked stopped can still be finishing an iteration.
# The preflight runs each release's --check-config on an export of the commit that release starts on: the target's
# own commit, and the old release on OLD_SHA, the clone's commit, since the clone holds the old commit until the move.
# With --config FILE the target checks a home view with FILE as config.yaml, while the old release checks the
# unchanged home. After the stop the switch backs up config.yaml, logs the backup path and installs FILE; a switch
# back restores that backup before checking the old release.
# The preflight's order: the clone checks, the release checksums and the helper binary come first. Then the target's
# `switch-helper prewarm-checkpoints`, which builds the live home's missing fact checkpoints and then reads into the
# page cache what the new server reads before its first session list (a back run skips these reads, since the page may
# already be down), under CHARLIEBOT_SWITCH_PREWARM_WAIT_S (600 s), and the disk gate start, and run beside the
# remaining checks: check A, the
# fetch, the cron prompt check, the backend check, the live-run scan, the launcher and weight controller checks, and
# the two config checks, which run side by side. The gate's verdict ends the preflight. The switch
# waits for the prewarm and takes the last disk sample before it stops anything; a timeout or failure of the prewarm
# is logged and the switch goes on. A switch logs `preflight passed` only after the last live-run check.
# The switch then stops the old server, moves the clone with `git reset --keep <commit>` (forward or back), installs the
# target commit's slice units with scripts/install-slice-units.sh and reloads the user manager, starts the release,
# reads it back, probes a turn, checks a delegation, opens the common pages and performs five ready actions. A
# refusal changes nothing and exits 1 with the refusing release's text, except that a missing helper binary exits 2
# (below). The switch runs in a transient user unit (`systemd-run --user --wait`), because stopping the old server
# ends the master turn that started this command, and a kill of that command's process group, process tree or cgroup
# must not stop the switch. The command prints the log path and exits 0 when readback, the probe turn, delegation,
# the live pages and the five ready actions pass, whatever cleanup left (the final line names each leftover). It
# exits 2 when a check failed and the switch switched back, so the previous implementation serves again; 3 when the
# switch back failed too, and the log ends with the state the server is in, and with the old release's refusal text
# when that is the cause; 4 when the switch completed but a recorded run died during it: the new server keeps
# serving, nothing is switched back, and the log names the run and its outcome; 5 when the switch back found that the
# old release refuses the home while the new release serves: the new release keeps serving, and the log names the
# failed step and the refusal text.
#
# The standing switch rule has two checks. Both run in the preflight, after the clone check and before any release is
# selected or the server stops. Check A (the prior switch accounted for every run) is scripts/switch/prior-check.sh,
# which holds its rule.
# The `.runs` file holds every run live when the old server stops: the first read writes it, and a second read right
# before SIGTERM appends the runs that started since (`record_live_runs`). A refusal by the second read stops nothing.
# The last check before the old server stops reads its log for an open voice call, which the stop would cut: the switch
# then refuses with exit 1 and nothing stopped, without waiting. A switch back and the stop of an unready replacement
# skip the check.
# Check B (no concurrent release or switch) is the host release lock. The switch takes it in run_detached before the
# preflight, and scripts/release.sh takes it before its first stage, so a second release or switch exits at once while
# one holds the lock. The preflight therefore scans no processes.
# The preflight also logs the settings the host lacks for the target (scripts/switch/missing-settings.sh), and each
# final verdict logs the same list again. The list refuses nothing.
# The cron prompt check (`switch-helper cron-prompts`) runs in the preflight after the target fetch: each prompt_file
# that a cron task file in the home names inside the runtime clone must be a file of the target commit. A missing one
# refuses the switch before anything stops, and the refusal names each missing file.
# A version directory that the release prune reduced to its text files (scripts/release.sh removes an old version's
# binaries and web/ but keeps prompts/, skills/ and dev/ for the sessions that still name them) is not an installed
# release: the preflight refuses it before anything stops, and the refusal names scripts/release.sh as the way to
# install the commit again.
#
# A readback whose version request gets no HTTP answer logs the state of the server's processes, threads and TCP sockets
# before the switch stops that server (scripts/switch/server-state.sh).
#
# Between the stop and server_ready a holder listens on the port (scripts/switch/holder.sh), so a connection made then
# waits for the new server. CHARLIEBOT_SWITCH_HOLDER_WAIT_S replaces the holder's 90 s bound.
#
# The checks that need a model run after the readback, on the new server and the production home, so the release path
# ends at server_ready: the probe turn, the delegation check and the five ready actions. Each probe wait is bounded from
# the measured times (see PROBE_WAIT_S and DELEGATION_WAIT_S below). A check that fails because the model service or
# the gateway failed — their error text names a 5xx, a rate limit, exhausted usage quota, an exhausted pool or an
# overloaded service — is a model-side failure. It is retried once, and a second such failure switches back as any
# other failed check does: a release goes live only when every check passes. A check that fails any other way is a
# server-side failure, and the switch switches back on its first attempt. A check that hangs fails the same way, on its
# wait's bound. An unanswered request (HTTP 000) is
# retried until the check's own limit (PROBE_WAIT_S from the probe turn's start, DELEGATION_WAIT_S from the delegation
# check's start) before it counts as a failure; the bootstrap read after a success has OUTPUTS_READ_S of its own. A
# cleanup step after a check's verdict (scripts/switch/cleanup.sh) never changes the verdict: a step that fails or gets
# no answer is retried within PROBE_CANCEL_WAIT_S, and a leftover is named in a warning and in the final line.
#
# The five ready actions run after the delegation check through scripts/switch/ready-check.sh: voice, the usage
# page, chat, a scheduled task and a wake. Each is retried once and a failure switches back; a back run runs none of
# them, because the release it restores already serves. That file's header holds the actions, the voice record and
# the cleanup.
#
# Before SWITCH COMPLETE, scripts/live-capture.sh checks common pages at three sizes under the release lock.
# Preflight starts Chrome through live-shot.mjs to verify Node and the browser before stopping the old server.
# The check allows 60 s per page load and five minutes for all pages including retries.
# A second failure of any page at the same size switches back. A back run skips this check.
# Pictures stay in CHARLIEBOT_LOG_DIR/live-screenshots/<switch log name>/ until server log retention removes them.
#
# A switch that leaves the new release serving (checks passed, or exit 5) runs the clone's
# scripts/sync-skills.sh once that server answers, so the agent skill directories match the skills/ of the commit the
# clone then holds. The call goes through the clone, not the exported scripts
# tree, because the export holds scripts/ alone and only the clone sees that commit's skills/. A switch back runs
# the same step in the previous release's own tree. A failed sync changes nothing: the switch log and the final
# line name it.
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
# Each check that needs a session has one lasting session on the host, which a switch reopens and archives again
# (scripts/switch/check-session.sh), so a switch adds no check session to the store. The delegated task's own session
# is new each time, because a new delegation is what that check proves.
#
# The probe turn runs after the readback, in its session. That session and every session the delegation check
# opens name the backend `backends.calls.probe` of the home's config, so none falls back to the `new_session` backend
# the server would otherwise give them; the preflight refuses a config that names no such backend before it stops
# anything. The probe session is created with `status_checks` false, so its turn owes no status command. Its message
# carries the request id `switch-server-probe:<session>:<mark>`, and with both the server sends the turn no web follow-up
# prompt, so the run ends after the model's answer. The probe passes once its run ends success with an assistant
# message, within PROBE_WAIT_S of the turn's start. A run that records its answer and then ends success closes by
# itself, so the probe does not stop it. A run that ends otherwise, that ends success with no assistant message, or
# that does not end within the wait, fails the probe. The archive then stops every run of the session that has not
# ended, and repeats the stop and the archive while the server answers 409: a follow-up run can start after the turn.
# It reads run states, message roles and the mark in its own message, so the model's text cannot fail a healthy
# server. A reopened session's earlier runs and answers do not count.
#
# The delegation check runs after the probe turn. The probe proves that the server answers. The check proves that the
# server creates a worktree on a repository and that the worker's shell runs there and returns output, which the probe
# does not exercise. The check opens its session, then delegates one script-run task on the runtime clone, with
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
# CHARLIEBOT_SWITCH_DELEGATION_WAIT_S replaces the 150 s delegation wait. The ready actions read their own bounds from
# CHARLIEBOT_SWITCH_VOICE_WAIT_S, _USAGE_WAIT_S, _CHAT_WAIT_S, _CRON_WAIT_S, _WAKE_WAIT_S and
# _ACTIONS_CLEANUP_WAIT_S (scripts/switch/ready-actions.sh). The tests shorten the stop, ready, probe, delegation and
# action waits. CHARLIEBOT_SWITCH_OUTCOME_WAIT_S replaces the 180 s readback wait for a run's outcome.
# CHARLIEBOT_SWITCH_DISK_QUIET_MB, CHARLIEBOT_SWITCH_DISK_WAIT_S and
# CHARLIEBOT_SWITCH_DISK_SAMPLE_S replace the disk preflight's 40 MB/s threshold, 15 min bound and 10 s sample window;
# CHARLIEBOT_SWITCH_DISKSTATS, CHARLIEBOT_SWITCH_MOUNTINFO, CHARLIEBOT_SWITCH_CGROUP_ROOT and CHARLIEBOT_SWITCH_PROC
# replace the /proc and /sys/fs/cgroup paths the disk preflight reads, so its tests inject their own.
# CHARLIEBOT_SWITCH_LAB_MARKS=1 logs a lab_mark line at each stage boundary (the preflight, the disk gate, the stop and
# the start) for a lab that times the flow; a switch without the variable logs no such lab_mark line.
# CHARLIEBOT_SYSTEMD_USER_DIR replaces the user manager's unit directory the slice units install into.
#
# The host release lock: one lock file per host, outside the repository, named once by scripts/release/lock.sh. The
# lock covers the switch through a switch back or until SWITCH COMPLETE. The back run (scripts/switch/back-run.sh)
# uses the same lock API at a per-run path while the forward run retains the host lock. A caller that finds the host
# lock held exits 1 at once and prints the holder's record — script, commit, pid and start time — read from beside the
# lock; a holder that died left the lock free, because the lock is `flock` on an open descriptor.
#
# The disk preflight reads files only. It samples the root disk's read rate and waits while the rate stays above the
# threshold, up to the bound, logging why it waits. A quiet disk proceeds at once. On timeout the switch exits 1 with
# the old server untouched, and the log names the heaviest session cgroups and processes over the last sample with
# their bytes. The threshold and bound are the 40 MB/s and 15 min the switch runbook has used live: the
# findings' 20 MB/s over 60 s sits inside the quiet tail of the 2026-10-29 incident (0.1-25 MB/s), where it would keep
# waiting after the reader ended, while 40 MB/s leaves at least 85 MB/s of the 125 MB/s volume for the boot's reads.
# The disk can turn busy while the prewarm waits, so the move takes one more bounded sample of the same readings just
# before it stops the old server, adding /proc/pressure/io's `some avg60` to the rate: it waits while the rate stays
# above the threshold or the pressure reaches DISK_PRESSURE_LIMIT (scripts/switch/disk.sh). The MB/s limit alone once
# let a switch through while `some avg60` read 56 and the page was away 39 s. The second read of the live runs can
# itself take long on a busy disk, so the pressure is read once more right before the stop; at the limit the switch
# waits again and then reads the runs again. All waits of one switch share the bound, counted from the gate's start.
# On timeout the switch refuses with the old server untouched and the heaviest readers named, as the gate's timeout
# does.
# A switch back skips the gate and the pre-stop readings: the previous release starts from a page cache the new
# release's start has just filled, and the bound would otherwise hold a switch back for up to its 15 minutes.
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
# The state of a server that leaves the readback's version request unanswered, logged before the switch back stops it.
. "$SCRIPT_DIR/switch/server-state.sh"
# Check A of the standing switch rule: the prior switch accounted for every run it recorded.
. "$SCRIPT_DIR/switch/prior-check.sh"
. "$SCRIPT_DIR/switch/delegation-removal.sh"
# The checks' requests (check_api retries an unanswered one until the check's limit) and their cleanup after their
# verdicts: each step is retried, and a leftover is named for the final line.
. "$SCRIPT_DIR/switch/check-request.sh"
. "$SCRIPT_DIR/switch/cleanup.sh"
# The lasting sessions the checks reopen.
. "$SCRIPT_DIR/switch/check-session.sh"
# The switch back's hand-off to the previous release's own scripts tree.
. "$SCRIPT_DIR/switch/back-run.sh"
# The tmux pane that runs the server.
. "$SCRIPT_DIR/switch/pane-lookup.sh"
. "$SCRIPT_DIR/switch/disk.sh" || exit 1
. "$SCRIPT_DIR/switch/parallel.sh" || exit 1
. "$SCRIPT_DIR/switch/finish.sh" || exit 1
# The holder that keeps the port open between the two servers.
. "$SCRIPT_DIR/switch/holder.sh" || exit 1
# The settings the target's example config names and this host's config.yaml lacks, for the release report.
. "$SCRIPT_DIR/switch/missing-settings.sh" || exit 1
# The open-voice-call read that refuses a stop.
. "$SCRIPT_DIR/switch/talk-open.sh" || exit 1
# The skill sync a switch that leaves a release serving runs once the new server answers.
. "$SCRIPT_DIR/switch/skill-sync.sh"
# The five ready actions, the voice backend record and the key file they read.
. "$SCRIPT_DIR/switch/ready-check.sh" || exit 1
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
CHECK_MARK=""    # the mark of this use of a check's session, when an answer in it can be an earlier switch's
CHECK_PRIOR_RUN="" # the newest run a reopened check session already held
CHECK_USE=""     # names this use of a check's session in its archive request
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
fail() { stop_background; log "preflight failed: $*"; exit 1; }

# Older readers count this line as a switch even if a later check refuses. Keep it after the last run scan.
preflight_passed() {
  # Format the timestamp in Bash to avoid starting date between the final scan and SIGTERM.
  local now=$EPOCHREALTIME
  printf '%(%Y-%m-%d %H:%M:%S)T.%s switch: preflight passed: %s -> %s; clone at %s; pane %s; port %s\n' \
    "${now%[.,]*}" "${now: -6:3}" "$OLD_IMPL" "$WANT" "$OLD_SHA" "$PANE" "$PORT"
}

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
  probe_verb "$1" home-helper interrupted-after-stop "$home" probe probe probe || return 1
  probe_verb "$1" home-helper access-key "$home" "$key" || return 1
  probe_verb "$1" runs-missing "$home" || return 1
  probe_verb "$1" prior-stop-line "$home" || return 1
  probe_verb "$1" new-server-logs "$home" 0 || return 1
  probe_verb "$1" cron-prompts "$home" "$home" 0 || return 1
  probe_verb "$1" config-check "$home" 0 "$home" "$home" || return 1
  probe_verb "$1" config-backup "$home" || return 1
  probe_verb "$1" config-replace "$home" "$home" || return 1
  probe_verb "$1" config-view "$home" "$home" "$home" || return 1
  probe_verb "$1" delegation-remove "$home" "" "" || return 1
  probe_verb "$1" prewarm-checkpoints "$home" || return 1
  probe_verb "$1" hold-listener "$home" "$key" 0 || return 1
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

# This helper changes nothing in the home but the scan's `state/switch_ended_runs`. `config` prints the port;
# `access-key FILE` writes the access key to FILE, created mode 0600, and prints nothing, so no output of the helper
# carries the key. `scan` takes the running implementation (`rust <sha>`) and prints one line per live Run (live) and
# one per refusal (block); `alive` prints alive or ended for a recorded (pid, pid start); `outcome` reads the terminal
# fact so readback can distinguish a completed run from one the stop killed; `own-failure`, `cancelled-before-stop` and
# `interrupted-after-stop` read the rules of adopted and of check A.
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
    interrupted-after-stop) helper home-helper interrupted-after-stop "$HOME_DIR" "$1" "$2" "$3" ;;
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
  server_state_watch
  poll 15 version_ok || {
    log "readback: /api/internal/version did not answer 200 (got $API_STATUS$(api_failure_note))"
    server_state_report
    return 1
  }
  server_state_discard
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
  # A reopened session's newest run can be an earlier switch's: until this use's run exists, there is none.
  if [ -n "$CHECK_PRIOR_RUN" ] && [ "$CHECK_RUN" = "$CHECK_PRIOR_RUN" ]; then
    CHECK_RUN=""
    CHECK_STATE=""
  fi
}

# run_ended STATE: the run has ended. A stopped run never launched, so it never will.
run_ended() {
  case "$1" in
    success | failed | interrupted | stopped) return 0 ;;
    *) return 1 ;;
  esac
}

# assistant_messages: how many assistant messages the bootstrap in $WORK/body holds, the open draft included. A tool
# call is part of its turn's assistant message, so a tool call counts here too. With CHECK_MARK set, only those after
# the message that holds the mark count, so a reopened session's older answers do not.
assistant_messages() {
  helper assistant-messages "$WORK/body" ${CHECK_MARK:+"$CHECK_MARK"}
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
  local message="Reply with the single word HELLO. This turn ends after that one reply. (switch check $CHECK_MARK)"
  check_api "$CHECK_END" POST "/api/chat/$CHECK_SESSION/message" \
    "{\"content\":\"$message\",\"request_id\":\"switch-server-probe:$CHECK_SESSION:$CHECK_MARK\"}"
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
      "{\"request_id\":\"switch-archive:$CHECK_SESSION:$CHECK_USE\"}"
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

# check_reopen KIND: reopens the kept session of KIND into CHECK_SESSION, with its newest run in CHECK_PRIOR_RUN.
# It returns 1 when none is kept, or when the server does not reopen it (it is missing, refused, or already open) or
# does not list its runs: the caller then creates a session.
check_reopen() {
  CHECK_USE="$(check_mark)"
  CHECK_PRIOR_RUN=""
  check_session_take "$HOME_DIR" "$1" "$CHECK_BACKEND"
  [ -n "$TAKEN_SESSION" ] || return 1
  check_api "$CHECK_END" POST "/api/sessions/$TAKEN_SESSION/unarchive" ""
  if [ "$API_STATUS" != 200 ] || ! grep -Fq "\"$TAKEN_SESSION\"" "$WORK/body"; then
    log "$CHECK_LABEL: the kept session $TAKEN_SESSION did not reopen (answer $API_STATUS); creating a new one"
    return 1
  fi
  CHECK_SESSION=$TAKEN_SESSION
  check_read_run || {
    log "$CHECK_LABEL: the kept session $TAKEN_SESSION did not list its runs; creating a new one"
    CHECK_SESSION=""
    return 1
  }
  CHECK_PRIOR_RUN=$CHECK_RUN
  CHECK_RUN=""
  CHECK_STATE=""
  check_log "reopened"
}

# probe_turn: runs the stages in the probe's lasting session and archives it whatever the stages found, so the live
# home keeps no open probe session.
probe_turn() {
  local verdict=0
  CHECK_LABEL=probe
  CHECK_START="$(check_clock)"
  CHECK_END=$((CHECK_START + PROBE_WAIT_S * 1000000))
  CHECK_SESSION=""
  CHECK_RUN=""
  CHECK_STATE=""
  CHECK_OUTPUTS=0 # assistant messages at the last answered bootstrap read; a wait can end before any read
  CHECK_MARK="$(check_mark)"
  require_probe_backend || return 1
  if ! check_reopen probe; then
    TAKEN_USES=0
    probe_create || return 1
  fi
  probe_run_stages || verdict=1
  if cleanup_step archive "$CHECK_SESSION" check_archive && [ "$verdict" = 0 ]; then
    check_session_keep "$HOME_DIR" probe "$CHECK_BACKEND" "$CHECK_SESSION" "$TAKEN_USES"
  fi
  return "$verdict"
}

# probe_create: creates the probe's session into CHECK_SESSION.
probe_create() {
  # The probe session turns its status checks off: the switch archives it after its one reply. The server's web
  # follow-ups stand down for it on that setting and the message's request id (probe_run_stages).
  check_api "$CHECK_END" POST /api/sessions/ \
    "{\"name\":\"switch probe\",\"backend\":$(json_quote "$CHECK_BACKEND"),\"status_checks\":false}"
  [ "$API_STATUS" = 200 ] || {
    log "probe: creating a session answered $API_STATUS"
    return 1
  }
  CHECK_SESSION="$(json_field id)" || return 1
  check_log "created"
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

# delegation_open: reopens or creates the session that holds the task. The archive closes it and the task's session.
delegation_open() {
  if check_reopen delegation; then
    DELEG_PARENT=$CHECK_SESSION
    DELEG_USES=$TAKEN_USES
    return 0
  fi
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
  CHECK_PRIOR_RUN=""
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

# delegation_cleanup VERDICT: the check's cleanup after its verdict (0 is a pass). It stops the task's run, removes its worktree and branch
# unless a live run keeps them (delegation_clear_and_remove), and archives the check's session. Each step runs whatever
# the verdict was, and a step that fails is retried, then left over (cleanup_step); it never changes the verdict. A kept
# worktree is not a leftover: its live run owns it, and the kept line names both.
delegation_cleanup() {
  # The task session's runs are all this check's own.
  CHECK_PRIOR_RUN=""
  if [ -n "$DELEG_CHILD" ]; then
    CHECK_SESSION=$DELEG_CHILD
    cleanup_step "stop and worktree removal" "$DELEG_CHILD" delegation_clear_and_remove
  fi
  if [ -n "$DELEG_PARENT" ]; then
    CHECK_SESSION=$DELEG_PARENT
    CHECK_RUN=""
    if cleanup_step archive "$DELEG_PARENT" check_archive && [ "$1" = 0 ]; then
      check_session_keep "$HOME_DIR" delegation "$CHECK_BACKEND" "$DELEG_PARENT" "$DELEG_USES"
    fi
  fi
}

# delegation_check: delegates one script-run task on the runtime clone, from the check's lasting session, and judges the task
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
  CHECK_OUTPUTS=0 # assistant messages at the last answered bootstrap read; a wait can end before any read
  CHECK_MARK="" # the task's session is new, so every answer in it is this check's
  CHECK_PRIOR_RUN=""
  DELEG_PARENT=""
  DELEG_USES=0
  DELEG_CHILD=""
  DELEG_RUN=""
  FIRST_CWD=""
  FIRST_RESULT=""
  RUN_BACKEND=""
  require_probe_backend || return 1
  delegation_open && delegation_run || verdict=1
  delegation_cleanup "$verdict"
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
  # The read of the live runs that the stop follows is always the last one: a disk wait after it reads them again.
  while :; do
    record_live_runs || die "cannot refresh the run records in $HOME_DIR before the old server stops"
    [ -z "$BLOCKERS" ] || die "live work appeared before the old server stopped: ${BLOCKERS//$'\n'/; }"
    # A switch back does not wait, and neither does the stop of an unready replacement.
    [ "$OLD_STOPPED" = 0 ] && [ "${CHARLIEBOT_SWITCH_BACK_RUN:-0}" != 1 ] || break
    wait_again_before_stop || break
  done
  # A restart cuts a voice call. This read stays the last check before the stop, so put nothing slow after it.
  if [ "$OLD_STOPPED" = 0 ] && [ "${CHARLIEBOT_SWITCH_BACK_RUN:-0}" != 1 ] \
    && talk_call_open "$LOG_DIR/server-latest.log"; then
    fail "$TALK_CALL_REFUSAL"
  fi
  # Stopping an unready replacement reuses this function after the original server has stopped.
  [ "$OLD_STOPPED" = 1 ] || preflight_passed
  holder_start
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
  if [ -z "$pids" ]; then
    preflight_passed
    holder_start
  fi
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
  # The prune of scripts/release.sh leaves only the text files of an old version, without charliebot-server. Refuse
  # it here, before sha256sum and the helper binary, with nothing stopped.
  { [ -f "$RELEASE_DIR/charliebot-server" ] && [ ! -L "$RELEASE_DIR/charliebot-server" ]; } \
    || fail "$RELEASE_DIR holds only the text files of a reduced release, not an installed release; reinstall it with scripts/release.sh $TARGET_SHA"
  (cd "$RELEASE_DIR" && sha256sum -c sha256sums.txt) || fail "$RELEASE_DIR does not match its sha256sums.txt"
  helper_binary
  config_prepare || fail "cannot prepare --config $CONFIG_FILE"
  start_background_checks
  # A back run continues the forward switch that it reverts, whose runs its own readback adopts: check A reads that
  # switch's runs as a prior switch's, which the forward switch's failed readback left unaccounted.
  if [ "${CHARLIEBOT_SWITCH_BACK_RUN:-0}" != 1 ]; then
    check_prior_switch
    timeout 10 node --version >/dev/null || fail "page check requires a working node executable"
    timeout 30 node "$SCRIPT_DIR/live-shot.mjs" --preflight || fail "page check cannot start Chrome through node"
  fi

  PREV_CURRENT="$(readlink "$CURRENT" 2> /dev/null || true)"
  "$SYSTEMD_USER" --check || fail "the user manager did not answer"
  OLD_SHA="$(git -C "$REPO_ROOT" rev-parse HEAD)"
  git -C "$REPO_ROOT" fetch --quiet origin || fail "cannot fetch origin in $REPO_ROOT"
  git -C "$REPO_ROOT" cat-file -e "$TARGET_SHA^{commit}" 2> /dev/null \
    || fail "target commit $TARGET_SHA is not in the runtime clone after fetching origin"
  read_missing_settings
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
  check_release_configs
  wait_for_disk_gate
  [ -n "$DETACHED_LOG" ] || preflight_passed
}

# back_failed: the switch back failed: the state the server is in, then exit 3.
back_failed() {
  local head
  head="$(git -C "$REPO_ROOT" rev-parse --short HEAD 2> /dev/null)"
  holder_end
  log_missing_settings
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

# run_check CHECK: one post-ready check, retried once when its failure is a model-side error. It returns 0 on a pass,
# and 1 when the check failed and the caller must switch back: a server-side failure fails on the first attempt, and a
# model-side failure that survives its retry switches back too, so a release goes live only when every check passes. A
# back run logs a model-side failure that survives its retry and keeps the old release serving, because that release
# already serves.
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
      if [ "${CHARLIEBOT_SWITCH_BACK_RUN:-0}" = 1 ]; then
        log "$check: model-side error on both attempts (${CHECK_ERROR:-no error text});" \
          "the back run keeps the old release serving"
        return 0
      fi
      log "$check: model-side error on both attempts (${CHECK_ERROR:-no error text}); the switch switches back"
      return 1
    fi
    log "$check: model-side error on attempt $attempt: ${CHECK_ERROR:-no error text}; retrying it once"
    attempt=$((attempt + 1))
  done
}

# post_ready_checks: the checks that need the new server after the readback and so after the release path's end. A
# failed check switches back here. A back run runs only the probe turn and the delegation check: the release it
# restores already serves, so the page check and the ready actions have nothing to prove, and a model-side failure
# that survives its retry is logged and does not fail the back run.
post_ready_checks() {
  run_check probe_turn || switch_back "the probe turn failed"
  run_check delegation_check || switch_back "the delegation check failed"
  if [ "${CHARLIEBOT_SWITCH_BACK_RUN:-0}" != 1 ]; then
    live_capture_stage || switch_back "the live page check failed"
    ready_actions || switch_back "the ready actions failed"
  fi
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
  if ! wait_ready; then
    holder_stop_unready
    die "the new server did not reach server_ready"
  fi
  holder_taken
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
  # The switch back runs the previous release's own scripts, which may know no holder.
  holder_end
  if [ "${CHARLIEBOT_SWITCH_BACK_RUN:-0}" = 1 ]; then
    back_failed "the switch back's own run failed: $step"
  fi
  if [ "$OLD_STOPPED" = 0 ]; then
    # The new release never took the port, so the previous one still serves and nothing is switched.
    log_missing_settings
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
  if ! record_voice_offer; then
    log "refusing the switch: cannot prepare the ready actions' key; nothing stopped"
    exit 1
  fi
  prewarm_checkpoints
  if [ "${CHARLIEBOT_SWITCH_BACK_RUN:-0}" != 1 ]; then
    wait_for_quiet_disk before-stop || fail "disk check failed before the stop"
  fi
  switch_move
  serving "$WANT" || die "the new server failed its readback"
  adopted || die "a live run was not adopted"
  post_ready_checks
  sync_skills
  finish_switch
}

run_detached() {
  LOG=$DETACHED_LOG
  RUNS_FILE="${LOG%.log}.runs"
  WORK="$(mktemp -d)"
  trap 'holder_end; stop_background; rm -rf "$WORK" ${ACTIONS_KEY_DIR:+"$ACTIONS_KEY_DIR"}; release_lock_release' EXIT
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
