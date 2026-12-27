#!/usr/bin/env bash
# A subscription review's login while its round runs: how a token that was renewed on the launching host reaches the
# round's host. A renewal revokes the former access token, and a review reads `review/login` of its launch when it
# starts, which can be hours after the launch. remote-launch.sh sources this file and runs review_login_watch.
# remote-runner.sh sources it for review_login_locked and review_login_remove. The watch runs this file on the host as
#   bash review-login.sh <launch directory>
# with the new access token as one line on standard input. Only the access token travels, and only on standard input.
#
# The host's write and the runner's removals of the login take one lock, the flock of the launch's review directory, so
# a write never recreates a file that the round's cleanup removed.

# The pause between two reads of the credentials file, and the bound on one delivery. Their sum stays under the minute
# within which a renewed token reaches the host.
readonly REVIEW_LOGIN_POLL_SECONDS=5
readonly REVIEW_LOGIN_SEND_SECONDS=30
# The host's exit status while the launch has no review/login to replace.
readonly REVIEW_LOGIN_ABSENT=75

# review_login_token <credentials file>: prints the file's access token when it has not expired. A renewal writes the
# file more than once, so a reader can find it half-written: that prints nothing or fails.
review_login_token() {
  jq -r '.claudeAiOauth
    | select((.accessToken | type) == "string" and (.expiresAt | type) == "number" and .expiresAt > now * 1000)
    | .accessToken' "$1" 2>/dev/null
}

# review_login_watch <credentials file> <token the host has> <host> <command>: the launcher's loop, run in the
# background with descriptor 3 closed. It uses the launcher's SSH array and STDERR_PREFIX. It ends on SIGTERM, and when
# the launcher no longer holds descriptor 3, as after a kill of the launcher.
review_login_watch() {
  local login=$1 delivered=$2 host=$3 command=$4 token status child='' failed=''
  trap 'kill "$child" 2>/dev/null || true; wait; exit 0' TERM
  while [[ -e /proc/$$/fd/3 ]]; do
    token=$(review_login_token "$login") || token=
    if [[ -n $token && $token != "$delivered" ]]; then
      printf '%s\n' "$token" \
        | timeout --kill-after=5 "$REVIEW_LOGIN_SEND_SECONDS" "${SSH[@]}" "$host" "$command" >/dev/null 2>&1 &
      child=$!
      status=0
      wait "$child" || status=$?
      if (( status == 0 )); then
        delivered=$token
        failed=
        printf '%s the renewed review login reached %s\n' "$STDERR_PREFIX" "$host" >&2
      elif (( status != REVIEW_LOGIN_ABSENT )) && [[ $failed != "$token" ]]; then
        failed=$token
        printf '%s cannot send the renewed review login to %s (status %s); trying again\n' \
          "$STDERR_PREFIX" "$host" "$status" >&2
      fi
    fi
    sleep "$REVIEW_LOGIN_POLL_SECONDS" >/dev/null 2>&1 &
    child=$!
    wait "$child" || true
  done
}

# review_login_locked <launch directory> <command...>: runs the command under the lock of the launch's review login. A
# launch without a review directory has no login to guard.
review_login_locked() {
  local review=$1/review lock='' status=0
  shift
  if [[ -d $review ]]; then
    exec {lock}<"$review"
    flock "$lock"
  fi
  "$@" || status=$?
  [[ -z $lock ]] || exec {lock}<&-
  return "$status"
}

# review_login_remove <launch directory>: removes the review login, and what a killed write of it left.
review_login_remove() {
  review_login_locked "$1" rm -f -- "$1/review/login" "$1"/review/login.*
}

# review_login_replace <launch directory>: replaces an existing review/login in one step, mode 600, with the token on
# standard input. Runs under review_login_locked.
review_login_replace() {
  local login=$1/review/login token staged
  IFS= read -r token && [[ -n $token ]] || return 1
  [[ -f $login ]] || return "$REVIEW_LOGIN_ABSENT"
  staged=$(umask 077 && mktemp -- "$login.XXXXXXXX") || return 1
  if ! { printf 'CLAUDE_CODE_OAUTH_TOKEN=%s\n' "$token" >"$staged" && mv -f -- "$staged" "$login"; }; then
    rm -f -- "$staged"
    return 1
  fi
}

if [[ ${BASH_SOURCE[0]} == "$0" ]]; then
  set -euo pipefail
  review_login_locked "$1" review_login_replace "$1"
fi
