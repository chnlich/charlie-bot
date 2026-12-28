#!/bin/sh
# A stand-in for `devin --print` and `devin acp`. The test links it as `devin` in its own directory. Staged
# `responses/<call>/` files provide each call's output; without that directory, the root-level files provide the response
# as before. Each call's argv is written to `call-<n>-argv.txt` and the latest argv remains in `argv.txt`. An `acp` argument
# selects the ACP mode: its requests go to `call-<n>-requests.txt`, and each session/prompt is answered from the call's
# `error.<request id>.json` or `error.json` (a JSON-RPC error object) or else its `answer.txt`.
set -eu
dir=$(dirname "$0")
call_count_file="$dir/call-count"
call_number=1
if [ -f "$call_count_file" ]; then
  call_number=$(cat "$call_count_file")
  call_number=$((call_number + 1))
fi
printf '%s\n' "$call_number" >"$call_count_file"
printf '%s\n' "$@" >"$dir/argv.txt"
printf '%s\n' "$@" >"$dir/call-$call_number-argv.txt"
response_dir=$dir
if [ -d "$dir/responses" ]; then
  response_dir="$dir/responses/$call_number"
  if [ ! -d "$response_dir" ]; then
    printf 'no staged devin response for call %s\n' "$call_number" >&2
    exit 1
  fi
fi

# The ACP server: it answers the handshake and records each request, and like devin it stays up after its prompt until its
# input closes, then exits with the staged code.
serve_acp() {
  requests="$dir/call-$call_number-requests.txt"
  session_id=devin-acp-fake
  code=0
  if [ -f "$response_dir/exit_code" ]; then
    code=$(cat "$response_dir/exit_code")
  fi
  while IFS= read -r line; do
    printf '%s\n' "$line" >>"$requests"
    id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
    method=$(printf '%s' "$line" | sed -n 's/.*"method":"\([^"]*\)".*/\1/p')
    case "$method" in
      initialize)
        printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1}}\n' "$id"
        ;;
      session/new)
        printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"%s"}}\n' "$id" "$session_id"
        ;;
      session/load)
        printf '{"jsonrpc":"2.0","id":%s,"result":{"modes":{"currentModeId":"bypass"},"configOptions":[]}}\n' "$id"
        ;;
      session/set_config_option)
        printf '{"jsonrpc":"2.0","id":%s,"result":{"configOptions":[]}}\n' "$id"
        ;;
      session/prompt)
        error="$response_dir/error.$id.json"
        [ -f "$error" ] || error="$response_dir/error.json"
        if [ -f "$error" ]; then
          printf '{"jsonrpc":"2.0","id":%s,"error":%s}\n' "$id" "$(cat "$error")"
        else
          text=$(sed -e 's/\\/\\\\/g' -e 's/"/\\"/g' "$response_dir/answer.txt" | awk 'NR > 1 { printf "\\n" } { printf "%s", $0 }')
          printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"%s","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"%s"}}}}\n' "$session_id" "$text"
          printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$id"
        fi
        ;;
    esac
  done
  exit "$code"
}

export_path=
mode=print
for argument in "$@"; do
  case "$argument" in
    --export=*) export_path=${argument#--export=} ;;
    acp) mode=acp ;;
  esac
done
if [ "$mode" = acp ]; then
  serve_acp
fi
if [ -f "$response_dir/export.json" ]; then
  cp "$response_dir/export.json" "$export_path"
fi
if [ -f "$response_dir/stderr.txt" ]; then
  cat "$response_dir/stderr.txt" >&2
fi
if [ -f "$response_dir/answer.txt" ]; then
  cat "$response_dir/answer.txt"
fi
code=0
if [ -f "$response_dir/exit_code" ]; then
  code=$(cat "$response_dir/exit_code")
fi
exit "$code"
