# The lasting check sessions of a release switch. Each check (probe, delegation, voice, chat, cron, wake) has one
# session on a host that later switches reopen, so a switch does not add check sessions to the store. The delegated
# task's own session is new each time, because a new delegation is what that check proves. Sourced by
# scripts/switch-server.sh and scripts/switch/ready-actions.sh, which send the requests with their own clients.
#
# $HOME/switch-check-sessions/KIND holds one line, "SESSION USES BACKEND". check_session_take removes it, and only
# check_session_keep writes it back, after a check that passed and whose session archived. A session whose check
# failed, whose switch died or that did not archive is therefore never used again and stays as evidence, and the next
# check of that kind creates a new one.

# A kept session holds the conversation of each earlier use, which its next turn pays for. This bounds that cost.
CHECK_SESSION_MAX_USES=20

# check_mark: a value no earlier use of a session had. It tells this use's message and request ids from older ones.
check_mark() { printf '%s-%s' "${EPOCHREALTIME/[.,]/}" "$RANDOM"; }

# check_session_take HOME KIND BACKEND: takes the kept session into TAKEN_SESSION and its count of uses into
# TAKEN_USES. TAKEN_SESSION is empty, and TAKEN_USES 0, when none is kept for this backend.
check_session_take() {
  local file="$1/switch-check-sessions/$2" session="" uses="" backend=""
  TAKEN_SESSION=""
  TAKEN_USES=0
  [ -f "$file" ] || return 0
  read -r session uses backend < "$file"
  rm -f -- "$file"
  [ -n "$session" ] && [[ "$uses" =~ ^[0-9]+$ ]] && [ "$backend" = "$3" ] || return 0
  TAKEN_SESSION=$session
  TAKEN_USES=$uses
}

# check_session_keep HOME KIND BACKEND SESSION USES: after a use of SESSION, which had USES earlier ones, keeps it for
# the next switch unless that was its last. A write that fails costs the next switch a new session and nothing else.
check_session_keep() {
  local dir="$1/switch-check-sessions" uses=$(($5 + 1))
  [ "$uses" -lt "$CHECK_SESSION_MAX_USES" ] || return 0
  mkdir -p "$dir" && printf '%s %s %s\n' "$4" "$uses" "$3" > "$dir/$2"
}

# The rest serves scripts/switch-server.sh, whose checks send their requests with check_api.
CHECK_MARK=""      # the mark of this use of a check's session, when an answer in it can be an earlier switch's
CHECK_PRIOR_RUN="" # the newest run a reopened check session already held
CHECK_USE=""       # names this use of a check's session in its archive request
CHECK_KEPT=""      # the kept session this check reopened, which run_check reads

# check_drop_prior_run: a reopened session's newest run can be an earlier switch's. Until this use's run exists, the
# session has none: CHECK_RUN and CHECK_STATE are emptied.
check_drop_prior_run() {
  [ -n "$CHECK_PRIOR_RUN" ] && [ "$CHECK_RUN" = "$CHECK_PRIOR_RUN" ] || return 0
  CHECK_RUN=""
  CHECK_STATE=""
}

# check_reopen KIND: reopens the kept session of KIND into CHECK_SESSION, with its newest run in CHECK_PRIOR_RUN.
# It returns 1 when none is kept, or when the server does not reopen it (it is missing, refused, or already open) or
# does not list its runs: the caller then creates a session.
check_reopen() {
  CHECK_USE="$(check_mark)"
  CHECK_PRIOR_RUN=""
  check_session_take "$HOME_DIR" "$1" "$CHECK_BACKEND"
  [ -n "$TAKEN_SESSION" ] || return 1
  check_api "$CHECK_END" POST "/api/sessions/$TAKEN_SESSION/unarchive" ""
  if [ "$API_STATUS" != 200 ] || ! grep -Fq "\"$TAKEN_SESSION\"" "$WORK/body"; then
    log "$CHECK_LABEL: the kept session $TAKEN_SESSION did not reopen (answer $API_STATUS); creating a new one"
    return 1
  fi
  CHECK_SESSION=$TAKEN_SESSION
  check_read_run || {
    log "$CHECK_LABEL: the kept session $TAKEN_SESSION did not list its runs; creating a new one"
    CHECK_SESSION=""
    return 1
  }
  CHECK_PRIOR_RUN=$CHECK_RUN
  CHECK_RUN=""
  CHECK_STATE=""
  CHECK_KEPT=$TAKEN_SESSION
  check_log "reopened"
}

# check_failed_in_kept: after a failed check, succeeds when the check had reopened a kept session, and logs it. Such a
# check runs once more, however it failed: a fault of that session alone (a run left in it, a long conversation, a page
# of runs) must not take a good release back. The kept file is gone (check_session_take), so the next attempt creates a
# session.
check_failed_in_kept() {
  [ -n "$CHECK_KEPT" ] || return 1
  log "$CHECK_LABEL: failed in the kept session $CHECK_KEPT; trying once in a new one"
}

# probe_open: reopens or creates the probe's session into CHECK_SESSION, with its earlier uses in TAKEN_USES.
probe_open() {
  check_reopen probe && return 0
  TAKEN_USES=0
  # The probe session turns its status checks off: the switch archives it after its one reply. The server's web
  # follow-ups stand down for it on that setting and the message's request id (probe_run_stages).
  check_api "$CHECK_END" POST /api/sessions/ \
    "{\"name\":\"switch probe\",\"backend\":$(json_quote "$CHECK_BACKEND"),\"status_checks\":false}"
  [ "$API_STATUS" = 200 ] || {
    log "probe: creating a session answered $API_STATUS"
    return 1
  }
  CHECK_SESSION="$(json_field id)" || return 1
  check_log "created"
}
