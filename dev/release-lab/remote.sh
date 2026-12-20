#!/usr/bin/env bash
# The release lab's caller entry: resolve the probe endpoint on this host, stage its key on the pinned build host,
# and run the measurement there through dev/remote-run.
#
#   dev/release-lab/remote.sh --prepare --to <commit>
#   dev/release-lab/remote.sh --from <commit> --to <commit> --flow-ref <commit> --runs N --readers K
#   dev/release-lab/remote.sh --mode starts --to <commit> [--flow-ref <commit>] --runs 3 --readers 0,1,4,8
#   dev/release-lab/remote.sh --teardown
#
# The build host pin is REMOTE_RUN_BUILD_HOST with ENABLE_BUILD_HOST_FAILOVER=0. RELEASE_LAB_DIR is a path on that
# host. The probe endpoint is read here because the read only asks the live server for configuration; the model calls
# themselves run on the build host. RELEASE_LAB_KEY_FILE is read only by --prepare: its bytes go to the pinned host on
# ssh stdin, never through a command line, and the source file stays untouched.
set -euo pipefail
umask 077

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)
REPO_TREE=$(cd -- "$SCRIPT_DIR/../.." && pwd -P)
# shellcheck source=dev/release-lab/pin.sh
source "$SCRIPT_DIR/pin.sh"

fail() {
  printf 'release-lab-remote: %s\n' "$1" >&2
  exit 2
}

usage() {
  awk 'NR > 1 && /^set -/ { exit } NR > 1 { sub(/^# ?/, ""); print }' "${BASH_SOURCE[0]}"
}

action=run
for argument in "$@"; do
  case $argument in
    --prepare) action=prepare ;;
    --teardown) action=teardown ;;
    -h | --help)
      usage
      exit 0
      ;;
  esac
done

release_lab_require_pinned_host || exit $?

[[ -n ${RELEASE_LAB_DIR:-} ]] || fail 'RELEASE_LAB_DIR is unset; name an absolute path on the pinned build host'
[[ $RELEASE_LAB_DIR == /* ]] || fail "RELEASE_LAB_DIR is an absolute path on the pinned build host: $RELEASE_LAB_DIR"
[[ $RELEASE_LAB_DIR != / ]] || fail 'RELEASE_LAB_DIR names a directory of its own'
REMOTE_KEY_FILE=$RELEASE_LAB_DIR/probe.key

# probe_member: the first endpoint member of backends.calls.probe, read on the caller. The call target may be a pool
# whose current resolved member has no endpoint; endpoint-option follows the same member order as the release trial and
# returns the first member that does. The answer holds no key. The whole member record travels: the stand-in then runs
# the same type, model, endpoint, credential name, window and request options as the probe member.
probe_member() {
  command -v charliebot > /dev/null || fail 'charliebot is on PATH for the probe endpoint read'
  command -v jq > /dev/null || fail 'jq is on PATH for the probe endpoint answer'
  local home answer
  home=${CHARLIEBOT_HOME:-$HOME/.charliebot}
  if ! answer=$(CHARLIEBOT_HOME="$home" charliebot release-helper endpoint-option "$home" probe 2>&1); then
    printf '%s\n' "$answer" >&2
    fail 'the live server names no endpoint member for backends.calls.probe'
  fi
  jq -e '.option as $o | ($o | type) == "object" and
    (["id","type","model","api_base","credential"] | map($o[.] | type == "string" and length > 0) | all)' \
    <<< "$answer" > /dev/null || fail 'the probe endpoint member is incomplete: id, type, model, api_base, credential'
  PROBE_OPTION=$(jq -c '.option' <<< "$answer")
}

# stage_key: copy the key file's bytes to the pinned build host on ssh stdin. The path travels as a shell-quoted
# literal, as dev/improve/live-sample.sh's key forwarding does; the key itself never becomes a command argument.
stage_key() {
  [[ -f $RELEASE_LAB_KEY_FILE ]] || fail "the model key file exists: $RELEASE_LAB_KEY_FILE"
  [[ $(stat -c %a "$RELEASE_LAB_KEY_FILE") == 600 ]] \
    || fail "the model key file is user-readable only (mode 600): $RELEASE_LAB_KEY_FILE"
  [[ -s $RELEASE_LAB_KEY_FILE ]] || fail "the model key file is not empty: $RELEASE_LAB_KEY_FILE"
  local remote_command status=0
  printf -v remote_command \
    'umask 077 && mkdir -p -- %q && chmod 700 -- %q && rm -f -- %q && cat > %q && chmod 600 -- %q' \
    "$RELEASE_LAB_DIR" "$RELEASE_LAB_DIR" "$REMOTE_KEY_FILE" "$REMOTE_KEY_FILE" "$REMOTE_KEY_FILE"
  "$REPO_TREE/dev/remote-run/ssh-guard.pl" --server-alive 3 "$REMOTE_RUN_BUILD_HOST" "$remote_command" \
    < "$RELEASE_LAB_KEY_FILE" || status=$?
  if (( status != 0 )); then
    printf 'release-lab-remote: the model key did not reach the execution host (status %s)\n' "$status" >&2
    exit "$status"
  fi
}

if [[ $action != teardown ]]; then
  probe_member
fi
if [[ $action == prepare ]]; then
  [[ -n ${RELEASE_LAB_KEY_FILE:-} ]] || fail 'RELEASE_LAB_KEY_FILE is unset; --prepare stages that file'
  [[ $RELEASE_LAB_KEY_FILE == /* ]] || fail "RELEASE_LAB_KEY_FILE is an absolute path: $RELEASE_LAB_KEY_FILE"
  stage_key
fi

remote_command=(
  env
  "ENABLE_RELEASE_LAB_SERVER_LIFECYCLE=1"
  "RELEASE_LAB_DIR=$RELEASE_LAB_DIR"
  "RELEASE_LAB_KEY_FILE=$REMOTE_KEY_FILE"
)
if [[ $action != teardown ]]; then
  remote_command+=("RELEASE_LAB_PROBE_OPTION=$PROBE_OPTION")
fi

# ssh does not forward the caller's environment, so every lab setting the execution side reads is named explicitly.
optional_variables=(
  RELEASE_LAB_REPO_URL
  RELEASE_LAB_PORT
  RELEASE_LAB_TMUX_SOCKET
  RELEASE_LAB_SCOPE_MEMORY
  RELEASE_LAB_READER_SECONDS
  RELEASE_LAB_READER_SLEEP_MS
  RELEASE_LAB_KEEP
  RELEASE_LAB_CPU_WEIGHT
  RELEASE_LAB_IO_WEIGHT
  RELEASE_LAB_GUARD
  RELEASE_LAB_TRIAL_PORT_MIN
  RELEASE_LAB_TRIAL_PORT_MAX
  RELEASE_LAB_REHEARSAL_PORT_MIN
  RELEASE_LAB_REHEARSAL_PORT_MAX
  CHARLIEBOT_SYSTEMD_USER_DIR
)
for name in "${optional_variables[@]}"; do
  if [[ -v $name ]]; then
    remote_command+=("$name=${!name}")
  fi
done
remote_command+=(./dev/release-lab/run.sh "$@")

(
  cd "$REPO_TREE"
  export REMOTE_RUN_BUILD_HOST ENABLE_BUILD_HOST_FAILOVER
  # Nothing follows the runner, so exec hands it the subshell.
  exec dev/remote-run/run.sh "${remote_command[@]}"
)
