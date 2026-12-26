# The lasting check sessions of a release switch. Each check (probe, delegation, voice, chat, cron, wake) has one
# session on a host that later switches reopen, so a switch does not add check sessions to the store. Sourced by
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
