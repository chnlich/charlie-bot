#!/usr/bin/env bash
# shellcheck disable=SC1091,SC2154,SC2034
# Run one improve round on the remote host.
#
#   remote-runner.sh <launch id> <direction> <CLI commit> <member kind> <member version> <review kind> <review version>
#   remote-runner.sh --in-scope <launch id> <direction> <member kind>
#   remote-runner.sh --prepare <launch id>     (the member's and the review's logins on standard input)
#   remote-runner.sh --member-cli <member kind> <member version>     (a probe: install and report, no round)
#   remote-runner.sh --round-state <launch id>                      (the launch's round: running, done <status>, lost)
#   remote-runner.sh --round-output <launch id> <offset>            (the round's output from a byte offset)
#   remote-runner.sh --round-release <launch id>                    (remove the round's record)
#
# The member kind is `claude` or `codex`: the agent the round runs. The member version is the version of that CLI that
# the server host runs; the runner installs exactly that version from the vendor and runs it, and no other CLI. The
# review kind and version name the CLI of the review backend, which the launcher read on its host the same way.
#
# dev/improve/remote-launch.sh sends this file, with the round's arguments and inputs, into
# ~/improve/launch/<launch id>/ and runs the remaining forms over ssh. `--prepare` reads the round's
# records from its standard input and stores both logins in the launch's member-credential file (mode 600), which
# only this launch reads. The first form checks the round's dependencies, prepares the round's environment, then
# starts the round's scope through systemd-run; the scope runs the `--in-scope` form, which empties the session
# TMPDIR of what earlier rounds left in it, makes the round's TMPDIR there, checks the browser in that directory, runs
# the member's agent under the Landlock boundary that limits its writes and signals, and records the scope's memory
# facts (round-memory.sh). An OOM kill in the scope makes the wrapper's record name the candidate command of the kill.
# Preflight scratch stays in this launch's directory. The review's login is written into
# the launch's review directory once the round has its scope, and the review's `charliebot backend run` reads it from
# there; the launcher replaces a subscription review's login when its token is renewed (review-login.sh). No round
# environment holds either login. The probe answer that the launcher shipped is the file
# CHARLIEBOT_TRIAL_PROBE_ANSWER names in the round's environment: a serve trial reads the probe member from it, since
# this host runs no server.
#
# The kit is the dev/ tree of the commit that the round's charliebot is built from. The runner archives that tree into
# the commit's tool directory, and the round reads and runs the kit from there, so a kit change reaches rounds at the
# release switch like the binary does. The launch names the revision its kit files came from, and the start refuses a
# launch whose kit revision differs from the commit: a round runs one revision throughout.
#
# The skills are the skills/ tree of that same commit, archived beside the kit as IMPROVE_SKILLS_DIR, so the rule text a
# round reads matches its kit. The launch names the skills revision, and the start refuses a launch whose skills
# revision differs from the commit, as it does for the kit. The agent's stream-json is also written to the launch's
# round-events.ndjson, which github-post.sh pr-merge reads for skill reads. The round's start stamp, IMPROVE_ROUND_START,
# names its evidence directory, and the runner keeps there the round's facts that a merge outside the round reads: the
# in-flight list, the event log at the round's end, the kit revision, the round's repository and, when the launch sent
# one, the live sessions record (keep_round_facts). A codex round's discovery lists skills from the same directory only:
# codex-skill-roots.sh links its codex home to it and turns off the host's skill roots, and the round's start refuses a
# round whose codex would still list another skill path.
#
# Exit codes: the agent's exit code; 1 a local failure, such as a missing input file or a refused
# scope, or a round whose review still runs after its agent exited, in the scope or the round cgroup (stderr names the
# review); 4 the direction's clone is missing, is not this protocol's clone, or its uncommitted work cannot be stashed
# before its checkout of origin/main; 5 the previous round of this direction still runs; 7 a round
# dependency is missing (a login, the review's login, the round's home, the write boundary, the browser or a member
# or review CLI), the kit, the skills and the charliebot name different revisions, or a codex round's discovery would
# list a skill outside the round's skills directory, and stderr names it. A member or review CLI exits 7 when the
# vendor install or the installed `--version` check fails, and stderr names the local version and the version the host
# runs. Nothing starts on 4, 5 and 7.
#
# The round ends with its final report, not with its agent's turn: a turn that ends while report.md is missing from the
# round's evidence directory resumes the same agent session, up to three times (round-agent.sh). A round that still
# has no report exits 1, and stderr names the missing report. The round's record, round-continuations.txt, is in that
# directory.
#
# The round's scratch directories are /tmp/improve-<direction> and /tmp/improve-<direction>-tmp. IMPROVE_SCRATCH_ROOT
# names the directory that holds them in place of /tmp. The launcher passes it to the main run only when its own
# environment sets it, which a test world does; the write boundary allows only /tmp, so no production round sets it.
#
# The round reads its direction from this invocation, so the scope name, the boundary and TMPDIR
# name one direction only. Two rounds of one direction never run together: the scope name refuses
# the second one. A killed round leaves its scope in the failed state, so the runner clears a
# failed scope of the same name before the start. The round ends the scope it started: every
# process the round left in it stops, and the runner names them, so a finished round leaves no
# loaded unit behind. A scope a finished round left loaded is stale: a process that outlived the
# round, a test run's child for instance, keeps the unit active. The start reads the scope's own
# processes: a live round's leader in that list refuses the round with exit 5, and anything else
# there is a leftover, so the runner stops the scope, every process in the cgroup included.
#
# The clone sync and check run before the CLI build, so a refused clone starts no build. The runner deletes
# its launch directory when it exits; the round's evidence is a separate directory, which the
# launcher copies back after this script has ended.
#
# The round's record is ~/improve/results/<launch id>/: the runner's standard output and standard error and the exit
# status, written last. The record belongs to the launch, not to the connection that carries it, so a launcher whose
# connection drops reads the round's status and remaining output from it. The `--round-*` forms read the record:
# `--round-state` prints `running` while the runner runs, `done <status>` once the record holds a status, and `lost` when
# the runner ended without one; `--round-output` prints the output after an offset; `--round-release` removes the record
# once the launcher has read it. A record that no launcher released is removed a day after its status. The launcher sends
# this file on standard input to each `--round-*` call, so the calls need no copy of the runner on the host.
#
# The round's cgroup, where its guarded shell commands run (round-cgroup.sh). Before the write boundary starts, the
# wrapper makes charliebot-round-<launch id> under this user's delegated cgroup base, user@<uid>.service, and exports
# its path as CHARLIEBOT_SESSION_CGROUP; every boundary start names it with --round-cgroup. The boundary adds that
# directory and nothing wider to its writes; each guarded command makes its call cgroup inside it. A move into a call
# cgroup needs write access to cgroup.procs of the common ancestor of the caller's cgroup and the call cgroup. The
# round's scope, improve-<direction>.scope, sits under user@<uid>.service/app.slice, so that ancestor is
# user@<uid>.service, whose cgroup.procs systemd delegates to the user. A process of an ssh session sits outside that
# subtree and cannot make the move. The wrapper removes the directory on every exit it traps, after its scope ends: it
# sends SIGTERM to the processes under it and waits for them to end, so a trial runs its cleanup; it ends what stays
# with cgroup.kill, stops the serve units of the trials it held and removes the call cgroups. A launch that started its
# scope then empties the session TMPDIR, unless a process or serve unit of the round stays (round-tmpdir.sh). Each
# process, serve unit and entry that the cleanup ends or fails to remove is named in round-cleanup.txt, which the
# round's evidence keeps. SIGKILL runs no trap, so it leaves the directory and the TMPDIR; the guard units still end
# each call at its deadline.
set -euo pipefail

readonly STDERR_PREFIX='improve runner:'
readonly UNIT_MEMORY_MAX='19G'
readonly BUILD_JOBS='4'

fail() {
  local code=$1
  shift
  printf '%s %s\n' "$STDERR_PREFIX" "$*" >&2
  exit "$code"
}

usage() {
  printf 'usage: %s <launch id> <direction> <CLI commit> <member kind> <member version> <review kind> <review version>\n' \
    "${BASH_SOURCE[0]}" >&2
  printf '       %s --in-scope <launch id> <direction> <member kind>\n' "${BASH_SOURCE[0]}" >&2
  printf '       %s --prepare <launch id>\n' "${BASH_SOURCE[0]}" >&2
  printf '       %s --member-cli <member kind> <member version>\n' "${BASH_SOURCE[0]}" >&2
  printf '       %s --round-state <launch id>\n' "${BASH_SOURCE[0]}" >&2
  printf '       %s --round-output <launch id> <offset>\n' "${BASH_SOURCE[0]}" >&2
  printf '       %s --round-release <launch id>\n' "${BASH_SOURCE[0]}" >&2
  exit 1
}

