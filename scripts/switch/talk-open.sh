# Whether a voice call runs in the live server, read from its log. A call goes through a relay in the server, so a restart
# cuts it. scripts/switch-server.sh and scripts/release-follow.sh source this file.

# The switch's refusal text, which the follower matches in the switch log.
TALK_CALL_REFUSAL="a voice call is open"

# talk_call_open LOG: LOG has more `talk_relay_opened` than `talk_relay_closed` events. A missing log shows no call.
# One pass reads both events, so a relay that replaces another between two reads cannot hide.
talk_call_open() {
  [ -f "$1" ] || return 1
  grep -aoE ' talk_relay_(opened|closed)' "$1" | awk '/opened/ {n++} /closed/ {n--} END {exit n <= 0}'
}
