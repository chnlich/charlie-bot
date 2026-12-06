# Record the review order and end state for review-run.sh.

#######################################
# Print the next review order.
# Globals:
#   None.
# Arguments:
#   Evidence directory.
# Outputs:
#   Writes the next integer to stdout.
# Returns:
#   0.
#######################################
review_order() {
  local record count=0
  for record in "$1"/review-[0-9]*.status "$1"/review-[0-9]*-ended.txt; do
    if [[ -e $record ]]; then
      if [[ $record == *-ended.txt ]] && [[ -e ${record%-ended.txt}.status ]]; then
        continue
      fi
      count=$(( count + 1 ))
    fi
  done
  printf '%s\n' "$(( count + 1 ))"
}

#######################################
# Print the current time in UTC.
# Globals:
#   None.
# Arguments:
#   None.
# Outputs:
#   Writes the timestamp to stdout.
# Returns:
#   0.
#######################################
utc_now() {
  date -u '+%Y-%m-%dT%H:%M:%SZ'
}

#######################################
# Record the run form's exit status and end time.
# Globals:
#   None.
# Arguments:
#   Scratch directory and exit status.
# Outputs:
#   None.
# Returns:
#   0 when written, non-zero on a write failure.
#######################################
record_job_exit() {
  local scratch=$1 exit_status=$2 end
  end=$(utc_now) || return
  printf 'exit_status=%s\nend=%s\n' "$exit_status" "$end" \
    >"$scratch/job.exit.partial" || return
  mv -f -- "$scratch/job.exit.partial" "$scratch/job.exit" || return
}

#######################################
# Write and print the record of a review that ended without review.status.
# Globals:
#   None.
# Arguments:
#   Scratch directory and evidence directory.
# Outputs:
#   Writes the ended record's path to stdout.
# Returns:
#   0 when the record exists or was written.
#######################################
record_job_end() {
  local scratch=$1 evidence=$2
  local order head started keeper end cause record log i
  local exit_status=unknown
  order=$(sed -n 's/^order=//p' "$scratch/review.start") || return
  head=$(sed -n 's/^head=//p' "$scratch/review.start") || return
  started=$(sed -n 's/^started=//p' "$scratch/review.start") || return
  record=$evidence/review-$order-ended.txt
  if [[ -e $record ]]; then
    printf '%s\n' "$record"
    return 0
  fi
  keeper=$(<"$scratch/keeper.pid") || return
  # Stop polling when job.exit appears or the keeper ends.
  for (( i = 0; i < 50; i++ )); do
    [[ -e $scratch/job.exit ]] && break
    kill -0 "$keeper" 2>/dev/null || break
    sleep 0.1
  done
  if [[ -e $scratch/job.exit ]]; then
    exit_status=$(sed -n 's/^exit_status=//p' "$scratch/job.exit") || return
    end=$(sed -n 's/^end=//p' "$scratch/job.exit") || return
    if (( exit_status > 128 )); then
      cause="killed by SIG$(kill -l $(( exit_status - 128 )))"
    else
      cause="exited $exit_status without writing review.status"
    fi
  else
    end=$(utc_now) || return
    cause='the keeper ended with the review and wrote no exit status'
  fi
  log=$evidence/review-$order-review.log
  cp -- "$scratch/review.log" "$log" || return
  if ! cat >"$record.partial" <<EOF
review=$order
head=$head
start=$started
end=$end
exit_status=$exit_status
cause=$cause
EOF
  then
    return 1
  fi
  mv -f -- "$record.partial" "$record" || return
  printf '%s\n' "$record"
}
