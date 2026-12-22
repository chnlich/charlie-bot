# Shared run-kind check for the release entry points.

release_executor_refuse() {
  printf '%s: refused: %s; rule: prompts/master.md (release executor sentence) and prompts/worker.md (script-run task rule)\n' \
    "${0##*/}" "$1" >&2
  exit 1
}

# The current release CLI reads the configured address; the run token authorizes each /runs request.
release_executor_check() {
  [[ ${CHARLIEBOT_RUN_TOKEN+x} ]] || return 0

  local token=$CHARLIEBOT_RUN_TOKEN payload_b64 payload_json session_id run_id host port session_path cursor cursor_path
  local response curl_status http_status body records record_count kind
  [[ $token == *.* ]] || release_executor_refuse "CHARLIEBOT_RUN_TOKEN has no payload separator"
  payload_b64=${token%%.*}
  [[ -n $payload_b64 ]] || release_executor_refuse "CHARLIEBOT_RUN_TOKEN has an empty payload"
  [[ $payload_b64 =~ ^[A-Za-z0-9_-]+$ ]] \
    || release_executor_refuse "CHARLIEBOT_RUN_TOKEN payload is not valid base64url"
  case $((${#payload_b64} % 4)) in
    0) ;;
    2) payload_b64+="==" ;;
    3) payload_b64+="=" ;;
    1) release_executor_refuse "CHARLIEBOT_RUN_TOKEN payload has an invalid base64url length" ;;
  esac
  payload_json=$(printf '%s' "$payload_b64" | tr '_-' '/+' | base64 -d 2>/dev/null) \
    || release_executor_refuse "CHARLIEBOT_RUN_TOKEN payload is not valid base64url"
  if ! command -v jq >/dev/null 2>&1; then
    release_executor_refuse "jq is unavailable to read CHARLIEBOT_RUN_TOKEN payload"
  fi
  if ! jq -e 'type == "object"' <<<"$payload_json" >/dev/null 2>&1; then
    release_executor_refuse "CHARLIEBOT_RUN_TOKEN payload is not a JSON object"
  fi
  session_id=$(jq -er '
    if type == "object" and (.session_id | type) == "string" and (.session_id | length) > 0 then .session_id
    else error("missing session_id")
    end
  ' <<<"$payload_json" 2>/dev/null) \
    || release_executor_refuse "CHARLIEBOT_RUN_TOKEN payload has no session_id"
  run_id=$(jq -er '
    if type == "object" and (.run_id | type) == "string" and (.run_id | length) > 0 then .run_id
    else error("missing run_id")
    end
  ' <<<"$payload_json" 2>/dev/null) \
    || release_executor_refuse "CHARLIEBOT_RUN_TOKEN payload has no run_id"

  local helper_bin=$1 home=$2
  [[ -x $helper_bin ]] || release_executor_refuse "the current release CLI is unavailable at $helper_bin"
  local config
  config=$(CHARLIEBOT_HOME="$home" "$helper_bin" config get server 2>&1) \
    || release_executor_refuse "cannot read the server address from $home through config get server: $config"
  host=$(jq -er '.host | select(type == "string" and length > 0)' <<<"$config" 2>/dev/null) \
    || release_executor_refuse "config get server returned an invalid server host"
  port=$(jq -er '.port | select(type == "number" and floor == . and . > 0 and . <= 65535)' <<<"$config" 2>/dev/null) \
    || release_executor_refuse "config get server returned an invalid server port"
  [[ $host != *:* || $host == \[*\] ]] || host="[$host]"
  command -v curl >/dev/null 2>&1 || release_executor_refuse "curl is unavailable for the /runs request"

  session_path=$(jq -rn --arg value "$session_id" '$value | @uri') \
    || release_executor_refuse "cannot encode the token session_id for the /runs request"
  cursor=
  while :; do
    local url="http://$host:$port/api/sessions/$session_path/runs?limit=500"
    if [[ -n $cursor ]]; then
      cursor_path=$(jq -rn --arg value "$cursor" '$value | @uri') \
        || release_executor_refuse "cannot encode the /runs next_cursor"
      url+="&cursor=$cursor_path"
    fi
    response=$(curl --silent --show-error --connect-timeout 2 --max-time 10 \
      -H @<(printf 'Authorization: Bearer %s\n' "$token") -w $'\n%{http_code}' "$url")
    curl_status=$?
    ((curl_status == 0)) \
      || release_executor_refuse "the server did not answer the /runs request (curl exit $curl_status)"
    [[ $response == *$'\n'* ]] || release_executor_refuse "the /runs response has no HTTP status"
    http_status=${response##*$'\n'}
    body=${response%$'\n'*}
    [[ $http_status == 200 ]] \
      || release_executor_refuse "the server answered HTTP $http_status for /api/sessions/$session_id/runs"
    if ! jq -e '
      type == "object"
      and has("next_cursor")
      and (.items | type) == "array"
      and (.next_cursor == null or (.next_cursor | type) == "string")
    ' \
      <<<"$body" >/dev/null 2>&1; then
      release_executor_refuse "the server returned an invalid JSON /runs page"
    fi
    records=$(jq -c --arg run_id "$run_id" '[.items[] | select(.id == $run_id)]' <<<"$body") \
      || release_executor_refuse "cannot read run $run_id from the /runs page"
    record_count=$(jq -r 'length' <<<"$records") \
      || release_executor_refuse "cannot count matching runs in the /runs page"
    if ((record_count > 1)); then
      release_executor_refuse "the /runs page contains duplicate records for run $run_id"
    elif ((record_count == 1)); then
      kind=$(jq -er '.[0].kind | select(type == "string" and length > 0)' <<<"$records" 2>/dev/null) \
        || release_executor_refuse "run $run_id has no readable kind in /runs"
      [[ $kind == manager_turn ]] || release_executor_refuse "run $run_id has kind '$kind', expected manager_turn"
      return 0
    fi
    cursor=$(jq -r '.next_cursor // empty' <<<"$body") \
      || release_executor_refuse "cannot read the /runs next_cursor"
    [[ -n $cursor ]] || release_executor_refuse "run $run_id was not found in /api/sessions/$session_id/runs"
  done
}
