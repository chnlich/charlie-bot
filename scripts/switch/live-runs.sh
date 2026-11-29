# The live runs a switch records in its `.runs` file: scripts/switch-server.sh sources this file, as it sources
# scripts/switch/prior-record.sh. runs_missing_from prints what it finds and nothing else. record_live_runs reads the
# switch's globals (HOME_DIR, OLD_IMPL, RUNS_FILE, BLOCKERS) and calls its home_helper and log.
#
#   runs_missing_from RUNS_FILE SCAN   the live lines of SCAN whose run RUNS_FILE does not hold yet
#   record_live_runs                   the second read before the old server's SIGTERM; see its comment

# runs_missing_from RUNS_FILE SCAN: the `live` lines of SCAN, a home scan's output, whose run RUNS_FILE does not hold,
# each as the scan wrote it. A run is named by its id, the third tab-separated field, which check A and the readback
# read too. Prints nothing when RUNS_FILE holds every live run; status 1 when RUNS_FILE cannot be read.
runs_missing_from() {
  local known
  known="$(cut -f3 "$1")" || return 1
  awk -F'\t' -v known="$known" '
    BEGIN { n = split(known, ids, "\n"); for (i = 1; i <= n; i++) seen[ids[i]] = 1 }
    $1 == "live" && !($3 in seen) { print; seen[$3] = 1 }
  ' <<< "$2"
}

# record_live_runs: the second read, made right before the old server's SIGTERM. It scans the live runs again and
# appends each run the runs file does not hold yet, in the scan's format, so the file holds every run live when the old
# server stops. The scan reads the builds' declarations before it lists the home, so the listing is the last slow step
# before the stop: a run that starts during the declarations' reads is listed. The listing reads every run record, about
# 2 s on the agent box. A run that starts during it, in a session the listing has passed or after the session list was
# taken, is not in the file. The log names each live run the scan reads and each run it adds. It leaves the refusals in
# BLOCKERS, as scan_home does, and returns 1 when the scan cannot be read.
record_live_runs() {
  local scan missing run_id
  scan="$(home_helper scan "$OLD_IMPL")" || return 1
  missing="$(runs_missing_from "$RUNS_FILE" "$scan")" || return 1
  BLOCKERS="$(awk -F'\t' '$1 == "block" { print $2 }' <<<"$scan")"
  while IFS= read -r run_id; do
    log "re-scan read live run $run_id"
  done < <(awk -F'\t' '$1 == "live" { print $3 }' <<<"$scan")
  if [ -n "$missing" ]; then
    printf '%s\n' "$missing" >> "$RUNS_FILE" || return 1
  fi
  while IFS= read -r run_id; do
    log "re-scan added live run $run_id to $RUNS_FILE"
  done < <(awk -F'\t' 'NF { print $3 }' <<<"$missing")
  log "recorded $(grep -c . <<<"$missing") live run(s) that started after the first read, in $RUNS_FILE"
}
