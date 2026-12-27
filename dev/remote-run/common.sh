#!/usr/bin/env bash
# The remote runner's shared functions: configuration, preflight, ssh, and sync.
#
# Sourced by run.sh and setup.sh, which run from the directory to work in. Host-specific values
# come from the host configuration, except the connectivity check's time limit; see README.md for each one.

REMOTE_RUN_SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)
REMOTE_RUN_TAILSCALE_STATUS=86
# The reason that a host's stop text gives when its ssh asked for a Tailscale login; the host choice and the steps after it
# both print it.
REMOTE_RUN_TAILSCALE_REASON='its Tailscale SSH approval is required (the link is above)'
REMOTE_RUN_OUTPUT=''
REMOTE_RUN_LOCAL_PYTHON_VERSION=''
REMOTE_RUN_WORKTREE_ROOT=''
REMOTE_RUN_IGNORED_FILTERS=()
REMOTE_RUN_CONFIG_VALUE=''
REMOTE_RUN_CALLER_HOST=''
REMOTE_RUN_OWNER_HOST=''
REMOTE_RUN_OWNER_ROOT=''
REMOTE_RUN_OWNER_FORMAT=''

# The build hosts and their remote state base are set by remote_run_read_config on each run; the environment does not
# set them. REMOTE_RUN_HOST is the host the current step talks to: build-hosts.sh sets it for each listed host.
# REMOTE_RUN_FIRST_HOST is the host that a run without failover uses and that removes build directories: the listed
# host that the environment's REMOTE_RUN_BUILD_HOST names, else the first listed host.
REMOTE_RUN_HOSTS=()
REMOTE_RUN_HOST=''
REMOTE_RUN_FIRST_HOST=''
REMOTE_RUN_REMOTE_BASE=''
# remote_run.min_free_gib (the water level in GiB: a build's host must have this much free before the build, and the
# first listed host removes build directories to reach it; 0 for off), set by remote_run_read_config.
REMOTE_RUN_MIN_FREE_GIB=''
# The file name of this checkout's remote-exec.pl on the build host, set by remote_run_refresh_remote_exec.
REMOTE_RUN_EXEC_NAME=''
# The connectivity check's time limit in seconds. Tailscale's check mode otherwise waits 30
# minutes in silence; the limit turns that wait into a reported blocker.
REMOTE_RUN_CONNECT_TIMEOUT=${REMOTE_RUN_CONNECT_TIMEOUT:-60}
REMOTE_RUN_RSYNC_RSH="$REMOTE_RUN_SCRIPT_DIR/ssh-guard.pl --server-alive 3"

remote_run_fail() {
  printf 'remote-run: %s\n' "$1" >&2
  exit 2
}

# Reads one key of the host configuration through the CharlieBot CLI into REMOTE_RUN_CONFIG_VALUE. A failed
# read prints the CLI's message and returns its status.
remote_run_config_get() {
  local output status
  status=0
  output=$(charliebot config get "$1" 2>&1) || status=$?
  if (( status == 0 )); then
    REMOTE_RUN_CONFIG_VALUE=$output
    return 0
  fi
  printf '%s\n' "$output" >&2
  return "$status"
}

# Reads the build host list and the remote base for this run. The list has no default: an unset list stops the run and
# names the key. Every ssh call names its host through REMOTE_RUN_HOST, so no tracked file carries a host's address or
# alias.
remote_run_read_config() {
  if ! remote_run_config_get remote_run.hosts || [[ -z "$REMOTE_RUN_CONFIG_VALUE" ]]; then
    remote_run_fail 'set remote_run.hosts in the host configuration to the ssh aliases of the build hosts, in the order to try them'
  fi
  mapfile -t REMOTE_RUN_HOSTS <<< "$REMOTE_RUN_CONFIG_VALUE"
  REMOTE_RUN_FIRST_HOST=${REMOTE_RUN_HOSTS[0]}
  if [[ -n ${REMOTE_RUN_BUILD_HOST:-} ]]; then
    remote_run_is_listed_host "$REMOTE_RUN_BUILD_HOST" \
      || remote_run_fail "REMOTE_RUN_BUILD_HOST names $REMOTE_RUN_BUILD_HOST, which remote_run.hosts does not list"
    REMOTE_RUN_FIRST_HOST=$REMOTE_RUN_BUILD_HOST
  fi
  if ! remote_run_config_get remote_run.min_free_gib; then
    remote_run_fail 'cannot read remote_run.min_free_gib from the host configuration'
  fi
  REMOTE_RUN_MIN_FREE_GIB=$REMOTE_RUN_CONFIG_VALUE
  if ! remote_run_config_get remote_run.remote_base; then
    remote_run_fail 'cannot read remote_run.remote_base from the host configuration'
  fi
  REMOTE_RUN_REMOTE_BASE=$REMOTE_RUN_CONFIG_VALUE
}

