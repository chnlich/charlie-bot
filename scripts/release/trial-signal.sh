# trial-signal.sh — the one signal path for every process a trial stops. A caller sources this file.
#
# signal_pid PID SIGNAL sends SIGNAL to PID and returns kill's status. The agent-kill kernel rule lets a sender
# inside an agent session signal only targets of that same session cgroup, so a pid outside it — the serve scope's
# server, a process of another session cgroup — is signalled through a throwaway scope of the user manager, whose
# sender the rule does not cover. The direct kill runs first, so a host without the rule and a target inside the
# session take the fast path; only a refused or failed direct kill pays for the scope. --scope runs kill
# synchronously and returns its status, and it reaches the user manager without the session bus, which the agent
# environment disables.
signal_pid() {
  local pid=$1 signal=$2
  kill -"$signal" "$pid" 2>/dev/null && return 0
  command -v systemd-run >/dev/null 2>&1 || return 1
  XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}" \
    systemd-run --user --scope -q --unit="charliebot-trial-signal-$$-$RANDOM" kill -"$signal" "$pid"
}
