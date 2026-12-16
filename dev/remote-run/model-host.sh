#!/usr/bin/env bash
# Prints the first build host of remote_run.hosts whose Claude login holds an access token, and exits 0. A dev script
# that runs a real model on a build host takes its host from here, then pins dev/remote-run/run.sh to that host by
# exporting REMOTE_RUN_BUILD_HOST, so the staging calls and the runs reach the same host.
#
# The check reads the login's credential file on the host and asks whether the file names an access token: the rule the
# server applies when it decides that a login is lost. It writes nothing and makes no model call, so it shows that the
# file holds a token, not that the token still answers. A run shows that.
#
# A host is skipped with its reason when it shows a Tailscale login link (86), has no login (the credential file is
# absent or names no token), or does not answer the check in time. When no listed host has a login, the script prints
# each host it tried with its reason and exits 1.
#
# Usage: dev/remote-run/model-host.sh

set -u

SCRIPT_DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
# The remote command, run by the host's shell: the default Claude config directory's credential file names an access
# token. The pattern requires a non-empty value.
LOGIN_CHECK='grep -Eq "\"accessToken\" *: *\"[^\"]+\"" "$HOME/.claude/.credentials.json"'
# The time limit of one host's check, in seconds.
CHECK_TIMEOUT=30

listed=$(charliebot config get remote_run.hosts) \
  || { echo "model-host: cannot read remote_run.hosts from config.yaml" >&2; exit 2; }
[[ -n $listed ]] || { echo "model-host: remote_run.hosts lists no build host" >&2; exit 2; }
mapfile -t hosts <<< "$listed"

tried=()
for host in "${hosts[@]}"; do
  status=0
  timeout -k 5 "$CHECK_TIMEOUT" "$SCRIPT_DIR/ssh-guard.pl" --server-alive 3 "$host" "$LOGIN_CHECK" </dev/null \
    || status=$?
  case $status in
    0) printf '%s\n' "$host"; exit 0 ;;
    1|2) tried+=("$host (no Claude login)") ;;
    86) tried+=("$host (Tailscale login link)") ;;
    *) tried+=("$host (no answer, status $status)") ;;
  esac
done

printf 'model-host: no build host in remote_run.hosts has a Claude login with an access token. Tried: %s\n' \
  "$(IFS=', '; printf '%s' "${tried[*]}")" >&2
exit 1
