#!/usr/bin/env bash
# One improve trial side outside a round, run on the round host.
#
#   side-outside-round.sh --side <name> --tree-commit <full sha> --seed-home <dir> \
#     --probe-answer <file> --origin <git url> [side options] [-- <click driver command>]
#
# The sides and their options:
#   screenshot   --label <name> --view <path> --evidence-dir <absolute dir>
#                runs the kit's dev/improve/shoot-side.sh for <view> into <dir>;
#   first-screen --sender <session id> --view <path>
#                runs the kit's dev/improve/first-screen-side.sh, which writes its timeline into the side output;
#   page-load    --label <name>
#                runs the kit's dev/improve/page-load/perf-side.sh;
#   click        a driver command after `--`
#                runs that command, as a round's own click driver does, under the trial.
#
# The side's environment is the one dev/improve/side-env.sh owns for a round side (side_env_export_launch and
# side_env_export, which the round runner calls too), so a manual side takes the round profile home, the live
# revision's kit and skills, the browser, the probe answer and the PATH a round's side gets. This file adds only the
# values that name the side outside a round: the pinned tree, the build of it, the run directory and the TMPDIR.
#
# The tree is never a direction's round clone. The entry owns a bare mirror and a checkout of the tree commit under
# ~/improve/outside-round/, pinned by the full sha, and builds the round's three programs from that checkout. The tree
# commit is recorded in the run directory and in the side output.
#
# Every input is asserted before the bench lock and before any trial server starts: a missing or wrong input refuses by
# name with exit 2 and starts nothing. The host check refuses every host but the round host. The probe answer is the
# file the round's launcher ships; the entry copies it into the run directory and the trial reads that copy as
# CHARLIEBOT_TRIAL_PROBE_ANSWER. The probe member's credential key stays in the round profile home's credentials.yaml,
# read in place under the credential the answer names. Nothing prints a secret and no credential file leaves the host.
#
# A page-load side can wait 900 s for the host's load (side-capacity.sh) and then 900 s for the bench lock before it
# measures, so a caller whose foreground command has a time limit runs this entry in the background.
#
# IMPROVE_TRIAL_USE_LOCK reaches dev/improve/trial-side.sh unchanged, so the caller chooses whether the side holds the
# host's bench lock. The side's record and raw output stay in its run directory, which this entry prints on stderr.
#
# After the input checks the side starts only with 25,000 MiB of MemAvailable. Then everything else, the build, the seed
# copy, the driver and the browser included, runs in one systemd user scope with MemoryMax=16G and MemorySwapMax=0. The
# trial server keeps its own scope, which trial.sh starts.
#
# Exit: the side's exit status, as dev/improve/trial-side.sh and scripts/release/trial.sh give it; 2 a refused input,
# with nothing started; 10 a capacity skip below the memory floor, with nothing started; 3 a MemAvailable that cannot be
# read, with nothing started; 1 a setup failure, such as a fetch or a build. A scope that an OOM kill ended is named with
# its cap on stderr, and the entry then exits non-zero.
set -uo pipefail

readonly SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
# outside-round.sh sources the side environment's one owner, side-env.sh, which the round runner calls too.
source "$SCRIPT_DIR/outside-round.sh" \
  || { printf 'side-outside-round.sh: cannot read %s\n' "$SCRIPT_DIR/outside-round.sh" >&2; exit 1; }
source "$SCRIPT_DIR/side-binary.sh" \
  || { printf 'side-outside-round.sh: cannot read %s\n' "$SCRIPT_DIR/side-binary.sh" >&2; exit 1; }
source "$SCRIPT_DIR/round-memory.sh" \
  || { printf 'side-outside-round.sh: cannot read %s\n' "$SCRIPT_DIR/round-memory.sh" >&2; exit 1; }