mode=run
commit=
kind=
member_version=
review_kind=
review_version=
offset=
case ${1:-} in
  --in-scope)
    [[ $# -eq 4 ]] || usage
    mode=in_scope
    launch_id=$2
    direction=$3
    kind=$4
    ;;
  --prepare)
    [[ $# -eq 2 ]] || usage
    mode=prepare
    launch_id=$2
    direction=
    ;;
  --member-cli)
    [[ $# -eq 3 ]] || usage
    mode=member_cli
    launch_id=
    direction=
    kind=$2
    member_version=$3
    ;;
  --round-state)
    [[ $# -eq 2 ]] || usage
    mode=round_state
    launch_id=$2
    direction=
    ;;
  --round-release)
    [[ $# -eq 2 ]] || usage
    mode=round_release
    launch_id=$2
    direction=
    ;;
  --round-output)
    [[ $# -eq 3 ]] || usage
    mode=round_output
    launch_id=$2
    direction=
    offset=$3
    ;;
  '')
    usage
    ;;
  *)
    [[ $# -eq 7 ]] || usage
    launch_id=$1
    direction=$2
    commit=$3
    kind=$4
    member_version=$5
    review_kind=$6
    review_version=$7
    ;;
esac
if [[ $mode != member_cli ]]; then
  # The id starts with an alphanumeric, so no id is `.` or `..`: a record or launch directory named by one would be
  # the improve root itself.
  [[ $launch_id =~ ^[0-9A-Za-z][0-9A-Za-z._-]*$ ]] || fail 1 "not a launch id: $launch_id"
fi
if [[ $mode == round_output ]]; then
  [[ $offset =~ ^[0-9]+$ ]] || fail 1 "not a byte offset: $offset"
fi
if [[ $mode == run || $mode == in_scope ]]; then
  [[ $direction =~ ^[a-z][a-z0-9_]*$ ]] || fail 1 "not an improve direction: $direction"
fi

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd); readonly SCRIPT_DIR
readonly HOME_DIR=${HOME:-}
[[ $HOME_DIR == /* ]] || fail 1 'HOME must be an absolute path'
readonly LAUNCH_DIR="$HOME_DIR/improve/launch/$launch_id"
readonly RESULTS_ROOT="$HOME_DIR/improve/results"
readonly RESULT_DIR="$RESULTS_ROOT/$launch_id"
# The round's event log: the stream-json its agent writes, which the scope keeps beside the launch's other files.
readonly ROUND_EVENTS="$LAUNCH_DIR/round-events.ndjson"
if [[ $mode == run || $mode == in_scope ]]; then
  member_kinds_file="$LAUNCH_DIR/member_kinds.txt"
  [[ -r $member_kinds_file ]] || fail 1 "the member kind list is missing or unreadable: $member_kinds_file"
  grep -q '[^[:space:]]' "$member_kinds_file" || fail 1 "the member kind list is empty: $member_kinds_file"
  grep -Fxq -- "$kind" "$member_kinds_file" || fail 1 "not a member kind: $kind"
fi
if [[ $mode == run ]]; then
  grep -Fxq -- "$review_kind" "$member_kinds_file" || fail 1 "not a review CLI kind: $review_kind"
fi
# The host's step stamps go into the launch's steps log (launch-steps.sh): the run's chain starts at its receipt.
[[ $LAUNCH_DIR == "$HOME_DIR"/improve/launch/* ]] || fail 1 "the launch directory is not under the improve root: $LAUNCH_DIR"
if [[ $mode == run || $mode == in_scope ]]; then
  [[ -d $LAUNCH_DIR ]] || fail 1 "the launch directory is missing: $LAUNCH_DIR"
  [[ -r $LAUNCH_DIR/launch-steps.sh ]] || fail 1 "the step stamp module is missing: $LAUNCH_DIR/launch-steps.sh"
  source "$LAUNCH_DIR/launch-steps.sh"
fi
if [[ $mode == run ]]; then
  launch_stamp_receive "$LAUNCH_DIR/launch-steps.log"
fi
# The side environment's one owner, dev/improve/side-env.sh, which the launcher ships beside this file. It owns the
# round home, the runner root and the side environment, and a kit entry that runs a side outside a round sources the
# same file.
# The round-state, round-output and round-release forms read this file from standard input on a host that needs no side
# value, so they source nothing and define no round path.
case $mode in
  round_state | round_output | round_release) ;;
  *)
    [[ -r $SCRIPT_DIR/side-env.sh ]] || fail 1 "the side environment module is missing: $SCRIPT_DIR/side-env.sh"
    source "$SCRIPT_DIR/side-env.sh" || fail 1 "cannot read the side environment module: $SCRIPT_DIR/side-env.sh"
    ROUND_HOME=$(side_env_round_home "$HOME_DIR"); readonly ROUND_HOME
    RUNNER_ROOT=$(side_env_runner_root "$HOME_DIR"); readonly RUNNER_ROOT
    ;;
esac
# The login records of this launch: the member's record and the review's record that `--prepare` wrote, each `NAME=value`
# with a NUL after it.
readonly MEMBER_CREDENTIAL="$LAUNCH_DIR/member-credential"
if [[ $mode == run || $mode == in_scope ]]; then
  readonly ROUND_ROOT="$HOME_DIR/improve/$direction"
  # The directory that holds the round's two scratch directories, from the side environment's one owner. Production
  # leaves IMPROVE_SCRATCH_ROOT unset, so they sit in /tmp, where the write boundary allows them. A test world names a
  # directory of its own, so no two worlds share a scratch path. An explicit value that is not an absolute path to a
  # writable directory stops the run.
  side_env_resolve_scratch_root || fail 1 "$side_env_error"
  readonly SCRATCH_ROOT=$side_env_scratch_root
  readonly ROUND_TMP="$SCRATCH_ROOT/improve-$direction"
  readonly ROUND_TMPDIR="$SCRATCH_ROOT/improve-$direction-tmp"
  if [[ $mode == run ]]; then
    TMPDIR=$(mktemp -d -- "$LAUNCH_DIR/preflight-tmp.XXXXXXXX") \
      || fail 1 "cannot make preflight TMPDIR under the launch directory: $LAUNCH_DIR"
    export TMPDIR
  fi
  # The CODEX_HOME of a codex round. It sits under ROUND_TMP, which the write boundary already allows; only its
  # auth.json lives for one round.
  readonly CODEX_HOME_TARGET="$ROUND_TMP/codex-home"
  # The CODEX_HOME of a codex review, beside the member's: the review's login sits there for its one run.
  readonly REVIEW_CODEX_HOME="$ROUND_TMP/review-codex-home"
fi

# The variables the launcher forwarded. The launcher writes only these names, and a name outside
# the list stops the round: an unlisted name would reach the agent from an input nobody reviewed.
read_launch_env() {
  local record name value
  while IFS= read -r -d '' record; do
    name=${record%%=*}
    value=${record#*=}
    case $name in
      ANTHROPIC_* | CLAUDE_* | BASH_DEFAULT_TIMEOUT_MS | BASH_MAX_TIMEOUT_MS | CHARLIEBOT_SESSION_ID | ENABLE_TRIAL_TALK)
        export "$name=$value"
        ;;
      *) fail 1 "the launch sent an unexpected variable name: $name" ;;
    esac
  done <"$LAUNCH_DIR/env"
}

# Read the round's records from standard input and store them in this launch's member-credential file, which no other
# launch reads. The member's record is a login or a gateway token; the review's record is the review backend's login.
# Each record is selected by its name, and the records arrive on standard input so no key or token reaches a command
# line. Neither record joins the round environment.
prepare_credentials() {
  local record name member_record='' review_record=''
  umask 077
  : >"$MEMBER_CREDENTIAL"
  while IFS= read -r -d '' record; do
    name=${record%%=*}
    case $name in
      CLAUDE_CODE_OAUTH_TOKEN | ANTHROPIC_AUTH_TOKEN | IMPROVE_CODEX_AUTH)
        [[ -z $member_record ]] || fail 1 'the launch sent more than one member record'
        member_record=$name
        ;;
      REVIEW_ANTHROPIC_AUTH_TOKEN | REVIEW_CLAUDE_CODE_OAUTH_TOKEN | REVIEW_CODEX_AUTH)
        [[ -z $review_record ]] || fail 1 'the launch sent more than one review record'
        review_record=$name
        ;;
      *) fail 1 "the launch sent an unexpected variable name: $name" ;;
    esac
    printf '%s\0' "$record" >>"$MEMBER_CREDENTIAL"
  done
  [[ -n $member_record ]] || fail 1 'the launch sent no member record'
  [[ -n $review_record ]] || fail 1 'the launch sent no review record'
}

# The value of the first record named `name` in this launch's member-credential file. Nothing is printed and the
# status is 1 when the file holds no such record.
member_record_value() {
  local wanted=$1 record name
  [[ -f $MEMBER_CREDENTIAL ]] || return 1
  while IFS= read -r -d '' record; do
    name=${record%%=*}
    if [[ $name == "$wanted" ]]; then
      printf '%s' "${record#*=}"
      return 0
    fi
  done <"$MEMBER_CREDENTIAL"
  return 1
}

# Copy the leak pattern file the launcher sent into the round's home. github-post.sh reads it from
# $CHARLIEBOT_HOME, so the round checks its GitHub text against this launch's version.
install_pattern_file() {
  cp -- "$LAUNCH_DIR/skills_leak_patterns.local.txt" "$ROUND_HOME/skills_leak_patterns.local.txt"
  chmod 600 "$ROUND_HOME/skills_leak_patterns.local.txt"
}

# Move the incident record the launcher sent into the round's home, read-only, so the launch directory keeps no second
# copy. The rename replaces an earlier round's read-only file. A launch that sent none removes that file.
install_lessons_file() {
  local sent="$LAUNCH_DIR/LESSONS.md" installed="$ROUND_HOME/LESSONS.md"
  if [[ -e $sent ]]; then
    chmod 400 -- "$sent"
    mv -f -- "$sent" "$installed"
  else
    rm -f -- "$installed"
  fi
}

map_path() {
  local arg=$1
  local host_path copy
  while IFS=$'\t' read -r host_path copy; do
    if [[ $arg == "$host_path" ]]; then
      printf '%s' "$LAUNCH_DIR/$copy"
      return
    fi
  done <"$LAUNCH_DIR/paths"
  printf '%s' "$arg"
}

# Replace each host path with its copy in the launch directory, as the `paths` file pairs them,
# and drop the `--mcp-config` pair. That pair names this host's localhost port: a reverse tunnel
# would expose the server to every account on this host, so a round runs without the web search
# tool and keeps its WebFetch tool.
rewrite_command() {
  local -a original=()
  local -a rewritten=()
  local index=0
  local count arg
  mapfile -d '' -t original <"$LAUNCH_DIR/args"
  count=${#original[@]}
  while (( index < count )); do
    arg=${original[index]}
    if [[ $arg == --mcp-config ]]; then
      index=$((index + 2))
      continue
    fi
    rewritten+=("$(map_path "$arg")")
    index=$((index + 1))
  done
  REWRITTEN=("${rewritten[@]}")
}

# The other directions' clones are standalone repositories, so the host list cannot see their worktrees. The
# sourced in-flight rule supplies the same claimant and path functions, and each clone enters it as a checkout
# whose state the task store cannot name: the scanned direction's own round decides it. A clone holds one
# checkout, so its claim is the work of the branch that checkout carries — the paths that the checked-out branch's
# unmerged commits change, and the clone's dirty paths, while that round runs or a process runs in the clone, each
# printed in the list's form against the main ref this scan writes into the clone. A branch the checkout does not
# carry claims no path, and its open pull request, when one exists and the in-flight rule counts it, is already on
# the launcher's list.
#
# The scan reads origin once per round start, in read_round_origin: origin's heads, origin/main and the branches the
# clones carry, all into the round's own clone. Every other clone takes origin/main from that clone by a local fetch, and
# compares its branch with the snapshot by a local fetch too. No other clone's origin is contacted, so a clone's origin
# cannot fail the round. A failed origin read or local transfer stops the round.
other_inflight_files() {
  source "$LAUNCH_DIR/inflight-files.sh"
  local clone other merge_base main_ref source_clone origin_url current_branch
  local -a clones=()
  # A clone's local-only commit is in the clone alone, so its objects go to the launch's local-only directory here.
  INFLIGHT_LOCAL_ONLY_DIR="$LAUNCH_DIR/local-only"
  mkdir -p -- "$INFLIGHT_LOCAL_ONLY_DIR"
  USE_ROUND_ORIGIN_SNAPSHOT=1
  main_ref="refs/improve/inflight/$direction"
  # The round's own clone holds the snapshot and is the source of every transfer. The caller has checked its identity
  # before this scan writes into it.
  source_clone="$ROUND_ROOT/charlie-bot"
  origin_url=$(git -C "$source_clone" remote get-url origin) \
    || fail 1 "cannot read the origin of $source_clone: git exited $?"
  mapfile -t clones < <(other_direction_clones "$HOME_DIR" "$direction" "$RUNNER_ROOT/charlie-bot")
  # The one origin read of the round, before any clone is compared: the snapshot holds the branch of each clone.
  read_round_origin "$source_clone" "$origin_url" "refs/improve/round-origin/$launch_id" "${clones[@]}"
  for clone in "${clones[@]}"; do
    other=$(basename -- "$(dirname -- "$clone")")
    if ! current_branch=$(git -C "$clone" symbolic-ref --quiet --short HEAD); then
      current_branch=detached
    fi
    if round_is_live "$other"; then
      mark_worktree_state "$clone" open
    else
      mark_worktree_state "$clone" closed
    fi
    git -C "$clone" fetch --quiet --no-tags --no-write-fetch-head "$source_clone" \
      +"$round_origin_prefix/main:$main_ref" \
      || fail 1 "cannot fetch origin/main in $clone from $source_clone: git exited $?"
    if [[ $current_branch != detached ]]; then
      if merge_base=$(git -C "$clone" merge-base "$main_ref" "$current_branch" 2>/dev/null); then
        if worktree_has_live_claimant "$clone" "$current_branch"; then
          read_main_patch_ids "$clone" "$merge_base" "$main_ref"
          list_committed_paths "$clone" "$merge_base" "$current_branch"
        fi
      else
        printf 'improve runner: skip branch %s in %s: no merge base with origin/main\n' \
          "$current_branch" "$clone" >&2
      fi
    fi
    if git -C "$clone" merge-base "$main_ref" HEAD >/dev/null 2>&1; then
      if worktree_has_live_claimant "$clone" "$current_branch"; then
        list_dirty_paths "$clone" "$current_branch"
      fi
    else
      printf 'improve runner: skip worktree %s: no merge base with origin/main\n' "$clone" >&2
    fi
  done
  drop_round_origin
}

# Whether a live round of one direction, started by another launch, runs anywhere on the host. The clone scan calls
# this for the other directions, and the clone sync and the start's login sweep for its own. A process of this launch
# never counts: a subshell that the wrapper forks shows the wrapper's command line until it execs or ends. It also
# counts the wrapper, which runs before its scope starts; the start itself reads the scope's own processes
# (scope_list_holds_round), because only a process inside the scope can hold the unit.
#
# The evidence is the round's own: its leader, the `--in-scope` bash that the systemd-run call
# below starts from the round's launch directory, and that launch directory, which the wrapper
# removes when it exits. The leader's command line names both, so a live round shows the pair and
# a finished round does not; elapsed time and process names cannot tell the two apart, so neither
# decides here. The wrapper counts too: between the scope's start and the leader's first moment it
# is the round's only process, and a second fire of the direction must refuse it, not stop it.
round_is_live() {
  local live_direction=$1
  local proc launch_dir
  local -a arguments=()
  for proc in /proc/[0-9]*/cmdline; do
    [[ $proc != "/proc/$$/cmdline" ]] || continue
    [[ -r $proc ]] || continue
    arguments=()
    while IFS= read -r -d '' argument; do
      arguments+=("$argument")
    done 2>/dev/null <"$proc" || continue
    (( ${#arguments[@]} >= 5 )) || continue
    [[ ${arguments[1]} == "$HOME_DIR"/improve/launch/*/remote-runner.sh ]] || continue
    case ${arguments[2]} in
      # The leader: bash <launch dir>/remote-runner.sh --in-scope <launch id> <direction> <member kind>.
      --in-scope) [[ ${arguments[3]} != "$launch_id" && ${arguments[4]} == "$live_direction" ]] || continue ;;
      # The --prepare form holds no direction and starts no scope.
      --prepare) continue ;;
      # The wrapper: bash <launch dir>/remote-runner.sh <launch id> <direction> <CLI commit> <member kind>.
      *) [[ ${arguments[2]} != "$launch_id" && ${arguments[3]} == "$live_direction" ]] || continue ;;
    esac
    launch_dir=$(dirname -- "${arguments[1]}")
    [[ -d $launch_dir ]] || continue
    return 0
  done
  return 1
}

# The processes of one direction's scope: the pids the unit's cgroup holds, as one space-separated line. Every
# process the scope holds is in that list, and a process outside it cannot hold the unit. Fails when the unit's
# cgroup cannot be read, so the caller decides what an unreadable scope means.
scope_processes() {
  local cgroup procs
  cgroup=$(systemctl --user show --property=ControlGroup --value "improve-$1.scope" 2>/dev/null) || cgroup=
  [[ -n $cgroup && -r /sys/fs/cgroup$cgroup/cgroup.procs ]] || return 1
  procs=$(paste -sd ' ' "/sys/fs/cgroup$cgroup/cgroup.procs") || return 1
  printf '%s' "$procs"
}

# Whether one direction's scope holds a live round: a process in that list runs the round's leader,
# `bash <launch dir>/remote-runner.sh --in-scope <launch id> <direction> <member kind>`. A round runs inside its
# scope from its first moment, so its leader is in the list while the round runs. This is narrower than
# round_is_live, which also counts a wrapper that has not started its scope yet: such a wrapper holds no scope, so
# it is no evidence that one holds a round.
scope_list_holds_round() {
  local live_direction=$1 pid
  local -a arguments=()
  for pid in $2; do
    [[ -r /proc/$pid/cmdline ]] || continue
    arguments=()
    while IFS= read -r -d '' argument; do
      arguments+=("$argument")
    done 2>/dev/null <"/proc/$pid/cmdline" || continue
    (( ${#arguments[@]} >= 5 )) || continue
    [[ ${arguments[1]} == "$HOME_DIR"/improve/launch/*/remote-runner.sh ]] || continue
    [[ ${arguments[2]} == --in-scope ]] || continue
    [[ ${arguments[4]} == "$live_direction" ]] || continue
    return 0
  done
  return 1
}

# Whether a process's command line names this launch id as an argument. The launcher heartbeat holds it from before
# `--prepare` until the wrapper finishes, so a concurrent start cannot sweep this launch's prepared credential.
launch_is_referenced() {
  local launch=$1 proc argument
  local -a arguments=()
  for proc in /proc/[0-9]*/cmdline; do
    [[ -r $proc ]] || continue
    arguments=()
    while IFS= read -r -d '' argument; do
      arguments+=("$argument")
    done 2>/dev/null <"$proc" || continue
    for argument in "${arguments[@]}"; do
      [[ $argument == "$launch" ]] && return 0
    done
  done
  return 1
}

# Remove what an earlier launch left behind when it died: the login records of a launch whose processes are gone, and
# the round's Codex auth.json files when no live round holds the direction. Every file here holds a login, so they do
# not wait for a later start of their own launch. This runs before the round's scope starts, so a live round's files stay.
sweep_launch_files() {
  local member review launch
  for member in "$HOME_DIR"/improve/launch/*/member-credential; do
    [[ -f $member ]] || continue
    launch=$(basename -- "$(dirname -- "$member")")
    if ! launch_is_referenced "$launch"; then
      rm -f -- "$member"
    fi
  done
  for review in "$HOME_DIR"/improve/launch/*/review/login*; do
    [[ -f $review ]] || continue
    launch=$(basename -- "$(dirname -- "$(dirname -- "$review")")")
    if ! launch_is_referenced "$launch"; then
      review_login_remove "$HOME_DIR/improve/launch/$launch"
    fi
  done
  if ! round_is_live "$direction"; then
    rm -f -- "$CODEX_HOME_TARGET/auth.json" "$REVIEW_CODEX_HOME/auth.json"
  fi
}

# The hooks of a round call `charliebot`, and the round's boundary and mock data come from the same
# commit. The three programs build together from the commit this host's runtime clone runs, in a
# checkout the runner owns. Their build inputs are the runner's own too: CARGO_HOME, TMPDIR, and the
# origin that the launcher sent from the runtime clone. No round's write allow-list covers any of
# them, so a round cannot change the code that runs outside its boundary. The kit, the dev/ tree
# of the same commit, is copied beside them by install_commit_bin (commit-bin.sh).
#
# The directions start in a burst after a release, so two rounds can need the same missing commit at
# once. Every write below -- the clone, its fetch and checkout, the cargo build, the target
# directory, the installed tools and their links -- runs under one lock per runner root, whose
# holder's exit releases it. The check for the tools runs again after the wait, so the round whose
# commit the holder already built skips the build.
ensure_cli() {
  local commit=$1
  local bin_dir="$RUNNER_ROOT/bin"
  local checkout="$RUNNER_ROOT/charlie-bot"
  local release_dir="$RUNNER_ROOT/target/release"
  local cli="$bin_dir/charliebot-$commit"
  local sandbox="$bin_dir/improve-sandbox-$commit"
  local mock_home="$bin_dir/mock-home-$commit"
  local commit_bin="$bin_dir/$commit"
  local lock_fd
  mkdir -p -- "$RUNNER_ROOT"
  exec {lock_fd}>>"$RUNNER_ROOT/build.lock"
  flock "$lock_fd" || fail 1 "cannot lock the runner's build state: $RUNNER_ROOT/build.lock"
  mkdir -p -- "$bin_dir" "$RUNNER_ROOT/cargo-home" "$RUNNER_ROOT/tmp"
  if [[ ! -x $cli || ! -x $sandbox || ! -x $mock_home ]]; then
    ensure_runner_checkout "$(cat -- "$LAUNCH_DIR/origin")"
    git_read -C "$checkout" fetch --quiet origin "$commit" || fail 1 "cannot fetch commit $commit into $checkout"
    git -C "$checkout" -c advice.detachedHead=false checkout --quiet --detach "$commit" \
      || fail 1 "cannot check out commit $commit in $checkout"
    ( cd "$checkout/rust" &&
      CARGO_HOME="$RUNNER_ROOT/cargo-home" TMPDIR="$RUNNER_ROOT/tmp" \
      CARGO_BUILD_JOBS=$BUILD_JOBS CARGO_TARGET_DIR="$RUNNER_ROOT/target" \
        nice -n 19 cargo build --locked --release \
          -p charliebot-cli --bin charliebot \
          -p charliebot-improve-sandbox --bin improve-sandbox \
          -p charliebot-mock-home --bin mock-home ) \
      || fail 1 "cannot build the round tools at commit $commit in $checkout"
    install -m 755 -- "$release_dir/charliebot" "$cli"
    install -m 755 -- "$release_dir/improve-sandbox" "$sandbox"
    install -m 755 -- "$release_dir/mock-home" "$mock_home"
  fi
  ln -sfn -- "charliebot-$commit" "$bin_dir/charliebot"
  ln -sfn -- "improve-sandbox-$commit" "$bin_dir/improve-sandbox"
  ln -sfn -- "mock-home-$commit" "$bin_dir/mock-home"
  # The per-commit links pin a round's command lookup while another launch updates the shared links.
  mkdir -p -- "$commit_bin"
  ln -sfn -- "../charliebot-$commit" "$commit_bin/charliebot"
  ln -sfn -- "../improve-sandbox-$commit" "$commit_bin/improve-sandbox"
  ln -sfn -- "../mock-home-$commit" "$commit_bin/mock-home"
  # The round's gh shim and the scanner it runs come from this commit, so a round checks its writes with the code of
  # the CLI it runs. The kit of this commit (commit-bin.sh lists its files) is the
  # code the round reads and runs, and the skills, the skills/ tree of this commit, are the rule text it reads. Each
  # part is copied once per commit, and a part that the bin holds stays as it is: a later round cannot change a copy
  # that a live round runs.
  install_commit_bin "$commit" "$commit_bin" "$(cat -- "$LAUNCH_DIR/origin")"
  prune_commit_entries "$commit"
  flock -u "$lock_fd"
}

# The arguments after the script's path of each live process that runs remote-runner.sh, one line per process, each line
# wrapped in spaces. A round's wrapper holds its commit, member kind and member version for as long as the round runs,
# and a probe holds its member kind and version, so these lines show which installed artifacts a live process uses.
live_runner_arguments() {
  local proc argument
  local -a arguments=()
  for proc in /proc/[0-9]*/cmdline; do
    [[ -r $proc ]] || continue
    arguments=()
    while IFS= read -r -d '' argument; do
      arguments+=("$argument")
    done 2>/dev/null <"$proc" || continue
    (( ${#arguments[@]} >= 2 )) || continue
    [[ ${arguments[1]} == */remote-runner.sh ]] || continue
    printf ' %s \n' "${arguments[*]:2}"
  done
}

# Whether a live process runs remote-runner.sh with every one of the given words among its arguments.
runner_names() {
  local line word all
  while IFS= read -r line; do
    all=1
    for word in "$@"; do
      [[ $line == *" $word "* ]] || all=0
    done
    if (( all )); then
      return 0
    fi
  done < <(live_runner_arguments)
  return 1
}

# The member CLI version line that a binary prints for `--version`, or nothing when no binary exists at that path. A
# binary that exists and fails prints its own error on this runner's stderr, and the caller names the version as none.
installed_member_version() {
  local binary=$1 output
  [[ -x $binary ]] || return 0
  output=$("$binary" --version </dev/null) || return 0
  printf '%s' "${output%%$'\n'*}"
}

# The line that `--version` prints for one member CLI version. claude prints `X.Y.Z (Claude Code)`,
# codex prints `codex-cli X.Y.Z`.
member_version_line() {
  case $1 in
    claude) printf '%s (Claude Code)' "$2" ;;
    codex) printf 'codex-cli %s' "$2" ;;
  esac
}

# Exit 1 unless the file's sha256 digest is the one the vendor publishes for it.
check_sha256() {
  local file=$1 expected=$2 actual
  actual=$(sha256sum -- "$file" | cut -d' ' -f1) || return 1
  if [[ $actual != "$expected" ]]; then
    printf '%s %s has sha256 %s, and the vendor publishes %s\n' "$STDERR_PREFIX" "$file" "$actual" "$expected" >&2
    return 1
  fi
}

# Codex: the whole standalone package of the release `rust-v<version>`, unpacked with its layout. Tool calls start
# bin/codex-code-mode-host and bin/codex-exec-server beside bin/codex, and codex-path/ and codex-resources/ sit beside
# them, so the install copies nothing out of the package. The digest is the one GitHub publishes for the package asset.
install_codex() {
  local version=$1 arch=$2 stage=$3
  local asset="codex-package-$arch-unknown-linux-musl.tar.gz"
  local digest
  local release="https://api.github.com/repos/openai/codex/releases/tags/rust-v$version"
  digest=$(curl -fsSL --connect-timeout 30 --max-time 300 "$release" \
    | jq -r --arg name "$asset" '.assets[] | select(.name == $name) | .digest // empty') || return 1
  if [[ $digest != sha256:* ]]; then
    printf '%s the release rust-v%s publishes no sha256 digest for %s\n' "$STDERR_PREFIX" "$version" "$asset" >&2
    return 1
  fi
  curl -fsSL --connect-timeout 30 --max-time 900 -o "$stage/package.tar.gz" \
    "https://github.com/openai/codex/releases/download/rust-v$version/$asset" || return 1
  check_sha256 "$stage/package.tar.gz" "${digest#sha256:}" || return 1
  tar -xzf "$stage/package.tar.gz" -C "$stage" || return 1
  rm -f -- "$stage/package.tar.gz" || return 1
}

# Claude: the native build that the Claude Code release bucket publishes for the version. The version's manifest names
# each platform's binary and its sha256 digest.
install_claude() {
  local version=$1 arch=$2 stage=$3
  local platform base digest
  case $arch in
    aarch64) platform=linux-arm64 ;;
    x86_64) platform=linux-x64 ;;
    *)
      printf '%s the Claude Code release has no build for %s\n' "$STDERR_PREFIX" "$arch" >&2
      return 1
      ;;
  esac
  base="https://storage.googleapis.com/claude-code-dist-86c565f3-f756-42ad-8dfa-d59b1c096819"
  base="$base/claude-code-releases/$version"
  digest=$(curl -fsSL --connect-timeout 30 --max-time 300 "$base/manifest.json" \
    | jq -r --arg platform "$platform" '.platforms[$platform].checksum // empty') || return 1
  if [[ ! $digest =~ ^[0-9a-f]{64}$ ]]; then
    printf '%s the Claude Code %s manifest publishes no sha256 digest for %s\n' \
      "$STDERR_PREFIX" "$version" "$platform" >&2
    return 1
  fi
  curl -fsSL --connect-timeout 30 --max-time 900 -o "$stage/claude" "$base/$platform/claude" || return 1
  check_sha256 "$stage/claude" "$digest" || return 1
  mkdir -- "$stage/bin" || return 1
  mv -- "$stage/claude" "$stage/bin/claude" || return 1
  chmod 755 -- "$stage/bin/claude" || return 1
}

# Install one member CLI version from the vendor into the stage directory, which then holds bin/<kind>.
install_member_cli() {
  local kind=$1 version=$2 stage=$3 arch
  arch=$(uname -m) || return 1
  case $kind in
    codex) install_codex "$version" "$arch" "$stage" ;;
    claude) install_claude "$version" "$arch" "$stage" ;;
  esac
}

# The member CLI that a round runs: the version of its kind that the server host runs, installed from the vendor into
# $RUNNER_ROOT/members/<kind>-<version>/. The round's PATH puts that bin first, so no other CLI on this host runs. The
# build lock serializes the installs of rounds that start together. The install goes into a stage directory that is
# renamed into place, so an interrupted install never passes for a finished one. A version that cannot be installed, or
# whose installed binary reports another version, exits 7 and names the local version and the version the host runs.
ensure_member_cli() {
  local kind=$1 version=$2
  local members="$RUNNER_ROOT/members"
  local name="$kind-$version"
  local lock_fd stage reported expected
  [[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || fail 7 "the member CLI version is not x.y.z: '$version'"
  mkdir -p -- "$RUNNER_ROOT" || fail 1 "cannot create the runner root: $RUNNER_ROOT"
  exec {lock_fd}>>"$RUNNER_ROOT/build.lock"
  flock "$lock_fd" || fail 1 "cannot lock the runner's build state: $RUNNER_ROOT/build.lock"
  mkdir -p -- "$members" || fail 1 "cannot create the member CLI directory: $members"
  if [[ ! -x $members/$name/bin/$kind ]]; then
    stage=$(mktemp -d "$members/.stage-$name.XXXXXXXX") || fail 1 "cannot make an install directory under $members"
    if ! install_member_cli "$kind" "$version" "$stage"; then
      rm -rf -- "$stage"
      fail 7 "member CLI $kind: local version $version, improve host version none; the vendor install failed"
    fi
    mv -T -- "$stage" "$members/$name" || fail 1 "cannot move the install into $members/$name"
  fi
  expected=$(member_version_line "$kind" "$version")
  reported=$(installed_member_version "$members/$name/bin/$kind")
  [[ $reported == "$expected" ]] || fail 7 \
    "member CLI $kind: local version $version, improve host version ${reported:-none}; the CLI reports another version"
  ln -sfn -- "$name" "$members/.current-$kind" || fail 1 "cannot record $name as the current $kind"
  prune_member_cache
  flock -u "$lock_fd" || fail 1 "cannot unlock the runner's build state: $RUNNER_ROOT/build.lock"
}

# Remove the member CLI directories that no live process names, except the last version of each kind: that one stays
# so the next round of its kind reuses it without a download. The stage directories are removed too, because only a
# lock holder creates them.
prune_member_cache() {
  local members="$RUNNER_ROOT/members" dir name kind
  rm -rf -- "$members"/.stage-*
  for dir in "$members"/*-*; do
    [[ -d $dir ]] || continue
    name=${dir##*/}
    kind=${name%%-*}
    if [[ $(readlink -- "$members/.current-$kind") == "$name" ]]; then
      continue
    fi
    if runner_names "$kind" "${name#*-}"; then
      continue
    fi
    rm -rf -- "$dir"
  done
}

# Remove the round tools of the commits that no live process names, except the commit this round runs. A commit's tools
# rebuild when a round next needs them, so only live rounds and the current commit keep theirs.
prune_commit_entries() {
  local keep=$1 bin_dir="$RUNNER_ROOT/bin" entry name commit
  for entry in "$bin_dir"/*; do
    name=${entry##*/}
    if [[ $name =~ ^(charliebot|improve-sandbox|mock-home)-([0-9a-f]{40})$ ]]; then
      commit=${BASH_REMATCH[2]}
    elif [[ $name =~ ^[0-9a-f]{40}$ ]]; then
      commit=$name
    else
      continue
    fi
    if [[ $commit == "$keep" ]]; then
      continue
    fi
    if runner_names "$commit"; then
      continue
    fi
    rm -rf -- "$entry"
  done
}

# The probe form: install one member CLI version on this host and print the version that the installed CLI reports. It
# reads no launch and starts no round.
member_cli_probe() {
  local binary
  [[ -r $SCRIPT_DIR/member_kinds.txt ]] || fail 1 "the member kind list is missing: $SCRIPT_DIR/member_kinds.txt"
  grep -Fxq -- "$kind" "$SCRIPT_DIR/member_kinds.txt" || fail 7 "not a member kind: $kind"
  ensure_member_cli "$kind" "$member_version"
  binary="$RUNNER_ROOT/members/$kind-$member_version/bin/$kind"
  printf 'improve runner: member CLI %s %s is installed at %s and reports: %s\n' \
    "$kind" "$member_version" "$binary" "$(installed_member_version "$binary")"
}

# mock-home writes manifest.json last and renames its staging directory into place only when the home is complete. The
# shared home is the task-tree shape, whose boot marker lets a serve trial's start skip each session that holds no open
# task, run or worktree, so the start logs no node failure. The home's path is left in side_env_mock_home, which the
# launch exports as IMPROVE_MOCK_HOME.
ensure_mock_home() {
  local commit=$1
  local mock_home_bin="$RUNNER_ROOT/bin/mock-home-$commit"
  local mock_home_root mock_home_dir lock_fd output
  side_env_resolve_mock_home "$HOME_DIR" "$mock_home_bin" || fail 1 "$side_env_error"
  mock_home_dir=$side_env_mock_home
  mock_home_root="$HOME_DIR/improve/mock-home"
  mkdir -p -- "$mock_home_root" || fail 1 "cannot create the shared mock-home directory: $mock_home_root"
  exec {lock_fd}>>"$RUNNER_ROOT/mock-home.lock"
  flock "$lock_fd" || fail 1 "cannot lock the shared mock home: $RUNNER_ROOT/mock-home.lock"

  if [[ -e $mock_home_dir ]]; then
    [[ -d $mock_home_dir ]] || fail 1 "the shared mock home is not a directory: $mock_home_dir"
    [[ -s $mock_home_dir/manifest.json ]] \
      || fail 1 "the shared mock home is incomplete; missing manifest: $mock_home_dir/manifest.json"
    flock -u "$lock_fd" || fail 1 "cannot unlock the shared mock home: $RUNNER_ROOT/mock-home.lock"
    return
  fi

  if ! output=$("$mock_home_bin" generate "$mock_home_dir" --shape serve-task-tree 2>&1); then
    fail 1 "cannot generate the shared mock home $mock_home_dir: ${output:-mock-home generate returned no diagnostic}"
  fi
  [[ -s $mock_home_dir/manifest.json ]] \
    || fail 1 "mock-home generate returned success without a complete manifest: $mock_home_dir/manifest.json"
  printf '%s\n' "$output"
  flock -u "$lock_fd" || fail 1 "cannot unlock the shared mock home: $RUNNER_ROOT/mock-home.lock"
}

# Make this scope's TMPDIR in an empty session TMPDIR. The session TMPDIR outlives the rounds of its direction, and an
# earlier round can leave a file in it by its path, so the round's start empties it, as the round's end does too
# (empty_round_tmpdir in round-tmpdir.sh owns the removal). Only the scope that holds the round's unit runs this, and
# the unit admits one round of the direction, so no live round has an entry in the session TMPDIR. A failed removal
# stops the round and names the entry.
prepare_scope_tmpdir() {
  local tmpdir
  empty_round_tmpdir || fail 1 "the round's session TMPDIR cannot be emptied before the round starts: $ROUND_TMPDIR"
  tmpdir=$(mktemp -d "$ROUND_TMPDIR/scope.XXXXXXXX") || fail 1 "cannot make this scope's TMPDIR under $ROUND_TMPDIR"
  side_env_tmpdir "$tmpdir"
}

# Export the member's own credential under the name its CLI reads. The review's login is not exported: it reaches only the
# review's own process, through the file that write_review_login writes. The member's credential is its record in the
# launch's member-credential file: ANTHROPIC_AUTH_TOKEN for a gateway member, CLAUDE_CODE_OAUTH_TOKEN for a subscription
# claude, and for a codex round IMPROVE_CODEX_AUTH, which becomes the round's auth.json under CODEX_HOME. The values
# enter the round's environment here, with no argument and no other file that carries them.
export_round_credentials() {
  local member_key
  if [[ $kind == codex ]]; then
    prepare_codex_home
    export CODEX_HOME=$CODEX_HOME_TARGET
    return
  fi
  if member_key=$(member_record_value ANTHROPIC_AUTH_TOKEN); then
    export ANTHROPIC_AUTH_TOKEN=$member_key
  else
    CLAUDE_CODE_OAUTH_TOKEN=$(member_record_value CLAUDE_CODE_OAUTH_TOKEN); export CLAUDE_CODE_OAUTH_TOKEN
  fi
}

# Write the review's login where its `charliebot backend run --launch <launch>/review` reads it. `review/login` holds the
# one NAME=VALUE line that the review's process environment gets, mode 600. A gateway review's key goes into the round's
# credentials file under the credential that review/option.json names, because the gateway backend reads its key from
# that file; its login then stays empty. Runs in the scope, before the agent starts, so the scope's own launch owns the
# files it writes.
write_review_login() {
  local login="$LAUNCH_DIR/review/login" value credential staged
  umask 077
  if value=$(member_record_value REVIEW_ANTHROPIC_AUTH_TOKEN); then
    credential=$(jq -er '.option.credential' "$LAUNCH_DIR/review/option.json") \
      || fail 1 "the review backend names no credential: $LAUNCH_DIR/review/option.json"
    staged=$(mktemp -- "$ROUND_HOME/credentials.yaml.XXXXXXXX") \
      || fail 1 'cannot make the credentials file in the round home'
    printf '%s:\n  api_key: %s\n' "$credential" "$value" >"$staged"
    mv -f -- "$staged" "$ROUND_HOME/credentials.yaml"
    : >"$login"
  elif value=$(member_record_value REVIEW_CLAUDE_CODE_OAUTH_TOKEN); then
    printf 'CLAUDE_CODE_OAUTH_TOKEN=%s\n' "$value" >"$login"
  elif value=$(member_record_value REVIEW_CODEX_AUTH); then
    write_codex_home "$REVIEW_CODEX_HOME" "$value"
    prepare_codex_skill_roots "$REVIEW_CODEX_HOME"
    printf 'CODEX_HOME=%s\n' "$REVIEW_CODEX_HOME" >"$login"
  else
    fail 7 "the launch holds no review login: $MEMBER_CREDENTIAL"
  fi
  chmod 600 -- "$login"
}

# A directory the round writes under: a real directory that this runner's user owns. A symbolic link or another
# owner's directory stops the round before it writes a login.
check_runner_directory() {
  local path=$1
  [[ ! -L $path ]] || fail 1 "$path is a symbolic link, so the round does not write its Codex login under it"
  [[ -d $path ]] || fail 1 "$path is not a directory"
  [[ $(stat -c %u -- "$path") == "$(id -u)" ]] || fail 1 "$path is not owned by the runner's user"
}

# Validate an existing Codex path before a start sweep can remove auth.json through it. A missing path is made by the
# runner after this check; a dangling symbolic link still fails the -L check.
check_existing_runner_directory() {
  local path=$1
  [[ ! -L $path ]] || fail 1 "$path is a symbolic link, so the round does not write its Codex login under it"
  if [[ -e $path ]]; then
    check_runner_directory "$path"
  fi
}

# A CODEX_HOME directory that this runner's user makes under the round's TMP, holding the Codex login as its auth.json,
# mode 600. The directory stays after the round; the auth.json goes when the round ends. The first argument is the
# directory and the second the auth.json text.
write_codex_home() {
  local home=$1 auth=$2
  check_runner_directory "$ROUND_TMP"
  if [[ -e $home ]]; then
    check_runner_directory "$home"
  else
    ( umask 077 && mkdir -- "$home" ) || fail 1 "cannot create the Codex home: $home"
    check_runner_directory "$home"
  fi
  # noclobber makes the write create the file: it refuses an existing file or link, so the file is the new one.
  rm -f -- "$home/auth.json"
  ( umask 077 && set -C && printf '%s\n' "$auth" >"$home/auth.json" ) \
    || fail 1 "cannot write the round's Codex login: $home/auth.json"
  chmod 600 "$home/auth.json"
}

# The round's own Codex home: the member's Codex login record, written for a codex member's round.
prepare_codex_home() {
  local auth
  auth=$(member_record_value IMPROVE_CODEX_AUTH) || fail 1 "the launch holds no Codex login: $MEMBER_CREDENTIAL"
  write_codex_home "$CODEX_HOME_TARGET" "$auth"
  prepare_codex_skill_roots "$CODEX_HOME_TARGET"
}

# Whether this launch's wrapper runs: its run form, or its in-scope form that the wrapper's systemd-run starts. The check
# reads the command lines, so the state query that names the launch id is not the wrapper.
launch_wrapper_runs() {
  local proc argument
  local -a arguments=()
  for proc in /proc/[0-9]*/cmdline; do
    [[ -r $proc ]] || continue
    arguments=()
    while IFS= read -r -d '' argument; do
      arguments+=("$argument")
    done 2>/dev/null <"$proc" || continue
    (( ${#arguments[@]} >= 3 )) || continue
    [[ ${arguments[1]} == "$LAUNCH_DIR/remote-runner.sh" ]] || continue
    if [[ ${arguments[2]} == "$launch_id" ]]; then
      return 0
    fi
    if [[ ${arguments[2]} == --in-scope && ${arguments[3]-} == "$launch_id" ]]; then
      return 0
    fi
  done
  return 1
}

# The round's state, as the launcher's reattach reads it: `running` while the wrapper runs, `done <status>` once the record
# holds the status, and `lost` when the wrapper has ended with no status. The wrapper is checked first: it writes its status
# before it ends, so a wrapper that has ended already has its status in place.
print_round_state() {
  if launch_wrapper_runs; then
    printf 'running\n'
  elif [[ -s $RESULT_DIR/status ]]; then
    printf 'done %s\n' "$(<"$RESULT_DIR/status")"
  else
    printf 'lost\n'
  fi
}

# The round's output from the byte offset that the launcher names, to the end of the record's output.
print_round_output() {
  [[ -f $RESULT_DIR/output ]] || fail 1 "the round's record holds no output: $RESULT_DIR/output"
  tail -c "+$(( offset + 1 ))" -- "$RESULT_DIR/output"
}

# Remove this launch's record once the launcher has read the round's result. Only a record under the results root goes.
release_round_record() {
  [[ $RESULT_DIR == "$RESULTS_ROOT"/?* ]] || fail 1 "the round's record is not under the results root: $RESULT_DIR"
  rm -rf -- "$RESULT_DIR"
}

# Remove the records of rounds whose status is a day old. A launcher releases its record once it has read the result, so
# this sweep takes the records that no launcher read.
sweep_round_records() {
  local status
  while IFS= read -r -d '' status; do
    rm -rf -- "${status%/status}"
  done < <(find "$RESULTS_ROOT" -mindepth 2 -maxdepth 2 -name status -mtime +1 -print0)
}

# Open this launch's record and send the wrapper's standard output and standard error through it. Each tee writes the
# record and then the connection. A tee keeps writing the record after the connection closes its end, so a dropped
# connection neither stops the wrapper nor reaches the round.
open_round_record() {
  ( umask 077 && mkdir -p -- "$RESULTS_ROOT" ) || fail 1 "cannot create the round records directory: $RESULTS_ROOT"
  sweep_round_records
  ( umask 077 && mkdir -- "$RESULT_DIR" ) || fail 1 "cannot make the round's record: $RESULT_DIR"
  exec > >(tee --output-error=warn-nopipe -a -- "$RESULT_DIR/output")
  record_out_tee=$!
  exec 2> >(tee --output-error=warn-nopipe -a -- "$RESULT_DIR/stderr" >&2)
  record_err_tee=$!
}

# Close this launch's record: the wrapper's streams end, the tees write what they hold, and the exit status lands last, so
# a reader that finds the status finds the whole output. A tee that failed leaves no status, which reads as `lost`.
finish_round_record() {  # <exit status>
  local status=$1 out_status=0 err_status=0
  [[ -n ${record_out_tee-} ]] || return 0
  exec >&- 2>&-
  wait "$record_out_tee" || out_status=$?
  wait "$record_err_tee" || err_status=$?
  (( out_status == 0 && err_status == 0 )) || return 0
  printf '%s\n' "$status" >"$RESULT_DIR/status.partial"
  mv -f -- "$RESULT_DIR/status.partial" "$RESULT_DIR/status"
}

# round_evidence_dir: the round's evidence directory, which its start stamp names. The launch sets the stamp before
# its scope starts, so the scope and the launch's end name the same directory.
round_evidence_dir() {
  printf '%s\n' "$ROUND_ROOT/evidence/$IMPROVE_ROUND_START"
}

run_in_scope() {
  # Every process of the round runs at oom_score_adj 500, so a host-wide OOM kill ends the round before the
  # account's service managers, which sit at 100. The scope's leader raises its own value here and every process the
  # round starts inherits it, the serve-trial scopes included; the heartbeat watch and this launch's wrapper keep
  # theirs. A raise that fails keeps the round from starting. A round's write boundary refuses the write under /proc,
  # so the tests that a round runs put a stub choom on PATH.
  choom --adjust 500 --pid "$$" >/dev/null || fail 1 "cannot raise the round's oom_score_adj to 500"
  # The scope's memory facts are recorded whatever ends this form. An OOM kill in the scope makes systemd stop the
  # scope, which sends this form SIGTERM: the form exits 143 through its trap, and the exit trap reads the scope while
  # it still exists.
  trap 'round_memory_record "$launch_id" "$LAUNCH_DIR/scope-memory" "$ROUND_ROOT/memory-peaks.tsv"' EXIT
  trap 'exit 143' TERM
  # The round's evidence directory is new for each round, so an earlier round's facts are never overwritten. It is made
  # before the marker, so a refused directory leaves no marker and the launch keeps no facts.
  [[ ! -e $(round_evidence_dir) ]] || fail 1 "the round's evidence directory already exists: $(round_evidence_dir)"
  mkdir -- "$(round_evidence_dir)"
  # The step chain continues from the launch's last mark (IMPROVE_SCOPE_STAMP); scope-start runs to the started marker.
  launch_stamp_take_handover
  launch_stamp_mark "$LAUNCH_DIR/launch-steps.log" scope-start
  # The marker tells the heartbeat that this launch owns the scope: a refusal leaves no marker,
  # so a heartbeat that closes cannot stop the previous round's scope.
  : >"$LAUNCH_DIR/started"
  : >>"$ROUND_EVENTS"
  # The scope admits one round of the direction, so no build of it runs during the trim: the wrapper's sync_clone
  # refuses a live round of the direction (exit 5) before the scope starts, and the scope's unit name admits one scope
  # at a time.
  # The marker comes first, so a signal during the trim ends the scope as it does during the round.
  source "$LAUNCH_DIR/target-cache.sh"
  trim_target_cache "$HOME_DIR" "$direction" "$ROUND_ROOT/charlie-bot"
  prepare_scope_tmpdir
  check_browser_starts "$IMPROVE_BROWSER"
  export_round_credentials
  write_review_login
  local status=0 review
  # The round ends with its final report, not with the agent's turn: round_agent_run resumes the agent until the report
  # exists (round-agent.sh). The event log holds every turn's stream: pr-merge reads the round's tool calls from it, and
  # it exists even when the agent writes nothing.
  round_agent_run "$(round_evidence_dir)" "$kind" "${REWRITTEN[@]}" || status=$?
  # A review that outlives its agent never reaches the pull request, so the round fails by name. round-job.sh moves a
  # review into the round cgroup, so the check reads that cgroup too. Other leftovers keep the handling of a stale scope
  # at the start (above).
  review=$(round_review_pids | paste -sd ' ') \
    || fail 1 "cannot list the processes of the round's scope and round cgroup, so the review's end cannot be checked"
  if [[ -n $review ]]; then
    printf '%s the review still runs after the agent exited: charliebot backend run pid %s; the round fails\n' \
      "$STDERR_PREFIX" "$review" >&2
    (( status != 0 )) || status=1
  fi
  exit "$status"
}

if [[ $mode == prepare ]]; then
  prepare_credentials
  exit 0
fi

if [[ $mode == member_cli ]]; then
  member_cli_probe
  exit 0
fi

case $mode in
  round_state) print_round_state; exit 0 ;;
  round_output) print_round_output; exit 0 ;;
  round_release) release_round_record; exit 0 ;;
esac

if [[ $mode == run ]]; then
  [[ $commit =~ ^[0-9a-f]{40}$ ]] || fail 1 "not a full commit: $commit"
fi

# The kit and the skills that the round reads and the charliebot that it calls come from one revision. The launch names
# the revision that each came from; a launch that names another revision than the commit of its charliebot stops the
# round before any side effect, and stderr names both revisions. The arguments are the launch's revision file and
# what that file holds.
check_launch_revision() {
  local revision
  [[ -r $LAUNCH_DIR/$1 ]] || fail 1 "the launch holds no $2 revision: $LAUNCH_DIR/$1"
  revision=$(<"$LAUNCH_DIR/$1")
  [[ $revision == "$commit" ]] || fail 7 \
    "the launch names revision $revision for the $2 and $commit for charliebot; a round needs one revision for both"
}

# The round's dependencies, checked before any side effect of the round: the review backend's record and login, the
# probe answer, the member's login, and this host's lack of a live profile home. Each failure exits 7 and names the
# missing item.
check_round_dependencies() {
  [[ -f $LAUNCH_DIR/review/option.json ]] \
    || fail 7 "the launch holds no review backend record: $LAUNCH_DIR/review/option.json"
  [[ -f $LAUNCH_DIR/probe/option.json ]] \
    || fail 7 "the launch holds no probe answer: $LAUNCH_DIR/probe/option.json"
  { member_record_value REVIEW_ANTHROPIC_AUTH_TOKEN || member_record_value REVIEW_CLAUDE_CODE_OAUTH_TOKEN \
    || member_record_value REVIEW_CODEX_AUTH; } >/dev/null \
    || fail 7 "the round has no review login: $MEMBER_CREDENTIAL holds no REVIEW_ record"
  if [[ $kind == claude ]]; then
    { member_record_value ANTHROPIC_AUTH_TOKEN || member_record_value CLAUDE_CODE_OAUTH_TOKEN; } >/dev/null \
      || fail 7 "the round has no Claude login: $MEMBER_CREDENTIAL holds neither ANTHROPIC_AUTH_TOKEN" \
        "nor CLAUDE_CODE_OAUTH_TOKEN"
  else
    member_record_value IMPROVE_CODEX_AUTH >/dev/null \
      || fail 7 "the round has no Codex login: $MEMBER_CREDENTIAL holds no IMPROVE_CODEX_AUTH record"
  fi
  if [[ -e $HOME_DIR/.charliebot ]] && profile_home_is_live "$HOME_DIR/.charliebot"; then
    fail 7 "a live profile home sits on this host: a process uses $HOME_DIR/.charliebot. Stop that process, then move" \
      "the directory off the host user's home, for example into a dated scratch directory; the round's profile home" \
      "$ROUND_HOME needs no change"
  fi
}

# The write boundary must start before the round does. A kernel below Landlock ABI 6 makes improve-sandbox refuse at
# exec.
check_boundary_starts() {
  local output
  output=$("$RUNNER_ROOT/bin/improve-sandbox" "$direction" --round-cgroup "${CHARLIEBOT_SESSION_CGROUP-}" -- true 2>&1) \
    || fail 7 "the write boundary does not start, so the round does not start: ${output:-improve-sandbox printed no diagnostic}"
}

# The round's browser, from the side environment's one owner. A failure to find it stops the round by name.
resolve_round_browser() {
  side_env_resolve_browser "$HOME_DIR" || fail 7 "$side_env_browser_error"
  printf '%s' "$side_env_browser_path"
}

# Start the round's browser under the write boundary with scratch inside the claimed round TMPDIR. A failed check or
# cleanup stops the round before its agent starts.
check_browser_starts() {  # <browser>
  local browser=$1 scratch output status=0 error
  scratch=$(mktemp -d -- "$TMPDIR/browser-check.XXXXXXXX") \
    || fail 1 "cannot make the browser check's directory under the round TMPDIR: $TMPDIR"
  output=$(timeout 60 "$RUNNER_ROOT/bin/improve-sandbox" "$direction" --round-cgroup "${CHARLIEBOT_SESSION_CGROUP-}" \
    -- "$browser" --headless=new --no-sandbox \
    --disable-gpu --no-first-run --user-data-dir="$scratch/profile" --dump-dom about:blank 2>"$scratch/stderr") \
    || status=$?
  error=$(tail -n 4 -- "$scratch/stderr" | tr '\n' ' ')
  rm -rf -- "$scratch" || fail 1 "cannot remove the browser check's directory: $scratch"
  if (( status != 0 )) || [[ $output != *'<html'* ]]; then
    fail 7 "the round's browser does not start: $browser exited $status: ${error:-no stderr}"
  fi
}

if [[ $mode == in_scope ]]; then
  rewrite_command
  source "$LAUNCH_DIR/codex-skill-roots.sh"
  # round-cgroup.sh's contract names trial-serve-units.sh as the module the runner sources before it, at each place
  # that sources the cgroup module.
  source "$LAUNCH_DIR/trial-serve-units.sh"
  source "$LAUNCH_DIR/round-tmpdir.sh"
  source "$LAUNCH_DIR/round-cgroup.sh"
  source "$LAUNCH_DIR/round-memory.sh"
  source "$LAUNCH_DIR/round-agent.sh"
  run_in_scope
fi

# End this launch's scope. A round can leave processes behind it -- a test run whose child outlived it, a review
# that outlived its agent -- and a process left in the scope keeps the unit loaded after the round, so the next
# fire of the direction finds the unit. The scope ends with the round: every process in its cgroup stops, and the
# message names them. Only the launch that started the scope ends it: the leader's `started` marker proves this
# launch reached the scope, and a refused launch leaves no marker, so a live round's scope, another direction's,
# and the trial server of another round stay.
end_round_scope() {
  local procs
  [[ -e $LAUNCH_DIR/started ]] || return 0
  systemctl --user is-active --quiet "improve-$direction.scope" || return 0
  procs=$(scope_processes "$direction") || procs=
  if ! systemctl --user stop "improve-$direction.scope"; then
    printf "%s cannot end the round's scope improve-%s.scope\n" "$STDERR_PREFIX" "$direction" >&2
    return 0
  fi
  if [[ -n $procs ]]; then
    printf "%s ended the round's scope improve-%s.scope: the processes %s it left went with it\n" \
      "$STDERR_PREFIX" "$direction" "$procs" >&2
  else
    printf "%s ended the round's scope improve-%s.scope\n" "$STDERR_PREFIX" "$direction" >&2
  fi
}

# keep_round_fact <name>: copy one file of the launch directory, named by its path there, into the round's evidence
# directory under the same path. The copy is written under a partial name and renamed once whole, so a copy that fails
# leaves no file under the fact's name. A failure names both files and returns 1.
keep_round_fact() {
  local dest partial
  dest="$(round_evidence_dir)/$1"
  partial="$dest.partial"
  if ! { mkdir -p -- "$(dirname -- "$dest")" && cp -- "$LAUNCH_DIR/$1" "$partial" && mv -f -- "$partial" "$dest"; }; then
    rm -f -- "$partial"
    printf '%s cannot keep the round fact %s as %s\n' "$STDERR_PREFIX" "$LAUNCH_DIR/$1" "$dest" >&2
    return 1
  fi
}

# keep_round_facts: copy the round's facts into the round's evidence directory, which outlives the launch directory. A
# merge outside the round reads these copies: the in-flight list, the event log at the round's end, the kit revision,
# the repository (the GitHub repository the merge's gh calls act on), the review's launch record (review/option.json),
# the cleanup record and the live sessions record. The live sessions record is kept when the launch sent one; a launch
# whose read failed sends none. launch-steps.log, the launch's step stamps, is kept last: the evidence copy settles a
# round once that file is in the evidence directory (evidence_round_closed in evidence-copy.sh), so every other fact
# must already be there when it appears.
keep_round_facts() {
  local fact
  for fact in inflight-files.txt round-events.ndjson kit-revision repository round-cleanup.txt review/option.json; do
    keep_round_fact "$fact" || return 1
  done
  if [[ -e $LAUNCH_DIR/live-sessions.tsv ]]; then
    keep_round_fact live-sessions.tsv || return 1
  fi
  keep_round_fact launch-steps.log || return 1
}

# release_launch_dir: remove the launch directory once its facts are kept. A launch that started keeps the directory
# when a fact is not kept, so the fact's source stays for recovery; keep_round_fact has named the file that failed. The
# login records go at once: a kept directory needs none of them.
release_launch_dir() {
  if [[ -e $LAUNCH_DIR/started ]] && ! keep_round_facts; then
    rm -f -- "$LAUNCH_DIR/member-credential"
    review_login_remove "$LAUNCH_DIR"
    printf '%s the launch directory %s is kept: the round facts are not all in the evidence directory\n' \
      "$STDERR_PREFIX" "$LAUNCH_DIR" >&2
    return 0
  fi
  [[ $LAUNCH_DIR == "$HOME_DIR"/improve/launch/* ]] && review_login_locked "$LAUNCH_DIR" rm -rf -- "$LAUNCH_DIR"
  return 0
}

# Whether this launch owns the round's Codex auth.json files, the member's and the review's. It turns on right before this
# launch's scope starts, and off again when systemd-run refuses the scope as already loaded: a refused launch never owns
# the live round's files.
OWNS_CODEX_AUTH=0
SCOPE_PID=
WATCH_PID=
cleanup_launch_dir() {
  local exit_status=$?
  end_round_scope
  # The round's cgroup and its serve units end first, and then the session TMPDIR is emptied, but only for a launch that
  # started its scope: a refused launch never empties a live round's TMPDIR. Each name of a process, serve unit or entry
  # that stays goes to the round's cleanup record, which keep_round_facts copies into the round's evidence.
  {
    if round_cgroup_remove; then
      if [[ -e $LAUNCH_DIR/started ]]; then
        empty_round_tmpdir \
          || printf '%s the round TMPDIR %s keeps the entries named above\n' "$STDERR_PREFIX" "$ROUND_TMPDIR" >&2
      fi
    elif [[ -e $LAUNCH_DIR/started ]]; then
      printf '%s the round TMPDIR %s stays: a process or serve unit of the round is still running\n' \
        "$STDERR_PREFIX" "$ROUND_TMPDIR" >&2
    fi
  } 2>"$LAUNCH_DIR/round-cleanup.txt"
  cat -- "$LAUNCH_DIR/round-cleanup.txt" >&2
  if [[ -n $SCOPE_PID ]]; then
    kill "$SCOPE_PID" 2>/dev/null || true
    wait "$SCOPE_PID" 2>/dev/null || true
  fi
  if [[ -n $WATCH_PID ]]; then
    kill "$WATCH_PID" 2>/dev/null || true
    wait "$WATCH_PID" 2>/dev/null || true
  fi
  # The scope has ended, so the event log is the round's final one. The launch directory goes only once its facts are in
  # the evidence directory (release_launch_dir).
  release_launch_dir
  if (( OWNS_CODEX_AUTH )); then
    rm -f -- "$CODEX_HOME_TARGET/auth.json" "$REVIEW_CODEX_HOME/auth.json"
  fi
  finish_round_record "$exit_status"
  return 0
}
[[ -r $LAUNCH_DIR/trial-serve-units.sh ]] \
  || fail 1 "the trial serve unit module is missing: $LAUNCH_DIR/trial-serve-units.sh"
source "$LAUNCH_DIR/trial-serve-units.sh"
[[ -r $LAUNCH_DIR/round-tmpdir.sh ]] || fail 1 "the round TMPDIR module is missing: $LAUNCH_DIR/round-tmpdir.sh"
source "$LAUNCH_DIR/round-tmpdir.sh"
[[ -r $LAUNCH_DIR/round-cgroup.sh ]] || fail 1 "the round cgroup module is missing: $LAUNCH_DIR/round-cgroup.sh"
source "$LAUNCH_DIR/round-cgroup.sh"
[[ -r $LAUNCH_DIR/round-heartbeat.sh ]] || fail 1 "the heartbeat module is missing: $LAUNCH_DIR/round-heartbeat.sh"
source "$LAUNCH_DIR/round-heartbeat.sh"
[[ -r $LAUNCH_DIR/review-login.sh ]] || fail 1 "the review login module is missing: $LAUNCH_DIR/review-login.sh"
source "$LAUNCH_DIR/review-login.sh"
[[ -r $LAUNCH_DIR/round-memory.sh ]] || fail 1 "the round memory module is missing: $LAUNCH_DIR/round-memory.sh"
source "$LAUNCH_DIR/round-memory.sh"
[[ -r $LAUNCH_DIR/round-merge.sh ]] || fail 1 "the round-merge module is missing: $LAUNCH_DIR/round-merge.sh"
source "$LAUNCH_DIR/round-merge.sh"
[[ -r $LAUNCH_DIR/commit-bin.sh ]] || fail 1 "the commit bin module is missing: $LAUNCH_DIR/commit-bin.sh"
source "$LAUNCH_DIR/commit-bin.sh"
open_round_record
trap cleanup_launch_dir EXIT
# A signal this wrapper can handle ends the round the way the round's own end does: the scope ends, so the member
# and every process it started stop.
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM

check_launch_revision kit-revision kit
check_launch_revision skills-revision skills

# The clone's identity, sync and pre-push check. The launch copies the file as it copies the in-flight rule.
[[ -r $LAUNCH_DIR/clone-check.sh ]] \
  || fail 1 "the clone check is missing: $LAUNCH_DIR/clone-check.sh"
source "$LAUNCH_DIR/clone-check.sh"
[[ -r $LAUNCH_DIR/github-repo.sh ]] \
  || fail 1 "the repository module is missing: $LAUNCH_DIR/github-repo.sh"
source "$LAUNCH_DIR/github-repo.sh"
# The in-flight rule and the owner lookup source this module beside themselves, so a launch without it stops here.
[[ -r $LAUNCH_DIR/launch-parallel.sh ]] \
  || fail 1 "the launch's parallel-read module is missing: $LAUNCH_DIR/launch-parallel.sh"
# The owner lookup sources the open-task module beside itself, so a launch without it stops here too.
[[ -r $LAUNCH_DIR/open-tasks.sh ]] \
  || fail 1 "the launch's open-task module is missing: $LAUNCH_DIR/open-tasks.sh"
[[ -r $LAUNCH_DIR/tree-read.sh ]] \
  || fail 1 "the launch's tree-read module is missing: $LAUNCH_DIR/tree-read.sh"
[[ -r $LAUNCH_DIR/profile-home.sh ]] \
  || fail 1 "the profile home check is missing: $LAUNCH_DIR/profile-home.sh"
source "$LAUNCH_DIR/profile-home.sh"
read_launch_env
check_round_dependencies
install_pattern_file
install_lessons_file
rewrite_command
# The round's clone is the source of the scan's transfers, so its identity is checked here, outside the scan's subshell:
# inside it, the check's exit 4 would reach this shell as the subshell's exit 1.
launch_stamp_run "$LAUNCH_DIR/launch-steps.log" runner-preflight check_clone_identity
# The call runs in a subshell. A function that exits inside a redirection keeps the redirection's saved output open in this
# shell, so the round record's output would never reach its end and the wrapper would wait on it forever.
( other_inflight_files ) >>"$LAUNCH_DIR/inflight-files.txt" \
  || fail 1 "the in-flight scan of the clones exited $?; its failing step is named above"
launch_stamp_mark "$LAUNCH_DIR/launch-steps.log" other-inflight-files
sync_clone
launch_stamp_run "$LAUNCH_DIR/launch-steps.log" clone-sync check_clone

# The round works in the direction's root, because `--resume` finds a Claude session by the directory. The launch values
# come first, from the side environment's one owner: the profile home and checkout, the launch's probe answer and
# repository, and a PATH whose first entry is the runner's bin, then ~/.local/bin, ~/.cargo/bin and the host's PATH. The
# round's CLI setup below runs its tools from that PATH, as it did before the side environment had an owner.
#
# The CLI reads its checkout (prompts, gh wrapper, ssh guard) through CHARLIEBOT_REPO_ROOT and fails without it. The
# round's clone is that checkout at origin/main. The launcher forwards no such variable: the launching host's checkout
# path does not exist on the improve host.
#
# The round's GitHub repository is the launch's repository fact, which every gh call of the round names.
read_round_repository "$LAUNCH_DIR/repository" \
  || fail 1 "cannot read the round's GitHub repository from the launch: $LAUNCH_DIR/repository"
# The serve trial's probe member: this host runs no server to resolve backends.calls.probe, so the trial reads the
# answer that the launcher resolved and shipped, $LAUNCH_DIR/probe/option.json.
side_env_export_launch home="$ROUND_HOME" repo_root="$ROUND_ROOT/charlie-bot" \
  claude_config_dir="$(side_env_claude_config_dir "$HOME_DIR")" launch_dir="$LAUNCH_DIR" repository="$gh_repository" \
  probe_answer="$LAUNCH_DIR/probe/option.json" direction="$direction" runner_bin="$RUNNER_ROOT/bin" \
  || fail 1 "cannot set the round's launch environment: $side_env_error"
# The direction's round-merge switch, which the round's github-post.sh pr-merge reads (round-merge.sh). It is round
# policy rather than a value a side reads, so it stays in its own module.
round_merge_export "$LAUNCH_DIR" \
  || fail 1 "the launch's round-merge switch is missing or not 0 or 1: $LAUNCH_DIR/enable-round-merge"
check_existing_runner_directory "$ROUND_TMP"
mkdir -p -- "$ROUND_ROOT/evidence" "$ROUND_TMP" "$ROUND_TMPDIR" "$ROUND_HOME" \
  "$(side_env_claude_config_dir "$HOME_DIR")"
check_runner_directory "$ROUND_TMP"
check_existing_runner_directory "$CODEX_HOME_TARGET"
if [[ ! -e $ROUND_ROOT/memory-peaks.tsv ]]; then
  printf 'launch\tmemory_peak_bytes\n' >"$ROUND_ROOT/memory-peaks.tsv"
fi
cd "$ROUND_ROOT"

# A test world sets IMPROVE_MEMORY_MAX to a smaller cap, a systemd size such as 256M. Unset, the round's scope keeps
# UNIT_MEMORY_MAX, the production cap; the launch passes the variable only when its own environment sets it.
readonly ROUND_MEMORY_MAX=${IMPROVE_MEMORY_MAX-$UNIT_MEMORY_MAX}
[[ $ROUND_MEMORY_MAX =~ ^[1-9][0-9]*[KMG]$ ]] \
  || fail 1 "IMPROVE_MEMORY_MAX is not a size such as 256M: $ROUND_MEMORY_MAX"

launch_stamp_mark "$LAUNCH_DIR/launch-steps.log" launch-values
launch_stamp_run "$LAUNCH_DIR/launch-steps.log" ensure-cli ensure_cli "$commit"
ensure_member_cli "$kind" "$member_version"
launch_stamp_run "$LAUNCH_DIR/launch-steps.log" member-cli ensure_member_cli "$review_kind" "$review_version"
round_cgroup_create "$launch_id"
launch_stamp_run "$LAUNCH_DIR/launch-steps.log" scope-setup check_boundary_starts

# The side environment's remaining values, after the round's CLI setup and its write boundary's check. The browser is
# the round's one Chrome. The PATH puts the round's member CLI first, then the review's CLI, so claude and codex resolve
# to the versions the server host runs and never to a copy in ~/.local/bin. Then come the round tools of this commit.
ROUND_BROWSER=$(resolve_round_browser)
side_env_export kit_revision="$commit" kit_dir="$RUNNER_ROOT/bin/$commit/kit" \
  skills_dir="$RUNNER_ROOT/bin/$commit/skills" browser="$ROUND_BROWSER" \
  path_prefix="$RUNNER_ROOT/members/$kind-$member_version/bin:$RUNNER_ROOT/members/$review_kind-$review_version/bin:$RUNNER_ROOT/bin/$commit" \
  || fail 1 "cannot set the round's side environment: $side_env_error"
launch_stamp_mark "$LAUNCH_DIR/launch-steps.log" browser-env

# A failed scope is dead: an OOM kill or another fatal end leaves the unit failed, and systemd-run
# then refuses the same unit name forever, so the runner clears it before the start.
#
# An active scope holds a live round of the direction, or a finished one whose scope stayed loaded.
# The scope's own process list decides: a round runs inside its scope from its first moment, so the
# round's leader is in the cgroup while the round runs, and a process outside the scope cannot hold
# the unit at all. A live round's leader keeps the refusal below; anything else in the list is a
# leftover -- on 2026-11-01 a detached mock-home helper, and on 2026-11-23 a test run whose two
# children outlived the round -- so the scope is stopped, every process in the cgroup included.
if systemctl --user is-failed --quiet "improve-$direction.scope"; then
  systemctl --user reset-failed "improve-$direction.scope"
  printf '%s cleared the failed scope improve-%s.scope\n' "$STDERR_PREFIX" "$direction" >&2
elif systemctl --user is-active --quiet "improve-$direction.scope"; then
  if ! procs=$(scope_processes "$direction"); then
    # The unit can end between the two checks: then it holds no round and nothing is left to stop.
    if systemctl --user is-active --quiet "improve-$direction.scope"; then
      fail 1 "cannot read the processes of improve-$direction.scope, so the launch cannot tell a live round from a leftover"
    fi
    procs=
  fi
  if scope_list_holds_round "$direction" "$procs"; then
    fail 5 "the previous round still runs: unit improve-$direction.scope exists"
  fi
  systemctl --user stop "improve-$direction.scope"
  if [[ -n $procs ]]; then
    printf '%s stopped the stale scope improve-%s.scope: its round is over, and the leftover processes %s went with it\n' \
      "$STDERR_PREFIX" "$direction" "$procs" >&2
  else
    printf '%s stopped the stale scope improve-%s.scope: its round is over\n' "$STDERR_PREFIX" "$direction" >&2
  fi
fi
launch_stamp_mark "$LAUNCH_DIR/launch-steps.log" stale-scope
launch_stamp_run "$LAUNCH_DIR/launch-steps.log" sweep-launch-files sweep_launch_files
ensure_mock_home "$commit"
# The shared mock home that ensure_mock_home generated and named. Every side of the round and every chain of them reads
# it as IMPROVE_MOCK_HOME, and the scope inherits the launch's environment, as it inherits IMPROVE_ROUND_START below.
side_env_export_mock_home "$side_env_mock_home" \
  || fail 1 "cannot set the round's shared mock home: $side_env_error"
launch_stamp_mark "$LAUNCH_DIR/launch-steps.log" mock-home
# The round's start stamp names its evidence directory, and the agent reads it as IMPROVE_ROUND_START. The launch sets
# it before its scope starts, so the scope and the launch's end name the same directory.
IMPROVE_ROUND_START=$(side_env_round_stamp)
export IMPROVE_ROUND_START
# The scope bounds the round's memory: the round and every process it starts, the trial server
# included, die inside it instead of pushing another owner's build into swap. The scope's stderr
# is held in a file, so a refused scope can be named, and it is printed once the scope ends.
scope_stderr="$LAUNCH_DIR/scope.stderr"
scope_status=0
if [[ $kind == codex || $review_kind == codex ]]; then
  OWNS_CODEX_AUTH=1
fi
# Background + wait lets HUP, INT and TERM traps fire during the round instead of waiting for systemd-run to exit.
IMPROVE_SCOPE_STAMP=$LAUNCH_STAMP_LAST systemd-run --user --scope --unit "improve-$direction" \
  -p "MemoryMax=$ROUND_MEMORY_MAX" -p MemorySwapMax=0 -- \
  bash "$LAUNCH_DIR/remote-runner.sh" --in-scope "$launch_id" "$direction" "$kind" <&0 2>"$scope_stderr" &
SCOPE_PID=$!
# The launcher watch stops the scope once the heartbeat stays absent. It stops only while this systemd-run lives.
watch_launcher "$launch_id" "$direction" "$SCOPE_PID" &
WATCH_PID=$!
wait "$SCOPE_PID" || scope_status=$?
SCOPE_PID=
cat -- "$scope_stderr" >&2 || true
# A refused scope never started its form, so it has no memory facts to report.
if [[ -e $LAUNCH_DIR/started ]]; then
  round_memory_report "$LAUNCH_DIR/scope-memory" "$ROUND_EVENTS" "improve-$direction.scope" "$ROUND_MEMORY_MAX" \
    "$scope_status" "$(round_memory_scope_result "improve-$direction.scope")"
fi
if (( scope_status != 0 )); then
  if grep -q 'already loaded' "$scope_stderr"; then
    OWNS_CODEX_AUTH=0
    fail 5 "the previous round still runs: unit improve-$direction.scope exists"
  fi
  exit "$scope_status"
fi