remote_run_validate_base() {
  if [[ ! "$REMOTE_RUN_REMOTE_BASE" =~ ^[A-Za-z0-9._/-]+$ || "$REMOTE_RUN_REMOTE_BASE" == */ ]]; then
    remote_run_fail "remote_run.remote_base must be a \$HOME-relative path of safe characters: $REMOTE_RUN_REMOTE_BASE"
  fi
  if [[ "$REMOTE_RUN_REMOTE_BASE" == *..* ]]; then
    remote_run_fail "remote_run.remote_base must not climb out of \$HOME: $REMOTE_RUN_REMOTE_BASE"
  fi
}

remote_run_base_path() {
  printf '%s' "\$HOME/$REMOTE_RUN_REMOTE_BASE"
}

remote_run_local_preflight() {
  local tool
  for tool in ssh rsync git base64 sha256sum perl timeout mktemp hostname; do
    if ! command -v "$tool" >/dev/null 2>&1; then
      printf 'preflight: required local tool %s is missing\n' "$tool" >&2
      return 2
    fi
  done
  if [[ ! -x "$REMOTE_RUN_SCRIPT_DIR/ssh-guard.pl" ]]; then
    printf 'preflight: %s/ssh-guard.pl is not executable\n' "$REMOTE_RUN_SCRIPT_DIR" >&2
    return 2
  fi
}

remote_run_read_caller_host() {
  local host
  if host=$(hostname); then
    :
  else
    local status=$?
    printf 'preflight: cannot identify the caller host (status %s)\n' "$status" >&2
    return "$status"
  fi
  if [[ ! "$host" =~ ^[A-Za-z0-9._-]+$ ]]; then
    printf 'preflight: caller host has an unsafe name: %q\n' "$host" >&2
    return 2
  fi
  REMOTE_RUN_CALLER_HOST=$host
}

