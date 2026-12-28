# The kit's git traffic with a remote: the transport limits, and the retry of a read whose connection failed or stalled.
# Sourced, not run: this file defines values and functions and runs nothing.
#
#   git_limits_export   export the limits, for every git that this shell starts later: pushes and merges, which are
#                       never retried
#   git_read <git args> run one read (ls-remote, fetch, clone) under the limits, at most GIT_READ_TRIES times
#
# ssh gets the connect timeout of remote-launch.sh and the keepalive of the agent ssh guard, and an https transfer that
# moves under 1000 bytes a second for 60 seconds ends.

GIT_REMOTE_SSH='ssh -o BatchMode=yes -o ConnectTimeout=10 -o ServerAliveInterval=15 -o ServerAliveCountMax=3'
GIT_READ_TRIES=3
GIT_READ_PAUSE_SECONDS=2
# What ssh and git's https transport print for a connection that failed or stalled. A refused login, a missing
# repository and a missing ref print none of these, and neither does a read of a local path, so none of them is retried.
_GIT_CONNECTION_FAILURE_RE='ssh: connect to host |ssh: Could not resolve hostname |Connection timed out|Operation timed out'
_GIT_CONNECTION_FAILURE_RE+='|Timeout, server .* not responding|Connection (closed|reset) by |Connection to .* closed by '
_GIT_CONNECTION_FAILURE_RE+='|client_loop: send disconnect|kex_exchange_identification'
_GIT_CONNECTION_FAILURE_RE+="|unable to access '.*(Could not resolve host|Failed to connect|Operation too slow|Empty reply"
_GIT_CONNECTION_FAILURE_RE+='|Connection was reset|Recv failure|SSL_ERROR_SYSCALL|timed out)'

git_limits_export() {
  export GIT_SSH_COMMAND=$GIT_REMOTE_SSH GIT_HTTP_LOW_SPEED_LIMIT=1000 GIT_HTTP_LOW_SPEED_TIME=60
}

# git_read <git args>: `git <git args>` under the limits. git's stdout passes through, and its stderr and exit status are
# those of the last try. After the last try of a connection failure, one more stderr line repeats git's error.
git_read() {
  git_read_until 0 "$@"
}

# The deadline uses Bash SECONDS. Zero leaves the transport limits in charge.
git_read_until() {
  local deadline=$1 try errors= status=124 remaining
  shift
  local -a prefix=()
  for (( try = 1; ; try++ )); do
    if (( deadline )); then
      remaining=$(( deadline - SECONDS ))
      (( remaining > 0 )) || break
      prefix=(timeout -k 2 "$remaining")
    fi
    status=0
    { errors=$(git_limits_export; "${prefix[@]}" git "$@" 2>&1 1>&3 3>&-) || status=$?; } 3>&1
    if (( status == 0 )) || ! [[ $errors =~ $_GIT_CONNECTION_FAILURE_RE ]] || (( try == GIT_READ_TRIES )); then
      break
    fi
    (( ! deadline || SECONDS + GIT_READ_PAUSE_SECONDS < deadline )) || break
    sleep "$GIT_READ_PAUSE_SECONDS"
  done
  [[ -z $errors ]] || printf '%s\n' "$errors" >&2
  if (( status != 0 && try > 1 )); then
    printf 'git read failed after %s tries; last git error: %s\n' "$try" "${errors//$'\n'/ }" >&2
  fi
  return "$status"
}