# The floor is the round launch's (remote-launch.sh): room for the round's 19G cap plus about 5 GB for the host's other
# work. A side needs no more than a round does.
readonly SIDE_MIN_AVAILABLE_MIB=25000
# The cap is the trial server's own (trial.sh). Measured, one page-load side in one 16G scope held at most 1,449 MiB of
# anonymous memory, the rest being file cache, and a cold build peaked at 3,488 MiB.
readonly SIDE_MEMORY_MAX=16G

# require_available_memory: exit 10 below the floor and 3 when MemAvailable cannot be read. This gate stays out of
# side_capacity_gate, which also runs inside a round, where the round's own memory lowers the reading.
require_available_memory() {
  local meminfo available_mib
  if ! meminfo=$(cat -- /proc/meminfo 2>/dev/null); then
    printf '%s: preflight failed: cannot read /proc/meminfo for the capacity check; the side was not started\n' \
      "${0##*/}" >&2
    exit 3
  fi
  if [[ ! $'\n'$meminfo =~ $'\n'MemAvailable:\ +([0-9]+)\ kB ]]; then
    printf '%s: preflight failed: cannot parse MemAvailable in /proc/meminfo; the side was not started\n' \
      "${0##*/}" >&2
    exit 3
  fi
  available_mib=$(( 10#${BASH_REMATCH[1]} / 1024 ))
  if (( available_mib < SIDE_MIN_AVAILABLE_MIB )); then
    printf 'capacity-skip: the improve host %s reports MemAvailable %s MiB, below the fixed floor of %s MiB; '\
'the side was not started\n' "$HOSTNAME" "$available_mib" "$SIDE_MIN_AVAILABLE_MIB" >&2
    exit 10
  fi
}

# run_in_scope <origin> <tree commit> <run dir> <live kit dir> <seed home> <side command...>: the part of the entry
# that runs inside the capped scope, in the environment that the outer part exported.
run_in_scope() {
  local origin=$1 tree_commit=$2 run_dir=$3 live_kit_dir=$4 seed_home=$5
  shift 5
  # The pinned checkout and the build of it, outside the bench lock. Nothing here is a direction's round clone.
  outside_round_side_prepare "$origin" "$tree_commit"
  [[ -x $side_build_dir/charliebot-server ]] \
    || outside_round_fail "the build of $tree_commit holds no server binary: $side_build_dir/charliebot-server"
  cd -- "$side_tree" || outside_round_fail "cannot enter the side's tree $side_tree"
  # The server binary must be the pinned tree's, checked before trial-side.sh takes the lock.
  side_binary_check "$tree_commit" "$side_build_dir/charliebot-server" || exit 2

  printf '%s\n' "$tree_commit" >"$run_dir/tree-commit" \
    || outside_round_fail "cannot record the tree commit in $run_dir"

  # The command the trial runs: it records the tree commit in the side output, then runs the side's driver with the
  # trial's environment (CHARLIEBOT_SERVE_URL, CHARLIEBOT_SERVE_AUTH_HEADER, IMPROVE_MOCK_HOME, IMPROVE_SIDE_OUTPUT).
  local -a trial_command=(bash -c
    'printf "%s\n" "$1" >"${IMPROVE_SIDE_OUTPUT:?}/tree-commit" || exit 1; shift; exec "$@"'
    side-outside-round "$tree_commit" "$@")

  printf '%s: side %s on tree %s; run directory %s\n' "${0##*/}" "$side" "$tree_commit" "$run_dir" >&2
  exec bash "$live_kit_dir/dev/improve/trial-side.sh" --serve --seed-home "$seed_home" \
    "$tree_commit" "$side_build_dir/charliebot-server" -- "${trial_command[@]}"
}

# The entry starts this form of itself in the scope: --in-scope <side name> <run_in_scope arguments...>.
if [[ ${1-} == --in-scope ]]; then
  side=$2
  shift 2
  run_in_scope "$@"
fi

side= tree_commit= seed_home= probe_answer= origin=
label= view= sender= evidence_dir=
driver=()
value_of() {
  (( $# >= 2 )) || refuse "$1 names no value"
  printf '%s' "$2"
}
while (( $# )); do
  case $1 in
    --side)
      side=$(value_of "$@") || exit 2
      shift 2
      ;;
    --tree-commit)
      tree_commit=$(value_of "$@") || exit 2
      shift 2
      ;;
    --seed-home)
      seed_home=$(value_of "$@") || exit 2
      shift 2
      ;;
    --probe-answer)
      probe_answer=$(value_of "$@") || exit 2
      shift 2
      ;;
    --origin)
      origin=$(value_of "$@") || exit 2
      shift 2
      ;;
    --label)
      label=$(value_of "$@") || exit 2
      shift 2
      ;;
    --view)
      view=$(value_of "$@") || exit 2
      shift 2
      ;;
    --sender)
      sender=$(value_of "$@") || exit 2
      shift 2
      ;;
    --evidence-dir)
      evidence_dir=$(value_of "$@") || exit 2
      shift 2
      ;;
    --)
      shift
      driver=("$@")
      break
      ;;
    *) refuse "unknown option: $1" ;;
  esac
