# The live runs a switch records in its `.runs` file: scripts/switch-server.sh sources this file, as it sources
# scripts/switch/config.sh. It reads the switch's globals (HOME_DIR, OLD_IMPL, RUNS_FILE, BLOCKERS) and calls its
# home_helper, helper and log. The line filter is `switch-helper runs-missing`.

# record_live_runs: the second read, made right before the old server's SIGTERM. It scans the live runs again and
# appends each run the runs file does not hold yet, in the scan's format, so the file holds every run live when the old
# server stops. The scan reads the builds' declarations before it lists the home, so the listing is the last slow step
# before the stop: a run that starts during the declarations' reads is listed. The log names each live run the scan
# reads and each run it adds. It leaves the refusals in BLOCKERS, as scan_home does, and returns 1 when the scan cannot
# be read.
record_live_runs() {
  local scan missing run_id
  scan="$(home_helper scan "$OLD_IMPL")" || return 1
  missing="$(helper runs-missing "$RUNS_FILE" <<< "$scan")" || return 1
  BLOCKERS="$(awk -F'\t' '$1 == "block" { print $2 }' <<< "$scan")"
  while IFS= read -r run_id; do
    log "re-scan read live run $run_id"
  done < <(awk -F'\t' '$1 == "live" { print $3 }' <<< "$scan")
  if [ -n "$missing" ]; then
    printf '%s\n' "$missing" >> "$RUNS_FILE" || return 1
  fi
  while IFS= read -r run_id; do
    log "re-scan added live run $run_id to $RUNS_FILE"
  done < <(awk -F'\t' 'NF { print $3 }' <<< "$missing")
  log "recorded $(grep -c . <<< "$missing") live run(s) that started after the first read, in $RUNS_FILE"
}

