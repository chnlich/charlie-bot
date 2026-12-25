#!/usr/bin/env bash
# Prunes the server log directory to its retention window. start-server.sh runs it before each launch creates its log,
# so the directory stays bounded across launches.
#
# Usage: server-log-retention.sh LOG_DIR
#
# A server_*.log whose last write is more than SERVER_LOG_RETAIN_DAYS days old is removed. The 14-day window covers the
# seven-day readers (the default `charliebot triage scan` and the speed metrics) with margin. A switch record
# (switch_*.log) and its .runs file follow the same window, except the newest switch record whose preflight passed:
# check_prior_switch in scripts/switch/prior-check.sh reads that record for the switch that last moved the server, so it
# stays at any age. A live-capture stage directory under live-screenshots/ (scripts/live-capture.sh) goes past the same
# window: the stages moved with the logs, so nothing else bounds them. Other entries, such as the server-latest.log
# pointer, are left alone.
set -euo pipefail

# The retention window in days. It is a constant, not a setting: changing the window is a change to this line.
SERVER_LOG_RETAIN_DAYS=14

if [ "$#" -ne 1 ]; then
  echo "usage: server-log-retention.sh LOG_DIR" >&2
  exit 2
fi
LOG_DIR="$1"
# A first launch on a new profile has no directory yet, so there is nothing to prune.
if [ ! -d "$LOG_DIR" ]; then
  exit 0
fi

# The newest switch record whose preflight passed: the record that prior_switch_log returns, found in the same order.
keep_switch=""
while IFS= read -r log; do
  if grep -Fq "switch: preflight passed: " "$log" \
    && ! grep -Fq "switch: preflight failed: disk check failed before the stop" "$log"; then
    keep_switch="$log"
    break
  fi
done < <(find "$LOG_DIR" -maxdepth 1 -name 'switch_*.log' | sort -r)

while IFS= read -r log; do
  if [ "$log" = "$keep_switch" ]; then
    continue
  fi
  echo "server-log-retention: removing $log and its run record"
  rm -f -- "${log%.log}.runs" "$log"
done < <(find "$LOG_DIR" -maxdepth 1 -type f -name 'switch_*.log' -mtime +"$SERVER_LOG_RETAIN_DAYS")

find "$LOG_DIR" -maxdepth 1 -type f -name 'server_*.log' -mtime +"$SERVER_LOG_RETAIN_DAYS" -print -delete

# A first live capture has not created live-screenshots yet, and find fails on a missing directory.
if [ -d "$LOG_DIR/live-screenshots" ]; then
  find "$LOG_DIR/live-screenshots" -mindepth 1 -maxdepth 1 -mtime +"$SERVER_LOG_RETAIN_DAYS" -print -exec rm -rf -- {} +
fi
