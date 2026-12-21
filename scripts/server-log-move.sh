#!/usr/bin/env bash
# Moves the server logs from the legacy /tmp directory to the profile's server log directory, once, without losing a
# line from a server that is still running.
#
# Usage: server-log-move.sh [--apply] [--from DIR] [--to DIR]
#   --from DIR  the legacy directory (default /tmp/charliebot-logs)
#   --to DIR    the server log directory (default $CHARLIEBOT_SERVER_LOG_HOME)
#
# Without --apply the script prints the plan and changes nothing. With --apply it holds the host release lock, so no
# release or switch runs during the move. It moves each server_*.log, switch_*.log and switch_*.runs file from --from to
# --to by a hard link: the old and new names are two names for one file. A server that still appends to its old name
# writes into that same file, so no line is lost. A symlink at the old name would not do: the /tmp sweep ages a link by
# its own timestamp and resolves a command line's log path to the new name, so it would remove the legacy directory
# while the server still writes. The server-latest.log pointer becomes a link to the new directory's pointer, which the
# next launch keeps current.
#
# Entries that are not server logs, such as live-screenshots, commit-msg and step-gate-*, stay in --from. The legacy
# directory is temporary: disk_sweep removes /tmp entries unchanged for 24 hours, and the old names go with it once the
# server that writes them has stopped. Readers must use --to. A name that already exists in --to stops the move before
# anything changes. --from and --to must be on one filesystem, so each hard link stays atomic.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
. "$SCRIPT_DIR/home-paths.sh"
. "$SCRIPT_DIR/release/lock.sh"

FROM=/tmp/charliebot-logs
TO="$CHARLIEBOT_SERVER_LOG_HOME"
APPLY=0
while [ "$#" -gt 0 ]; do
  case "$1" in
    --apply) APPLY=1; shift ;;
    --from) FROM="${2:?--from needs a directory}"; shift 2 ;;
    --to) TO="${2:?--to needs a directory}"; shift 2 ;;
    *) echo "usage: server-log-move.sh [--apply] [--from DIR] [--to DIR]" >&2; exit 2 ;;
  esac
done

if [ ! -d "$FROM" ]; then
  echo "server-log-move: no legacy directory at $FROM; nothing to move"
  exit 0
fi
if [ "$FROM" -ef "$TO" ]; then
  echo "server-log-move: $FROM is the server log directory; nothing to move"
  exit 0
fi

# A rerun lists the names it moved before: each is the same file as its new name, so the loop below skips it.
mapfile -t LOGS < <(find "$FROM" -maxdepth 1 -type f \
  \( -name 'server_*.log' -o -name 'switch_*.log' -o -name 'switch_*.runs' \) | sort)

if [ "$APPLY" -eq 0 ]; then
  echo "server-log-move: would move ${#LOGS[@]} records from $FROM to $TO:"
  for log in "${LOGS[@]}"; do
    echo "  $(basename "$log")"
  done
  echo "server-log-move: dry run; rerun with --apply to move them"
  exit 0
fi

release_lock_take server-log-move.sh "$(git -C "$SCRIPT_DIR/.." rev-parse HEAD)" || exit 1
trap release_lock_release EXIT

mkdir -p "$TO"
if [ "$(stat -c %d "$FROM")" != "$(stat -c %d "$TO")" ]; then
  echo "server-log-move: $FROM and $TO are on different filesystems; the moves would not be atomic" >&2
  exit 1
fi
for log in "${LOGS[@]}"; do
  name="$(basename "$log")"
  # A name that is already the same file is the hard link of an interrupted run; the loop resumes it.
  if { [ -e "$TO/$name" ] || [ -L "$TO/$name" ]; } && ! [ "$TO/$name" -ef "$log" ]; then
    echo "server-log-move: $TO/$name already exists and is not $log; nothing was moved" >&2
    exit 1
  fi
done

for log in "${LOGS[@]}"; do
  name="$(basename "$log")"
  [ -e "$TO/$name" ] || ln -- "$log" "$TO/$name"
done

# The pointer names the newest launch's log. It becomes a link to the new directory's pointer, which the launcher
# keeps current, so a reader of the old path never sees a stale log.
POINTER="$FROM/server-latest.log"
if [ -L "$POINTER" ]; then
  pointed="$TO/$(basename "$(readlink "$POINTER")")"
  if [ ! -e "$pointed" ]; then
    echo "server-log-move: the pointer names $pointed, which is not in $TO" >&2
    exit 1
  fi
  if [ ! -e "$TO/server-latest.log" ]; then
    ln -s -- "$pointed" "$TO/server-latest.log"
  fi
  ln -s -- "$TO/server-latest.log" "$FROM/.server-latest.link"
  mv -T -- "$FROM/.server-latest.link" "$POINTER"
fi

live_writers="$(pgrep -fc "log-writer.sh $FROM/" || true)"
echo "server-log-move: moved ${#LOGS[@]} records to $TO; $live_writers log writers still append through their old names"
echo "server-log-move: entries left in $FROM (not server logs):"
find "$FROM" -mindepth 1 -maxdepth 1 ! -type l ! -name 'server_*.log' ! -name 'switch_*.log' ! -name 'switch_*.runs' \
  -printf '  %f\n'
