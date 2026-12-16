# The request that a check makes to the server. scripts/switch-server.sh sources this file; check_api calls the script's
# api, check_clock, check_sleep and check_log.

# check_api END METHOD PATH BODY: makes a check's request with the time left before END as its curl timeout. An
# unanswered request (000) is retried until END, so a server busy after boot has the check's whole time limit
# to answer.
check_api() {
  local end=$1 method=$2 path=$3 body=$4 remaining_us timeout_s logged=0
  while :; do
    remaining_us=$((end - $(check_clock)))
    if [ "$remaining_us" -le 0 ]; then
      API_STATUS=000
      return 0
    fi
    printf -v timeout_s '%d.%06d' "$((remaining_us / 1000000))" "$((remaining_us % 1000000))"
    api "$method" "$path" "$body" "$timeout_s"
    [ "$API_STATUS" = 000 ] || return 0
    [ "$logged" = 1 ] || check_log "$method $path got no answer; retrying until the check's time limit"
    logged=1
    check_sleep "$end"
  done
}
