# The verdict on a failed check's run: whether the model service or the server failed, and how a check follows the
# server when a pool member's quota is spent. scripts/switch-server.sh sources this file, and it calls the check
# functions (check_read_run, check_clock, check_sleep, check_log) and run_error.

# Host errors can contain the same quota and resource terms as a provider refusal.
host_error() {
  case "$1" in
    *disk* | *edquot* | *cgroup* | *spawn*) return 0 ;;
  esac
  [[ "$1" =~ (^|[^[:alnum:]_])git([^[:alnum:]_]|$) ]]
}

# Older rollback binaries lack spent-quota. Their recorded verdict still works, and a dispatch
# refusal without a run record can still name an exhausted pool.
spent_quota() {
  local verdict
  if verdict="$(helper spent-quota "$1" 2>/dev/null)"; then
    [ "$verdict" = true ]
  elif [ "$?" = 2 ]; then
    ascii_lower "$1"
    [[ "$LOWER_TEXT" == *quota* || "$LOWER_TEXT" == *resource_exhausted* ]]
  else
    return 1
  fi
}

model_side_error() {
  ascii_lower "$1"
  local text=$LOWER_TEXT
  host_error "$text" && return 1
  spent_quota "$1" && return 0
  case "$text" in
    *badgatewayerror* | *"bad gateway"* | *internalservererror* | *"internal server error"* | \
      *ratelimiterror* | *"rate limit"* | *"too many requests"* | *"error code: 429"* | *"error code: 5"* | \
      *"service unavailable"* | *overloaded*)
      return 0
      ;;
  esac
  return 1
}

# check_note_refusal TEXT: the delegate route refuses a request while every member of the check's backend is recorded
# out, so no run exists to judge. A spent quota in the refusal is a model-side failure. Another refusal, a 5xx included,
# is the server's own answer.
check_note_refusal() {
  ascii_lower "$1"
  host_error "$LOWER_TEXT" && return 0
  spent_quota "$1" || return 0
  CHECK_ERROR="model quota exhausted: $1"
  CHECK_MODEL_ERROR=1
}

# The failed run can be visible before the server registers its replacement. Match the verdict by run id
# because the session can still hold failures from an earlier switch. Older releases also have json-field.
check_recorded_quota() {
  local events="$HOME_DIR/sessions/$CHECK_SESSION/data/chat_events.jsonl" line
  # Workers can hand off without a master_done event. Their error comes from the run log.
  if [ "$CHECK_LABEL" = delegation ]; then
    local message
    message="$(run_error "$CHECK_SESSION")" || return 1
    if [ -n "$message" ]; then
      ascii_lower "$message"
      host_error "$LOWER_TEXT" && return 1
      spent_quota "$message" && return 0
    fi
  fi
  [ -f "$events" ] || return 1
  while IFS= read -r line; do
    [[ "$line" == *master_done* && "$line" == *"$CHECK_RUN"* ]] || continue
    printf '%s\n' "$line" > "$WORK/chat-event" || return 1
    [ "$(helper json-field "$WORK/chat-event" type 2>/dev/null)" = master_done ] || continue
    [ "$(helper json-field "$WORK/chat-event" run_id 2>/dev/null)" = "$CHECK_RUN" ] || continue
    ascii_lower "$(helper json-field "$WORK/chat-event" error_message 2>/dev/null)"
    host_error "$LOWER_TEXT" && return 1
    [ "$(helper json-field "$WORK/chat-event" failure_reason 2>/dev/null)" = quota_error ] ||
      [ "$(helper json-field "$WORK/chat-event" quota_exhausted 2>/dev/null)" = True ]
    return
  done < "$events"
  return 1
}

# Return the first run that still needs judging. Only a spent member with no successor at the deadline
# counts as a model failure. A successor owns its own verdict, including a hang or a server failure.
check_read_attempt() {
  local spent=""
  while :; do
    check_read_run
    case $? in
      0) ;;
      # The wait's end during the listing read is the deadline's verdict once a spent run is known; with
      # none, or on a read that failed another way, the read's own result stands.
      2)
        [ -n "$spent" ] || return 2
        break
        ;;
      *) return 1 ;;
    esac
    if [ -z "$spent" ] || [ "$CHECK_RUN" != "$spent" ]; then
      [ "$CHECK_STATE" = failed ] || return 0
      check_recorded_quota || return 0
      spent=$CHECK_RUN
      check_log "model quota exhausted, waiting for the next run"
    fi
    check_sleep "$CHECK_END"
    if [ "$(check_clock)" -ge "$CHECK_END" ]; then
      break
    fi
  done
  CHECK_ERROR="model quota exhausted, no replacement run within the wait"
  CHECK_MODEL_ERROR=1
  return 1
}

# check_quota_wait: with no member left, the server starts no replacement. It holds the input on a queued retry, or on
# no run at all, and records a waiting notice after the message. The notice is its verdict for this check.
check_quota_wait() {
  local events="$HOME_DIR/sessions/$CHECK_SESSION/data/chat_events.jsonl" line sent=0
  case "$CHECK_STATE" in "" | queued) ;; *) return 1 ;; esac
  [ -f "$events" ] || return 1
  while IFS= read -r line; do
    [[ "$line" == *"$CHECK_MARK"* ]] && sent=1
    [[ "$sent" == 1 && "$line" == *model_fallback_notice*"out of quota"* ]] || continue
    [[ "$line" == *"This message waits"* ]] && return 0
  done < "$events"
  return 1
}
