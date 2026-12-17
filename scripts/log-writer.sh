#!/usr/bin/env bash
# The writer behind the server's output: start-server.sh pipes the server's stdout and stderr into it. Each line goes to
# the console (stdout) and is appended to LOG.
#
# An append that fails, such as one on a full disk, drops its line; the console copy goes on, and each later line tries
# the file again. The first append that succeeds after a failure writes a marker line first: it names the time of the
# first failed write and the count of dropped lines. A failed append returns at once, so the server's pipe never fills
# while the disk is full.
#
# SIGINT is ignored: Ctrl-C reaches the whole foreground group, and the writer must outlive it to record the server's
# shutdown lines. The writer ends at EOF. SIGXFSZ is ignored too, so a file-size limit fails an append as a full disk
# does instead of ending the writer.
#
# Usage: log-writer.sh LOG
set -u

trap '' INT XFSZ

if [ "$#" -ne 1 ]; then
  echo "usage: log-writer.sh LOG" >&2
  exit 2
fi
LOG="$1"

dropped=0
failed_at=""
while IFS= read -r line || [ -n "$line" ]; do
  if [ "$dropped" -eq 0 ]; then
    if ! { printf '%s\n' "$line"; } 2>/dev/null >> "$LOG"; then
      printf -v failed_at '%(%Y-%m-%d %H:%M:%S)T' -1
      dropped=1
      echo "log-writer: append to $LOG failed at $failed_at; lines are dropped until an append succeeds" >&2
    fi
  else
    printf -v now '%(%Y-%m-%d %H:%M:%S)T' -1
    marker="$now log-writer: $dropped lines dropped since the first failed write at $failed_at"
    # The marker starts on a line of its own: a failed append can leave a line partly written, with no newline.
    if { printf '\n%s\n%s\n' "$marker" "$line"; } 2>/dev/null >> "$LOG"; then
      echo "$marker" >&2
      dropped=0
    else
      dropped=$((dropped + 1))
    fi
  fi
  printf '%s\n' "$line"
done

if [ "$dropped" -gt 0 ]; then
  echo "log-writer: $dropped lines were dropped from $LOG since $failed_at; no append has succeeded since" >&2
fi
exit 0
