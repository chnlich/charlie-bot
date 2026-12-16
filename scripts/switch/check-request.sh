# The request that a check makes to the server. scripts/switch-server.sh sources this file; check_api calls the script's
# api, check_clock, check_sleep and check_log.

# api_failure_note: for a log line, the curl exit status and error text of the last api request, when that request got
# no answer (000). Any other status gives an empty note.
api_failure_note() {
  [ "$API_STATUS" = 000 ] || return 0
  printf ' (curl exit %s: %s)' "$API_CURL_EXIT" "$API_CURL_ERROR"
}

# check_api END METHOD PATH BODY: makes a check's request with the time left before END as its curl timeout. An
# unanswered request (000) is retried until END, so a server busy after boot has the time limit to answer. The first
# unanswered request logs curl's exit status and error text. 000 comes back only when END passed before an answer.
# When END passed before the first request, no request is sent, the log says that the wait ended, and check_api
# returns 2. A request that was sent returns 0, with its status or 000.
check_api() {
  local end=$1 method=$2 path=$3 body=$4 remaining_us timeout_s logged=0 reason
  while :; do
    remaining_us=$((end - $(check_clock)))
    if [ "$remaining_us" -le 0 ]; then
      API_STATUS=000
      if [ "$logged" = 0 ]; then
        check_log "$method $path: the wait ended, no request sent"
        return 2
      fi
      return 0
    fi
    printf -v timeout_s '%d.%06d' "$((remaining_us / 1000000))" "$((remaining_us % 1000000))"
    api "$method" "$path" "$body" "$timeout_s"
    [ "$API_STATUS" = 000 ] || return 0
    if [ "$logged" = 0 ]; then
      reason="got no answer$(api_failure_note)"
      check_log "$method $path $reason; retrying until the request's time limit"
    fi
    logged=1
    check_sleep "$end"
  done
}