# Owner records are `host=<caller hostname>` followed by `root=<local absolute path>`. A path-only
# record is the old format and does not prove which caller host owns the tree.
remote_run_parse_owner_record() {
  local record=$1 host_line root_line legacy_path
  REMOTE_RUN_OWNER_HOST=''
  REMOTE_RUN_OWNER_ROOT=''
  REMOTE_RUN_OWNER_FORMAT=''
  legacy_path=$record
  if [[ "$legacy_path" == *$'\n' ]]; then
    legacy_path=${legacy_path%$'\n'}
  fi
  if [[ "$legacy_path" != *$'\n'* ]]; then
    if [[ "$legacy_path" != /* ]]; then
      return 2
    fi
    REMOTE_RUN_OWNER_FORMAT=legacy
    REMOTE_RUN_OWNER_ROOT=$legacy_path
    return 0
  fi
  host_line=${record%%$'\n'*}
  root_line=${record#*$'\n'}
  if [[ "$host_line" != host=* || "$root_line" != root=* || "$root_line" == *$'\n'* ]]; then
    return 2
  fi
  REMOTE_RUN_OWNER_HOST=${host_line#host=}
  REMOTE_RUN_OWNER_ROOT=${root_line#root=}
  if [[ ! "$REMOTE_RUN_OWNER_HOST" =~ ^[A-Za-z0-9._-]+$ || "$REMOTE_RUN_OWNER_ROOT" != /* ]]; then
    return 2
  fi
  REMOTE_RUN_OWNER_FORMAT=current
}

# The sync root is the whole git worktree that holds the current directory, or the current
# directory itself when it is not inside one.
remote_run_resolve_root() {
  local root current_dir
  if root=$(git rev-parse --show-toplevel 2>/dev/null); then
    REMOTE_RUN_SYNC_MODE=worktree
  else
    REMOTE_RUN_SYNC_MODE=directory
    root=$PWD
  fi
  REMOTE_RUN_WORKTREE_ROOT=$(cd -- "$root" && pwd -P)
  current_dir=$(pwd -P)
  if [[ "$current_dir" != "$REMOTE_RUN_WORKTREE_ROOT" && "$current_dir" != "$REMOTE_RUN_WORKTREE_ROOT/"* ]]; then
    printf 'preflight: current directory is outside the resolved sync root: %s\n' "$current_dir" >&2
    return 2
  fi
  if [[ "$REMOTE_RUN_WORKTREE_ROOT" == *$'\n'* ]]; then
    printf 'preflight: sync root path contains a newline and cannot be recorded safely\n' >&2
    return 2
  fi
  if [[ "$current_dir" == "$REMOTE_RUN_WORKTREE_ROOT" ]]; then
    REMOTE_RUN_RELATIVE_DIR='.'
  else
    REMOTE_RUN_RELATIVE_DIR=${current_dir#"$REMOTE_RUN_WORKTREE_ROOT/"}
  fi
}

# The remote tree is named for the sync root's basename, a dash, and the first 12 hex digits of the SHA-256 of the owner
# record its claim writes (`host=<caller>` and `root=<sync root>`). The digest makes the name a function of the owner
# key: two directories with one basename, or one directory on two caller hosts, get two trees, and a leftover tree
# under a bare basename is never a run's name.
remote_run_tree_name() {
  local base_name digest
  base_name=$(basename -- "$REMOTE_RUN_WORKTREE_ROOT")
  if [[ ! "$base_name" =~ ^[A-Za-z0-9._-]+$ ]]; then
    printf 'preflight: directory name is not safe for a remote path: %s\n' "$base_name" >&2
    return 2
  fi
  digest=$(printf 'host=%s\nroot=%s\n' "$REMOTE_RUN_CALLER_HOST" "$REMOTE_RUN_WORKTREE_ROOT" | sha256sum)
  REMOTE_RUN_TREE_NAME="$base_name-${digest:0:12}"
}

remote_run_has_python_project() {
  [[ -f "$1/pyproject.toml" ]]
}

# The remote Python must be the same CPython patch release the local project's .venv pins.
remote_run_read_local_python_version() {
  local root=$1 python version_line implementation status
  python="$root/.venv/bin/python"
  if [[ ! -x "$python" ]]; then
    printf 'preflight: the project Python is missing: %s; create the project .venv first\n' "$python" >&2
    return 2
  fi
  if version_line=$("$python" --version 2>&1); then
    :
  else
    status=$?
    printf 'preflight: %s --version failed (status %s): %s\n' "$python" "$status" "$version_line" >&2
    return "$status"
  fi
  if [[ ! "$version_line" =~ ^Python[[:space:]](3\.[0-9]+\.[0-9]+)$ ]]; then
    printf 'preflight: expected CPython 3.x.y from %s --version, got: %s\n' "$python" "$version_line" >&2
    return 2
  fi
  version=${BASH_REMATCH[1]}
  if implementation=$("$python" -c 'import platform; print(platform.python_implementation())'); then
    :
  else
    status=$?
    printf 'preflight: cannot identify the interpreter at %s (status %s)\n' "$python" "$status" >&2
    return "$status"
  fi
  if [[ "$implementation" != CPython ]]; then
    printf 'preflight: expected CPython in %s; found %s %s\n' "$python" "$implementation" "$version" >&2
    return 2
  fi
  REMOTE_RUN_LOCAL_PYTHON_VERSION=$version
}

# Read the build host's address for people, which the stop text links.
remote_run_public_url() {
  remote_run_config_get server.public_url || return $?
  REMOTE_RUN_PUBLIC_URL=${REMOTE_RUN_CONFIG_VALUE%/}
}

# The stop text tells the agent to end the run and report the blocker without retrying.
remote_run_stop_text() {
  local reason=$1
  printf 'remote-run: %s\n' "$reason" >&2
  printf 'remote-run: End this run and report the blocker to the user. Do not retry the command.\n' >&2
}

# The Tailscale approval stop text links the page that lets the user approve the SSH connection.
remote_run_host_auth_text() {
  if remote_run_public_url; then
    printf 'remote-run: The /host-auth page: %s/host-auth\n' "$REMOTE_RUN_PUBLIC_URL" >&2
  fi
}

# Ends the run with the status of a step that ran after the build host was chosen. A Tailscale login link (86) prints the
# stop text and the /host-auth page, as the host choice does (build-hosts.sh); any other status exits unchanged.
remote_run_exit_step() {
  local status=$1
  if (( status == REMOTE_RUN_TAILSCALE_STATUS )); then
    remote_run_stop_text "build host $REMOTE_RUN_HOST: $REMOTE_RUN_TAILSCALE_REASON."
    remote_run_host_auth_text
  fi
  exit "$status"
}

# Runs $1 on REMOTE_RUN_HOST and captures its output in REMOTE_RUN_OUTPUT. The command's standard input is the file $2
# when one is given, which carries a call's batch without an argument-length limit; otherwise it is empty.
remote_run_capture() {
  local remote_command=$1 input=${2-/dev/null} output status
  status=0
  output=$("$REMOTE_RUN_SCRIPT_DIR/ssh-guard.pl" --server-alive 3 "$REMOTE_RUN_HOST" "$remote_command" <"$input") \
    || status=$?
  REMOTE_RUN_OUTPUT=$output
  if (( status == REMOTE_RUN_TAILSCALE_STATUS )); then
    printf '%s\n' "$output" >&2
  fi
  return "$status"
}

remote_run_stream() {
  local remote_command=$1
  "$REMOTE_RUN_SCRIPT_DIR/ssh-guard.pl" --server-alive 3 "$REMOTE_RUN_HOST" "$remote_command"
}

# The remote toolchain check runs perl as well: remote-exec.pl is perl.
remote_run_toolchain_preflight() {
  local status base
  base=$(remote_run_base_path)
  if remote_run_capture "set -e; base=\"$base\"; export CARGO_HOME=\"\$base/cargo\" RUSTUP_HOME=\"\$base/rustup\" UV_PYTHON_INSTALL_DIR=\"\$base/python\" UV_CACHE_DIR=\"\$base/cache/uv\" PATH=\"\$base/node/bin:\$base/bin:\$base/cargo/bin:\$HOME/.local/bin:\$PATH\"; for tool in node npm cargo rustc rsync git flock nice perl base64 sha256sum mktemp; do command -v \"\$tool\" >/dev/null || { echo \"missing build host tool: \$tool\" >&2; exit 2; }; done; test -x \"\$base/node/bin/node\"; test -x \"\$base/bin/uv\"; test -x \"\$base/cargo/bin/rustc\"; test -d \"\$base/rustup/toolchains\"; test -d \"\$base/python\"; test -d \"\$base/slots\""; then
    :
  else
    status=$?
    if (( status == REMOTE_RUN_TAILSCALE_STATUS )); then
      return "$status"
    fi
    printf 'preflight: the build host needs node, npm, cargo, uv, rsync, git, flock, nice, perl, base64, sha256sum, mktemp, and rustc; run setup.sh\n' >&2
    if [[ -n "$REMOTE_RUN_OUTPUT" ]]; then
      printf '%s\n' "$REMOTE_RUN_OUTPUT" >&2
    fi
    return 2
  fi
}

remote_run_python_preflight() {
  local version=$1 minor remote_command remote_line remote_version status base
  base=$(remote_run_base_path)
  minor=${version%.*}
  remote_command="base=\"$base\"; export CARGO_HOME=\"\$base/cargo\" RUSTUP_HOME=\"\$base/rustup\" PATH=\"\$base/bin:\$base/cargo/bin:\$HOME/.local/bin:\$PATH\" UV_PYTHON_INSTALL_DIR=\"\$base/python\" UV_CACHE_DIR=\"\$base/cache/uv\"; python_path=\$(\"\$base/bin/uv\" python find '$minor') && \"\$python_path\" --version"
  if remote_run_capture "$remote_command"; then
    remote_line=$REMOTE_RUN_OUTPUT
  else
    status=$?
    if (( status == REMOTE_RUN_TAILSCALE_STATUS )); then
      return "$status"
    fi
    printf 'preflight: Python version mismatch: the local project is Python %s; the build host uv has no Python %s.x interpreter\n' \
      "$version" "$minor" >&2
    if [[ -n "$REMOTE_RUN_OUTPUT" ]]; then
      printf '%s\n' "$REMOTE_RUN_OUTPUT" >&2
    fi
    return 2
  fi
  if [[ ! "$remote_line" =~ ^Python[[:space:]](3\.[0-9]+\.[0-9]+)$ ]]; then
    printf 'preflight: Python version mismatch: the local project is Python %s; the build host uv returned %q\n' \
      "$version" "$remote_line" >&2
    return 2
  fi
  remote_version=${BASH_REMATCH[1]}
  if [[ "$remote_version" != "$version" ]]; then
    printf 'preflight: Python version mismatch: the local project is Python %s; the build host uv is Python %s\n' \
      "$version" "$remote_version" >&2
    return 2
  fi
}

# Ask the build host for the synced tree's paths, and turn the ones the local tree ignores into
# rsync filter rules, so the sync's delete cannot remove a remote path the upload does not carry.
# The rules go to rules_file, which the caller passes to rsync as a merge file. The rules whose path holds a line break
# come back in REMOTE_RUN_IGNORED_FILTERS, as --filter arguments.
remote_run_collect_ignored_filters() {
  local root=$1 tree_name=$2 rules_file=$3 remote_paths_command remote_paths_b64 filter_args_b64 status base
  base=$(remote_run_base_path)
  remote_paths_command="set -euo pipefail; tree=\"\$HOME/$REMOTE_RUN_REMOTE_BASE/trees/$tree_name\"; if [[ -d \"\$tree\" ]]; then find \"\$tree\" -mindepth 1 \\( -path \"\$tree/.git\" -o -path \"\$tree/.venv\" -o -path \"\$tree/rust/target\" -o -name __pycache__ \\) -prune -o -type d -printf '%P/\\0' -o -printf '%P\\0'; if [[ -e \"\$tree/.git\" ]]; then git -C \"\$tree\" ls-files --others --ignored --exclude-per-directory=.gitignore -z -- . ':(exclude).venv' ':(exclude)rust/target' ':(exclude,glob)**/__pycache__/**' | sed -z 's|^|/|'; fi; fi | base64 -w0"
  if remote_run_capture "$remote_paths_command"; then
    remote_paths_b64=$REMOTE_RUN_OUTPUT
  else
    status=$?
    if (( status == REMOTE_RUN_TAILSCALE_STATUS )); then
      return "$status"
    fi
    printf 'sync: cannot list build host paths for ignore protection (status %s): %s\n' \
      "$status" "$REMOTE_RUN_OUTPUT" >&2
    return "$status"
  fi

  if filter_args_b64=$(printf '%s' "$remote_paths_b64" | base64 -d | \
    perl "$REMOTE_RUN_SCRIPT_DIR/git-ignore-filters.pl" "$root" "$rules_file" | base64 -w0); then
    :
  else
    status=$?
    printf 'sync: cannot build ignored-file protection rules (status %s)\n' "$status" >&2
    return "$status"
  fi
  mapfile -d '' -t REMOTE_RUN_IGNORED_FILTERS < <(printf '%s' "$filter_args_b64" | base64 -d)
}

# Runs rsync with its stderr captured too: the login link that ssh-guard prints goes to rsync's stderr, and rsync itself
# exits 12 when its remote shell stops, so the link is the only sign of a login. A link or status 86 returns 86.
remote_run_rsync_capture() {
  local output status
  status=0
  output=$(rsync "$@" 2>&1) || status=$?
  if (( status == REMOTE_RUN_TAILSCALE_STATUS )) || [[ "$output" == *'Tailscale SSH approval is required at '* ]]; then
    printf '%s\n' "$output" >&2
    return "$REMOTE_RUN_TAILSCALE_STATUS"
  fi
  if [[ -n "$output" ]]; then
    printf '%s\n' "$output" >&2
  fi
  return "$status"
}

# The remote-exec.pl that runs the command is this checkout's copy, with its modules remote-exec.room.pl (make-room),
# remote-exec.sweep.pl (sweep), remote-exec.namespace.pl (PID namespace) and remote-exec.limit.pl (memory limit). Every
# run syncs the five to the remote base under names that carry one content hash of the set, and the command runs that
# program. A run from another checkout writes its copy under its own name. Concurrent runs therefore never swap each
# other's copy, and a branch's runner change takes effect for that branch without a setup pass.
remote_run_refresh_remote_exec() {
  local status digest file
  digest=$(cat "$REMOTE_RUN_SCRIPT_DIR/remote-exec.pl" "$REMOTE_RUN_SCRIPT_DIR/remote-exec.room.pl" \
    "$REMOTE_RUN_SCRIPT_DIR/remote-exec.sweep.pl" "$REMOTE_RUN_SCRIPT_DIR/remote-exec.namespace.pl" \
    "$REMOTE_RUN_SCRIPT_DIR/remote-exec.limit.pl" | sha256sum)
  REMOTE_RUN_EXEC_NAME="remote-exec-${digest:0:16}.pl"
  for file in remote-exec.pl remote-exec.room.pl remote-exec.sweep.pl remote-exec.namespace.pl remote-exec.limit.pl; do
    if remote_run_rsync_capture --archive --checksum --rsh "$REMOTE_RUN_RSYNC_RSH" \
      "$REMOTE_RUN_SCRIPT_DIR/$file" \
      "$REMOTE_RUN_HOST:~/$REMOTE_RUN_REMOTE_BASE/remote-exec-${digest:0:16}${file#remote-exec}"; then
      :
    else
      status=$?
      if (( status == REMOTE_RUN_TAILSCALE_STATUS )); then
        return "$status"
      fi
      printf 'setup: the %s sync failed (status %s)\n' "$file" "$status" >&2
      return "$status"
    fi
  done
}

# A shell command for the build host that ends the run tagged REMOTE_RUN_ID and returns once its tree lock is free.
# Killing the local ssh does not end it: Tailscale SSH keeps the command's output channel open, so remote-exec.pl sees
# no hang-up and the command would hold the lock and its build slot until it finished. The wait outlasts
# remote-exec.pl's own stop wait.
remote_run_stop_command() {
  local lock_path=$1
  printf 'for e in /proc/[0-9]*/environ; do if grep -qzxF REMOTE_RUN_ID=%s "$e" 2>/dev/null; then p=${e%%/environ}; kill -TERM "${p#/proc/}" 2>/dev/null; fi; done; flock -w 15 "%s" true' \
    "$REMOTE_RUN_ID" "$lock_path"
}
remote_run_remote_payload() {
  local remote_root=$1 relative_dir=$2 python_version=$3
  shift 3
  printf '%s\0' "$remote_root" "$relative_dir" "$python_version" "$@" | base64 -w0
}

remote_run_remote_command() {
  local payload=$1 tree_path=$2 prelude browser_assignment
  # ssh does not forward the local environment, so the command names each variable the build host needs: the base here,
  # and the Chrome variables, which browser.sh assigns or resolves on the build host.
  prelude=$(remote_run_browser_prelude)
  browser_assignment=$(remote_run_browser_assignments)
  # Every build runs at nice 19 on every listed host, which other users share, so their processes get the CPU first.
  printf '%sREMOTE_RUN_NICE=19 REMOTE_RUN_ID=%s %sREMOTE_RUN_REMOTE_BASE="%s" exec "%s/%s" --run-tree "%s" "%s"' \
    "$prelude" "$REMOTE_RUN_ID" "$browser_assignment" "$REMOTE_RUN_REMOTE_BASE" "$(remote_run_base_path)" \
    "$REMOTE_RUN_EXEC_NAME" "$tree_path" "$payload"
}

# The origin of this upload: the caller's HEAD commit and its tree, read from the caller's clone. Only a git worktree
# has one, and an unborn HEAD has none, so both stay empty there. Sets REMOTE_RUN_ORIGIN_COMMIT and
# REMOTE_RUN_ORIGIN_TREE.
remote_run_read_origin() {
  REMOTE_RUN_ORIGIN_COMMIT=
  REMOTE_RUN_ORIGIN_TREE=
  if [[ $REMOTE_RUN_SYNC_MODE == worktree ]] \
    && REMOTE_RUN_ORIGIN_COMMIT=$(git -C "$REMOTE_RUN_WORKTREE_ROOT" rev-parse --verify --quiet 'HEAD^{commit}'); then
    REMOTE_RUN_ORIGIN_TREE=$(git -C "$REMOTE_RUN_WORKTREE_ROOT" rev-parse 'HEAD^{tree}')
  fi
}

# The remote shell command that records this upload's origin in the synced repository's git config, as
# remote-run.originCommit and remote-run.originTree. An upload with no origin clears both keys, so a record from an
# earlier sync of the same tree never names a commit that this sync did not come from. The bench host's identity check
# (dev/poor-network/harness-identity.mjs) reads the two keys.
remote_run_origin_command() {
  if [[ -n $REMOTE_RUN_ORIGIN_COMMIT ]]; then
    printf 'git config remote-run.originCommit %s && git config remote-run.originTree %s' \
      "$REMOTE_RUN_ORIGIN_COMMIT" "$REMOTE_RUN_ORIGIN_TREE"
  else
    printf '%s; %s' \
      'git config --unset-all remote-run.originCommit || [[ $? -eq 5 ]]' \
      'git config --unset-all remote-run.originTree || [[ $? -eq 5 ]]'
  fi
}

remote_run_owner_record_query() {
  local owner_path=$1
  printf 'if [[ -e "%s" || -L "%s" ]]; then
  if [[ -f "%s" && ! -L "%s" ]]; then cat -- "%s";
  else echo "tree owner record is not a regular file" >&2; exit 2; fi
else printf "__NO_LOCAL_ROOT_RECORD__"; fi' \
    "$owner_path" "$owner_path" "$owner_path" "$owner_path" "$owner_path"
}

# The local root travels base64-encoded, so no path character reaches the remote shell's quoting.
remote_run_claim_tree_command() {
  local caller_host=$1 tree_path=$2 encoded_root=$3
  printf 'REMOTE_RUN_REMOTE_BASE="%s" exec "%s/%s" --claim-tree "%s" "%s" "%s"' \
    "$REMOTE_RUN_REMOTE_BASE" "$(remote_run_base_path)" "$REMOTE_RUN_EXEC_NAME" "$caller_host" "$tree_path" \
    "$encoded_root"
}

remote_run_protection_form_command() {
  printf 'exec "%s/%s" --protection-form' "$(remote_run_base_path)" "$REMOTE_RUN_EXEC_NAME"
}

remote_run_check_tree_command() {
  local caller_host=$1 tree_path=$2 encoded_root=$3
  printf 'REMOTE_RUN_REMOTE_BASE="%s" exec "%s/%s" --check-tree "%s" "%s" "%s"' \
    "$REMOTE_RUN_REMOTE_BASE" "$(remote_run_base_path)" "$REMOTE_RUN_EXEC_NAME" \
    "$caller_host" "$tree_path" "$encoded_root"
}