done

case $side in
  screenshot | first-screen | click) direction=ux ;;
  page-load) direction=perf ;;
  '') refuse "--side names the side to run: screenshot, click, first-screen or page-load" ;;
  *) refuse "--side is screenshot, click, first-screen or page-load, got $side" ;;
esac

[[ -n $tree_commit ]] || refuse "--tree-commit names the full sha of the tree the side serves"
[[ $tree_commit =~ ^[0-9a-f]{40}$ ]] || refuse "--tree-commit is a full lowercase sha, got $tree_commit"
[[ -n $seed_home ]] || refuse "--seed-home names the shared mock home the trial seeds from"
[[ $seed_home == /* ]] || refuse "--seed-home is an absolute path, got $seed_home"
[[ -d $seed_home ]] || refuse "the seed home is missing: $seed_home"
[[ -s $seed_home/manifest.json ]] \
  || refuse "the seed home is no mock home: $seed_home/manifest.json is missing or empty"
[[ -n $probe_answer ]] || refuse "--probe-answer names the file that holds the round's probe answer"
[[ $probe_answer == /* ]] || refuse "--probe-answer is an absolute path, got $probe_answer"
[[ -r $probe_answer ]] || refuse "the probe answer is not readable: $probe_answer"
[[ -n $origin ]] || refuse "--origin names the git origin that holds the tree commit"

case $side in
  screenshot)
    [[ -n $label ]] || refuse "--label names the screenshots' file name part"
    [[ -n $view ]] || refuse "--view names the page path to capture"
    [[ -n $evidence_dir ]] || refuse "--evidence-dir names the directory the screenshots go to"
    [[ $evidence_dir == /* ]] || refuse "--evidence-dir is an absolute path, got $evidence_dir"
    ;;
  first-screen)
    [[ -n $sender ]] || refuse "--sender names the session the relayed message comes from"
    [[ -n $view ]] || refuse "--view names the session page to record"
    ;;
  page-load)
    [[ -n $label ]] || refuse "--label names the side's output files"
    ;;
  click)
    (( ${#driver[@]} > 0 )) || refuse "--side click names its driver command after --"
    if [[ ${driver[0]} == */* ]]; then
      [[ ${driver[0]} == /* ]] || refuse "the click driver is an absolute path or a command on PATH, got ${driver[0]}"
      [[ -x ${driver[0]} ]] || refuse "the click driver is not executable: ${driver[0]}"
    else
      command -v "${driver[0]}" >/dev/null 2>&1 \
        || refuse "the click driver ${driver[0]} is not on PATH"
    fi
    ;;
esac

# The scratch root is the round's own default, which the side environment owns: a bad IMPROVE_SCRATCH_ROOT refuses here.
side_env_resolve_scratch_root || refuse "$side_env_error"
scratch_root=$side_env_scratch_root

# The host check comes before the round state is read: a run on any other host refuses here by name.
outside_round_require_round_host
outside_round_enter

[[ -d $live_kit_dir/dev ]] || refuse "the live revision $live_revision has no kit: $live_kit_dir"
[[ -f $live_kit_dir/dev/improve/trial-side.sh ]] \
  || refuse "the live revision $live_revision has no trial-side.sh: $live_kit_dir/dev/improve/trial-side.sh"
[[ -f $live_kit_dir/scripts/release/trial.sh ]] \
  || refuse "the live revision $live_revision has no trial.sh: $live_kit_dir/scripts/release/trial.sh"
[[ -f $live_kit_dir/scripts/home-paths.sh ]] \
  || refuse "the live revision $live_revision has no home-paths.sh: $live_kit_dir/scripts/home-paths.sh"
[[ -d $live_skills_dir ]] || refuse "the live revision $live_revision has no skills: $live_skills_dir"

side_env_resolve_browser "$HOME" || refuse "the pinned browser: $side_env_browser_error"
browser=$side_env_browser_path

run_stamp=$(date -u +%Y%m%dT%H%M%SZ)
run_id="$run_stamp-$$-$RANDOM"
run_dir="$OUTSIDE_ROUND_ROOT/runs/$run_id-$side"
# The trial's scratch root stays short: its tmux and Chromium sockets must stay under the socket-path limit, and a path
# under the entry's own root is too long for them. The round's own scratch root is this one.
export CHARLIEBOT_RELEASE_RUN_DIR=$run_dir

side_tree="$OUTSIDE_ROUND_ROOT/trees/$tree_commit"
side_build_dir=$(outside_round_build_dir "$tree_commit")

# The one side environment, in the two steps the round takes it: the launch values and the runner's tools first, then
# the kit, the skills and the browser. The entry adds only the checkout and the build of the pinned tree on PATH ahead
# of the runner's tools.
side_env_export_launch home="$CHARLIEBOT_HOME" repo_root="$side_tree" \
  claude_config_dir="$(side_env_claude_config_dir "$HOME")" \
  probe_answer="$run_dir/probe-answer.json" direction="$direction" runner_bin="$OUTSIDE_ROUND_RUNNER_ROOT/bin" \
  || refuse "the side environment is incomplete: $side_env_error"
side_env_export kit_revision="$live_revision" kit_dir="$live_kit_dir" skills_dir="$live_skills_dir" \
  browser="$browser" path_prefix="$side_build_dir" \
  || refuse "the side environment is incomplete: $side_env_error"
export IMPROVE_ROUND_START=$(side_env_round_stamp)

# Every tool the trial and the drivers call must resolve before the side takes the bench lock. A missing one is refused
# here by name, so the side never waits for the lock and then fails its trial preflight.
for tool in charlie-code charliebot mock-home node jq systemd-run ss pgrep cargo git flock setsid nice install \
  sha256sum; do
  command -v "$tool" >/dev/null 2>&1 || refuse "cannot find $tool on PATH for the side"
done

# The probe answer is the round's, shipped with the launch: it names the option id, model and api_base the serve trial
# starts its model endpoint from. The credential key stays in the round profile home's credentials.yaml; it is read
# there under the name the answer gives, and its value is never printed.
jq -e '(.option.id? | type == "string") and (.option.model? | type == "string")' "$probe_answer" >/dev/null 2>&1 \
  || refuse "the probe answer $probe_answer names no option id and model"
jq -e '.option.api_base? | type == "string"' "$probe_answer" >/dev/null 2>&1 \
  || refuse "the probe answer $probe_answer names no api_base, which the serve trial needs"
probe_credential=$(jq -r '.option.credential // empty' "$probe_answer") \
  || refuse "cannot read the probe answer $probe_answer"
if [[ -n $probe_credential ]]; then
  probe_key_ok=0
  if probe_key=$("$live_dir/charliebot" release-helper credential-key "$CHARLIEBOT_HOME/credentials.yaml" \
    "$probe_credential" 2>/dev/null) && [[ -n $probe_key ]]; then
    probe_key_ok=1
  fi
  unset probe_key
  (( probe_key_ok == 1 )) \
    || refuse "the round profile home has no api_key for the probe credential $probe_credential:" \
      "$CHARLIEBOT_HOME/credentials.yaml"
fi

require_available_memory

# The output locations the side writes. They are made here, before the lock, so no side waits for the lock and then
# fails on a missing directory. The TMPDIR is short, as the socket-path limit requires.
mkdir -p -- "$run_dir" || outside_round_fail "cannot make the side's run directory $run_dir"
# The trial reads the probe answer during its preflight, after the setup and the lock. The copy keeps that read on this
# run's own file, so a launch directory that a round sweeps after the entry starts cannot remove the answer under it.
cp -- "$probe_answer" "$run_dir/probe-answer.json" \
  || outside_round_fail "cannot copy the probe answer $probe_answer into $run_dir"
tmpdir=$(mktemp -d "$scratch_root/improve-outside.XXXXXXXX") \
  || outside_round_fail "cannot make the side's TMPDIR under $scratch_root"
side_env_tmpdir "$tmpdir"
case $side in
  screenshot)
    mkdir -p -- "$evidence_dir" || outside_round_fail "cannot make the evidence directory $evidence_dir"
    ;;
esac

case $side in
  screenshot)
    export SHOT_VIEW=$view
    side_command=(bash "$live_kit_dir/dev/improve/shoot-side.sh" "$label" "$evidence_dir")
    ;;
  first-screen)
    side_command=(bash "$live_kit_dir/dev/improve/first-screen-side.sh" "$sender" "$view")
    ;;
  page-load)
    side_command=(bash "$live_kit_dir/dev/improve/page-load/perf-side.sh" "$label")
    ;;
  click)
    side_command=("${driver[@]}")
    ;;
esac

# The scope runs as a child, not in place of this shell, so the entry can read the scope's result after it ends. A
# signal to the entry goes on to the child, which systemd-run has replaced with the in-scope form and then with
# trial-side.sh. The subshell restores SIGINT, which a background job would otherwise ignore.
scope_unit="side-outside-round-$run_id.scope"
stop_signal=
scope_pid=
forward_signal() {
  stop_signal=$1
  # A child that has already ended needs no signal.
  [[ -z $scope_pid ]] || kill -s "$1" -- "$scope_pid" 2>/dev/null
}
trap 'forward_signal TERM' TERM
trap 'forward_signal INT' INT
trap 'forward_signal HUP' HUP
(
  trap - INT
  exec systemd-run --user --scope --quiet --expand-environment=no --unit="$scope_unit" \
    -p "MemoryMax=$SIDE_MEMORY_MAX" -p MemorySwapMax=0 -p OOMPolicy=stop -- \
    bash "$SCRIPT_DIR/${BASH_SOURCE[0]##*/}" --in-scope "$side" \
    "$origin" "$tree_commit" "$run_dir" "$live_kit_dir" "$seed_home" "${side_command[@]}"
) <&0 &
scope_pid=$!
# A trapped signal ends a wait early, so the wait repeats until the child is gone. Bash keeps the status of an ended
# child, so the last wait reads it.
while kill -0 "$scope_pid" 2>/dev/null; do
  wait "$scope_pid"
done
wait "$scope_pid"
status=$?

# A stopped entry skips the read: its processes can still be ending, and the read would wait for them.
if [[ -z $stop_signal && $(round_memory_scope_result "$scope_unit") == oom-kill ]]; then
  printf '%s: the scope %s ended with result oom-kill under MemoryMax=%s; the side exited %s\n' \
    "${0##*/}" "$scope_unit" "$SIDE_MEMORY_MAX" "$status" >&2
  # The result is read, so the failed unit can go.
  systemctl --user reset-failed "$scope_unit"
  (( status != 0 )) || status=1
fi
exit "$status"
