#!/bin/sh
# A stand-in for `devin acp`: a JSON-RPC server on stdio. It records its argv in argv.txt and every request line in
# requests.log. Marker files beside it steer the script: `hold` holds the first session/prompt until a second one
# arrives (the mid-turn shape), `reject` answers session/prompt with an error, `crash` exits 3 mid-prompt, and `gate`
# holds each turn after its tool call until the host has projected that call (the `tool-seen` marker), or 20 seconds
# pass; `gate-result` then records `projected` or `timeout`. `empty-once` rejects the first session/prompt as a turn
# the model ended without a response, after some output; `empty-always` rejects every one that way.
set -u
dir=$(dirname "$0")
printf '%s\n' "$@" >"$dir/argv.txt"
pending=""
session_id=devin-acp-1

emit_update() {
  printf '%s\n' "$1"
}

# The scripted turn of one prompt: thought and text chunks, one tool call whose output arrives in an in-progress
# update, the usage_update pairs of the probe (each inference bare and with subagent_context), then the response.
emit_prompt() {
  id=$1
  call=call-$id
  emit_update '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"'$session_id'","update":{"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"thinking"}}}}'
  emit_update '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"'$session_id'","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"The answer is "}}}}'
  emit_update '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"'$session_id'","update":{"sessionUpdate":"usage_update","used":14979,"size":262144,"_meta":{"cognition.ai/inputTokens":14788,"cognition.ai/outputTokens":191,"cognition.ai/cachedReadTokens":10624}}}}'
  emit_update '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"'$session_id'","update":{"sessionUpdate":"usage_update","used":14979,"size":262144,"_meta":{"cognition.ai/inputTokens":14788,"cognition.ai/outputTokens":191,"cognition.ai/cachedReadTokens":10624,"cognition.ai/subagent_context":{"parentAgentId":"root"}}}}}'
  emit_update '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"'$session_id'","update":{"sessionUpdate":"tool_call","toolCallId":"'$call'","title":"Ran ls","kind":"execute","rawInput":{"command":"ls","timeout":5000},"_meta":{"cognition.ai/inferenceToolName":"exec"}}}}'
  if [ -e "$dir/gate" ]; then
    waited=0
    while [ ! -e "$dir/tool-seen" ] && [ "$waited" -lt 200 ]; do
      sleep 0.1
      waited=$((waited + 1))
    done
    if [ -e "$dir/tool-seen" ]; then echo projected >"$dir/gate-result"; else echo timeout >"$dir/gate-result"; fi
  fi
  emit_update '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"'$session_id'","update":{"sessionUpdate":"tool_call_update","toolCallId":"'$call'","status":"in_progress","_meta":{"cognition.ai/inferenceToolName":"exec"}}}}'
  emit_update '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"'$session_id'","update":{"sessionUpdate":"tool_call_update","toolCallId":"'$call'","status":"in_progress","content":[{"type":"content","content":{"type":"text","text":"tool-out"}}],"_meta":{"cognition.ai/inferenceToolName":"exec"}}}}'
  emit_update '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"'$session_id'","update":{"sessionUpdate":"tool_call_update","toolCallId":"'$call'","status":"in_progress","content":[{"type":"content","content":{"type":"text","text":"tool-out"}}],"_meta":{"cognition.ai/inferenceToolName":"exec","terminal_exit":{"terminal_id":"t1","exit_code":0,"signal":null}}}}}'
  emit_update '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"'$session_id'","update":{"sessionUpdate":"tool_call_update","toolCallId":"'$call'","status":"completed","_meta":{"cognition.ai/inferenceToolName":"exec"}}}}'
  emit_update '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"'$session_id'","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"DONE"}}}}'
  emit_update '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"'$session_id'","update":{"sessionUpdate":"usage_update","used":15025,"size":262144,"_meta":{"cognition.ai/inputTokens":15009,"cognition.ai/outputTokens":16,"cognition.ai/cachedReadTokens":10752}}}}'
  emit_update '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"'$session_id'","update":{"sessionUpdate":"usage_update","used":15025,"size":262144,"_meta":{"cognition.ai/inputTokens":15009,"cognition.ai/outputTokens":16,"cognition.ai/cachedReadTokens":10752,"cognition.ai/subagent_context":{"parentAgentId":"root"}}}}}'
  printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn","usage":{"inputTokens":15009,"outputTokens":16,"cachedReadTokens":10752}}}\n' "$id"
}

# A rejected prompt of a turn the model ended without a response: some text and one inference, then the error.
emit_empty() {
  emit_update '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"'$session_id'","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"before-empty"}}}}'
  emit_update '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"'$session_id'","update":{"sessionUpdate":"usage_update","used":110,"size":262144,"_meta":{"cognition.ai/inputTokens":100,"cognition.ai/outputTokens":10,"cognition.ai/cachedReadTokens":0}}}}'
  printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32021,"message":"The model ended its turn without a response. Send a message to continue.","data":{"cognition.ai/errorKind":"empty_response","cognition.ai/retryable":true}}}\n' "$1"
}

# A held prompt's late answer: the response alone, no updates.
emit_bare() {
  printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$1"
}

while IFS= read -r line; do
  printf '%s\n' "$line" >>"$dir/requests.log"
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
      # The replayed history precedes the load response, as the live probe showed. The live load answer names no
      # session id (modes and configOptions only), so this answer carries none either.
      emit_update '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"'$session_id'","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"REPLAYED"}}}}'
      emit_update '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"'$session_id'","update":{"sessionUpdate":"tool_call","toolCallId":"replayed-1","title":"old","kind":"execute","rawInput":{"command":"old"},"_meta":{"cognition.ai/inferenceToolName":"exec"}}}}'
      printf '{"jsonrpc":"2.0","id":%s,"result":{"modes":{"currentModeId":"bypass"},"configOptions":[]}}\n' "$id"
      ;;
    session/set_config_option)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"configOptions":[]}}\n' "$id"
      ;;
    session/prompt)
      : >"$dir/prompt.$id"
      if [ -e "$dir/reject" ]; then
        printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32000,"message":"prompt refused"}}\n' "$id"
      elif [ -e "$dir/empty-always" ] || { [ -e "$dir/empty-once" ] && [ "$id" = "4" ]; }; then
        emit_empty "$id"
      elif [ -e "$dir/crash" ]; then
        printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"'$session_id'","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"partial"}}}}'
        exit 3
      elif [ "$id" = "4" ] && [ -e "$dir/hold" ]; then
        pending=$id
      else
        if [ -n "$pending" ]; then
          emit_bare "$pending"
          pending=""
        fi
        emit_prompt "$id"
      fi
      ;;
    test/finish)
      if [ -n "$pending" ]; then
        emit_bare "$pending"
        pending=""
      fi
      ;;
  esac
done
exit 0
